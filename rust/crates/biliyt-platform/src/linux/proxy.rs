//! Linux 系统代理读取（实现 [`SystemProxy`]）。
//!
//! 策略：
//! - 只读 `gsettings`（`get`），**严禁**执行 `set`。
//! - 若 `XDG_CURRENT_DESKTOP` 含 `KDE`（KDE 环境下 `gsettings` 与 GNOME schema 常同时存在，
//!   默认 `mode=none` 会遮蔽 KDE 自身配置），先解析 `$XDG_CONFIG_HOME/kioslaverc` 的
//!   `[Proxy Settings]` 段，有结论（手动/PAC）直接采用，无结论再回退 `gsettings`。
//! - 非 KDE 桌面优先读 `org.gnome.system.proxy mode`：
//!   - `none` → `Ok(None)`
//!   - `auto` → 返回 `autoconfig-url` 原串（交由通用层 [`crate::traits::resolve_proxy_with`] 识别 PAC 并告警）
//!   - `manual` → 按 `https` → `http` → `socks` 顺序取第一个 host 非空且 port 非零的代理；
//!     HTTP/HTTPS 开启 `org.gnome.system.proxy.http use-authentication` 时拼接百分号编码后的 userinfo。
//!     注意：GNOME schema 中 `use-authentication` / `authentication-user` / `authentication-password`
//!     位于 `org.gnome.system.proxy.http`（`org.gnome.system.proxy` 顶层无此键）。
//! - 若 `gsettings` 不存在或读不到 `mode`（如非 GNOME 桌面），兜底解析 `$XDG_CONFIG_HOME/kioslaverc`
//!   的 `[Proxy Settings]` 段（`ProxyType` / `httpProxy` / `httpsProxy` / `socksProxy` / `Proxy Config Script`）。
//!   **未验证声明**：`kioslaverc` 字段名已对照 KDE 文档查证，但未在真实 KDE Plasma 会话上实机联调。
//! - 命令超时等真错误返回 `Err`，交由通用层写入 `ResolvedProxy.warnings`。
//! - **安全注意**：错误与日志信息绝不包含代理用户名或密码。

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::linux::cmd::{CmdError, CommandRunner, ProcessCommandRunner};
use crate::traits::{PlatformError, PlatformResult, SystemProxy};

/// `gsettings` 单次读取超时。
pub const DEFAULT_GSETTINGS_TIMEOUT: Duration = Duration::from_secs(2);

/// Linux 桌面系统代理读取后端。
pub struct LinuxSystemProxy {
    runner: Arc<dyn CommandRunner>,
    kioslaverc_path: PathBuf,
    desktop_env: Option<String>,
    timeout: Duration,
}

impl LinuxSystemProxy {
    /// 使用真实子进程 runner 与当前 `XDG_CURRENT_DESKTOP` 构造。
    pub fn new(kioslaverc_path: PathBuf) -> Self {
        let mut this = Self::with_runner(Arc::new(ProcessCommandRunner::new()), kioslaverc_path);
        this.desktop_env = env::var("XDG_CURRENT_DESKTOP").ok();
        this
    }

    /// 注入自定义 [`CommandRunner`] 与 `kioslaverc` 路径（便于测试，默认不读取宿主 `XDG_CURRENT_DESKTOP`）。
    pub fn with_runner(runner: Arc<dyn CommandRunner>, kioslaverc_path: PathBuf) -> Self {
        Self {
            runner,
            kioslaverc_path,
            desktop_env: None,
            timeout: DEFAULT_GSETTINGS_TIMEOUT,
        }
    }

    /// 注入 `XDG_CURRENT_DESKTOP` 值（用于隔离测试 KDE 优先读 `kioslaverc` 逻辑）。
    pub fn with_desktop_env(mut self, desktop: Option<String>) -> Self {
        self.desktop_env = desktop;
        self
    }

