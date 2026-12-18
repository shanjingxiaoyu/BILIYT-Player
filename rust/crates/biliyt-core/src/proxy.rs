//! 代理 URL 解析/判定纯逻辑：对照 `_resolve_proxy_url` 与 `_probe_http_port`。
//!
//! 环境变量与注册表读取、端口探测（socket）属平台层；这里只做
//! 「拿到 raw 串之后」的分类与分发：mpv 只吃 http://，yt-dlp 可吃 socks。

pub const PROXY_ENV_KEYS: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "https_proxy",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// 常见 HTTP 代理端口（Clash 7890/7891、v2rayN 10809/10808、通用 8080/8118、SS 1080）。
pub const PROBE_PORTS: [u16; 7] = [7890, 10809, 8080, 8118, 1080, 7891, 10808];

/// 按顺序探测常见 HTTP 代理端口，由平台层提供 TCP 连通性回调。
pub fn probe_ports_with(
    host: &str,
    mut can_connect: impl FnMut(&str, u16) -> bool,
) -> Option<String> {
    for port in PROBE_PORTS {
        if can_connect(host, port) {
            return Some(format!("http://{host}:{port}/"));
        }
    }
    None
}

/// 按优先级从环境变量取值（第一个非空、trim 后）。
pub fn pick_env_proxy(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    for key in PROXY_ENV_KEYS {
        if let Some(v) = get(key) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Windows 系统代理 ProxyServer 归一化：无 scheme 时补 http://。
pub fn normalize_system_proxy(server: &str) -> Option<String> {
    let s = server.trim();
    if s.is_empty() {
        None
    } else if s.contains("://") {
        Some(s.to_string())
    } else {
        Some(format!("http://{s}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    /// PAC 自动配置脚本，无法解析具体地址。
    Pac,
    Http,
    Socks,
    Other,
}

pub fn classify(raw: &str) -> ProxyKind {
    let lower = raw.to_lowercase();
    if lower.contains(".pac") && lower.contains("://") {
        ProxyKind::Pac
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        ProxyKind::Http
    } else if lower.starts_with("socks") {
        ProxyKind::Socks
    } else {
        ProxyKind::Other
    }
}

/// socks URL 的 host（探测同 host HTTP 端口用）；解析失败兜底 127.0.0.1。
pub fn socks_host(raw: &str) -> String {
    let after_scheme = raw.split_once("://").map(|(_, r)| r).unwrap_or(raw);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, r)| r)
        .unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    }
}

/// raw 代理 → (mpv_proxy, ytdlp_proxy)。`probe` 为平台层端口探测：
/// 给 host 返回可用的 `http://host:port/` 或 None。
pub fn resolve(
    raw: Option<String>,
    mut probe: impl FnMut(&str) -> Option<String>,
) -> (Option<String>, Option<String>) {
    let Some(raw) = raw.map(|r| r.trim().to_string()).filter(|r| !r.is_empty()) else {
        return (None, None);
    };
    match classify(&raw) {
        ProxyKind::Pac => (None, None),
        ProxyKind::Http | ProxyKind::Other => (Some(raw.clone()), Some(raw)),
        ProxyKind::Socks => {
            let http = probe(&socks_host(&raw));
            (http, Some(raw))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn env_priority_and_blank_skip() {
        let env: HashMap<&str, &str> = [
            ("HTTPS_PROXY", "  "),
            ("http_proxy", " http://127.0.0.1:7890 "),
        ]
        .into();
        assert_eq!(
            pick_env_proxy(|k| env.get(k).map(|v| v.to_string())).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(pick_env_proxy(|_| None), None);
    }

    #[test]
    fn normalize_and_classify() {
        assert_eq!(
            normalize_system_proxy("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(normalize_system_proxy("  "), None);
        assert_eq!(classify("http://x/proxy.pac"), ProxyKind::Pac);
        assert_eq!(classify("https://127.0.0.1:7890"), ProxyKind::Http);
        assert_eq!(classify("socks5://127.0.0.1:1080"), ProxyKind::Socks);
        assert_eq!(classify("127.0.0.1:7890"), ProxyKind::Other);
    }

    #[test]
    fn socks_host_variants() {
        assert_eq!(socks_host("socks5://127.0.0.1:1080"), "127.0.0.1");
        assert_eq!(
            socks_host("socks5://user:pass@192.168.1.2:1080/x"),
            "192.168.1.2"
        );
        assert_eq!(socks_host("socks5://[::1]:1080"), "::1");
        assert_eq!(socks_host("socks5://"), "127.0.0.1");
    }

    #[test]
    fn resolve_dispatch() {
        assert_eq!(resolve(None, |_| None), (None, None));
        assert_eq!(
            resolve(Some("http://h/x.pac".into()), |_| None),
            (None, None)
        );
        let http = Some("http://127.0.0.1:7890".to_string());
        assert_eq!(resolve(http.clone(), |_| None), (http.clone(), http));
        // socks + 探测到 HTTP 端口：mpv 用 http，yt-dlp 用原 socks
        let (mpv, yt) = resolve(Some("socks5://127.0.0.1:1080".into()), |host| {
            Some(format!("http://{host}:7890/"))
        });
        assert_eq!(mpv.as_deref(), Some("http://127.0.0.1:7890/"));
        assert_eq!(yt.as_deref(), Some("socks5://127.0.0.1:1080"));
        // socks + 探测不到：mpv 直连
        let (mpv, yt) = resolve(Some("socks5://127.0.0.1:1080".into()), |_| None);
        assert_eq!(mpv, None);
        assert!(yt.is_some());
    }

    #[test]
    fn review_resolve_trims_raw() {
        let (mpv, yt) = resolve(Some("  socks5://127.0.0.1:1080  ".into()), |host| {
            Some(format!("http://{host}:7890/"))
        });
        assert_eq!(mpv.as_deref(), Some("http://127.0.0.1:7890/"));
        assert_eq!(yt.as_deref(), Some("socks5://127.0.0.1:1080"));
    }
}