    /// 覆盖 `gsettings` 超时时间。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 执行只读 `gsettings get <schema> <key>`。
    fn gsettings_get(&self, schema: &str, key: &str) -> Result<Option<String>, CmdError> {
        let out = self
            .runner
            .run_simple("gsettings", &["get", schema, key], self.timeout)?;
        if !out.success() {
            return Ok(None);
        }
        Ok(Some(unquote_gsettings_value(&out.stdout_lossy())))
    }

    fn read_gnome_proxy(&self) -> Result<Option<Option<String>>, PlatformError> {
        // 返回 Ok(Some(result)) 表示 gsettings 有效并给出了权威结论；
        // 返回 Ok(None) 表示 gsettings 不可用或读不到 mode，应兜底 kioslaverc；
        // 返回 Err 表示超时等真实故障，需上抛给通用层记录告警。
        let mode = match self.gsettings_get("org.gnome.system.proxy", "mode") {
            Ok(Some(val)) if !val.is_empty() => val,
            Ok(_) => return Ok(None),
            Err(CmdError::NotFound(_)) => return Ok(None),
            Err(err @ CmdError::Timeout { .. }) => return Err(err.into()),
            Err(CmdError::Io(io_err)) => return Err(PlatformError::Io(io_err)),
        };

        match mode.as_str() {
            "none" => Ok(Some(None)),
            "auto" => {
                let url = self
                    .gsettings_get("org.gnome.system.proxy", "autoconfig-url")
                    .map_err(PlatformError::from)?
                    .unwrap_or_default();
                let trimmed = url.trim();
                if trimmed.is_empty() {
                    Ok(Some(None))
                } else {
                    Ok(Some(Some(trimmed.to_string())))
                }
            }
            "manual" => {
                for (schema, is_socks) in [
                    ("org.gnome.system.proxy.https", false),
                    ("org.gnome.system.proxy.http", false),
                    ("org.gnome.system.proxy.socks", true),
                ] {
                    let host = self
                        .gsettings_get(schema, "host")
                        .map_err(PlatformError::from)?
                        .unwrap_or_default();
                    let host = host.trim();
                    if host.is_empty() {
                        continue;
                    }
                    let port_str = self
                        .gsettings_get(schema, "port")
                        .map_err(PlatformError::from)?
                        .unwrap_or_default();
                    let Ok(port) = port_str.trim().parse::<u16>() else {
                        continue;
                    };
                    if port == 0 {
                        continue;
                    }

                    let scheme = if is_socks { "socks5" } else { "http" };
                    let formatted_host = format_host_for_url(host);
                    let userinfo = if !is_socks {
                        self.read_gnome_http_userinfo()
                            .map_err(PlatformError::from)?
                    } else {
                        None
                    };
                    let url = match userinfo {
                        Some(auth) => format!("{scheme}://{auth}@{formatted_host}:{port}"),
                        None => format!("{scheme}://{formatted_host}:{port}"),
                    };
                    return Ok(Some(Some(url)));
                }
                Ok(Some(None))
            }
            _ => Ok(Some(None)),
        }
    }

    /// 读取 GNOME HTTP 代理认证信息（仅在 `use-authentication == true` 时读取并百分号编码）。
    fn read_gnome_http_userinfo(&self) -> Result<Option<String>, CmdError> {
        let use_auth = self
            .gsettings_get("org.gnome.system.proxy.http", "use-authentication")?
            .unwrap_or_default();
        if !use_auth.eq_ignore_ascii_case("true") {
            return Ok(None);
        }
        let user = self
            .gsettings_get("org.gnome.system.proxy.http", "authentication-user")?
            .unwrap_or_default();
        if user.is_empty() {
            return Ok(None);
        }
        let pass = self
            .gsettings_get("org.gnome.system.proxy.http", "authentication-password")?
            .unwrap_or_default();
        let enc_user = percent_encode_userinfo(&user);
        if pass.is_empty() {
            Ok(Some(enc_user))
        } else {
            let enc_pass = percent_encode_userinfo(&pass);
            Ok(Some(format!("{enc_user}:{enc_pass}")))
        }
    }
}

impl SystemProxy for LinuxSystemProxy {
    fn raw_system_proxy(&self) -> PlatformResult<Option<String>> {
        if is_kde_desktop(self.desktop_env.as_deref()) {
            // KDE 环境下 gsettings 与 GNOME schema 常同时存在且默认 mode=none，
            // 先读 kioslaverc，有结论（手动/PAC）直接采用，无结论再回退 gsettings。
            if let Some(kde_proxy) = read_kioslaverc_file(&self.kioslaverc_path)? {
                return Ok(Some(kde_proxy));
            }
            return Ok(self.read_gnome_proxy()?.flatten());
        }
        if let Some(gnome_result) = self.read_gnome_proxy()? {
            return Ok(gnome_result);
        }
        read_kioslaverc_file(&self.kioslaverc_path)
    }
}

/// 判定 `XDG_CURRENT_DESKTOP` 是否包含 KDE（忽略大小写，兼容冒号分隔列表如 `ubuntu:KDE`）。
pub fn is_kde_desktop(xdg_current_desktop: Option<&str>) -> bool {
    xdg_current_desktop.is_some_and(|val| {
        val.split(':').any(|seg| {
            let trimmed = seg.trim();
            !trimmed.is_empty() && trimmed.to_ascii_uppercase().contains("KDE")
        })
    })
}

/// 去除 `gsettings get` 输出外层的单/双引号与空白，并还原常见转义。
pub fn unquote_gsettings_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        let inner = &trimmed[1..trimmed.len() - 1];
        inner.replace("\\'", "'").replace("\\\\", "\\")
    } else {
        trimmed.to_string()
    }
}

/// 按 RFC 3986 unreserved 集合对 URL userinfo 分量进行百分号编码。
pub fn percent_encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0f));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn format_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// 读取并解析 KDE `kioslaverc`（文件不存在返回 `Ok(None)`）。
pub fn read_kioslaverc_file(path: &std::path::Path) -> PlatformResult<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(parse_kioslaverc(&content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// 解析 KDE `kioslaverc` 中的 `[Proxy Settings]` 段落。
///
/// 依据 KDE 文档：`ProxyType=0` 无代理、`ProxyType=1` 手动（`httpsProxy` / `httpProxy` / `socksProxy`）、
/// `ProxyType=2` PAC 脚本（`Proxy Config Script`）。尚未在真实 KDE Plasma 会话上验证。
pub fn parse_kioslaverc(content: &str) -> Option<String> {
    let mut in_section = false;
    let mut proxy_type: Option<&str> = None;
    let mut https_proxy: Option<&str> = None;
    let mut http_proxy: Option<&str> = None;
    let mut socks_proxy: Option<&str> = None;
    let mut pac_script: Option<&str> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_section = line == "[Proxy Settings]";
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "ProxyType" => proxy_type = Some(val),
            "httpsProxy" => https_proxy = Some(val),
            "httpProxy" => http_proxy = Some(val),
            "socksProxy" => socks_proxy = Some(val),
            "Proxy Config Script" => pac_script = Some(val),
            _ => {}
        }
    }

    match proxy_type? {
        "1" => {
            for candidate in [https_proxy, http_proxy, socks_proxy].into_iter().flatten() {
                if let Some(norm) = normalize_kde_proxy_value(candidate) {
                    return Some(norm);
                }
            }
            None
        }
        "2" => pac_script
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

/// 兼容旧版 KDE `kioslaverc` 中 `scheme://host port`（空格分隔端口）的写法，规整为 `scheme://host:port`。
fn normalize_kde_proxy_value(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((addr, port_str)) = s.rsplit_once(' ') {
        let addr = addr.trim();
        let port_str = port_str.trim();
        if !addr.is_empty() && port_str.parse::<u16>().is_ok_and(|p| p > 0) {
            return Some(format!("{addr}:{port_str}"));
        }
    }
    Some(s.to_string())
}
