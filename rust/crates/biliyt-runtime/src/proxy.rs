//! 统一播放代理解析（CLI 与 App 共用，零重复）。
//!
//! 优先级（从高到低）：
//! 1. 禁用开关（`no_proxy` 或 `BILIYT_NO_PROXY` = `1`/`true`/`TRUE`/`yes`）——禁用时绝不读取系统代理；
//! 2. 显式代理（入参覆盖或 `BILIYT_PROXY`）；
//! 3. 平台 `SystemProxy` 在场时走 `biliyt_platform::resolve_proxy_with`（内部环境变量优先于系统代理，
//!    并产出 PAC / SOCKS 无同机 HTTP 端口 / 读取失败告警）；
//! 4. 纯环境变量（`pick_env_proxy`）+ 同机 HTTP 端口 TCP 探测。

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use biliyt_core::proxy::{pick_env_proxy, probe_ports_with, resolve as resolve_proxy_core};
use biliyt_platform::{resolve_proxy_with, SystemProxy};

/// 同机代理端口 TCP 探测超时（保留现行 250ms 语义）。
pub const PROXY_TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// 探测 `host:port` 首个解析地址是否可 TCP 连通（超时 250ms）。
pub fn can_connect_tcp(host: &str, port: u16) -> bool {
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, PROXY_TCP_PROBE_TIMEOUT).is_ok()
}

/// 构造当前平台默认系统代理读取器。
///
/// - Linux：只绑定 `kioslaverc` 路径，绝不调用 `ensure_runtime_dir`；
/// - Windows：构造 `biliyt_platform::win::WindowsSystemProxy`（仅存注册表子键名，不立即读注册表；
///   禁用代理或已有显式/环境变量代理时由 [`resolve_playback_proxy`] 短路跳过读取）；
/// - 其它平台：返回 `None`。
pub fn default_system_proxy() -> Option<Arc<dyn SystemProxy>> {
    #[cfg(target_os = "linux")]
    {
        use biliyt_platform::linux::{LinuxPaths, LinuxSystemProxy};
        let paths = LinuxPaths::from_env();
        Some(Arc::new(LinuxSystemProxy::new(paths.kioslaverc())))
    }
    #[cfg(windows)]
    {
        use biliyt_platform::win::WindowsSystemProxy;
        Some(Arc::new(WindowsSystemProxy::new()))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// 播放代理解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyResolution {
    pub mpv_proxy: Option<String>,
    pub ytdlp_proxy: Option<String>,
    pub warnings: Vec<String>,
}

/// 统一代理解析（环境变量读取与 TCP 探测均可注入，供零网络单测隔离宿主代理）。
pub fn resolve_playback_proxy(
    no_proxy: bool,
    explicit_proxy: Option<&str>,
    system_proxy: Option<&dyn SystemProxy>,
    get_env: impl Fn(&str) -> Option<String>,
    mut can_connect: impl FnMut(&str, u16) -> bool,
) -> ProxyResolution {
    let disable = no_proxy
        || get_env("BILIYT_NO_PROXY")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);
    if disable {
        return ProxyResolution::default();
    }

    if let Some(explicit) = explicit_proxy
        .map(str::to_string)
        .or_else(|| get_env("BILIYT_PROXY"))
        .filter(|s| !s.trim().is_empty())
    {
        let (mpv_proxy, ytdlp_proxy) = resolve_proxy_core(Some(explicit), |host| {
            probe_ports_with(host, &mut can_connect)
        });
        return ProxyResolution {
            mpv_proxy,
            ytdlp_proxy,
            warnings: Vec::new(),
        };
    }

    if let Some(sys) = system_proxy {
        let resolved = resolve_proxy_with(sys, get_env, can_connect);
        return ProxyResolution {
            mpv_proxy: resolved.mpv_proxy,
            ytdlp_proxy: resolved.ytdlp_proxy,
            warnings: resolved.warnings,
        };
    }

    let env_raw = pick_env_proxy(get_env);
    let (mpv_proxy, ytdlp_proxy) =
        resolve_proxy_core(env_raw, |host| probe_ports_with(host, &mut can_connect));
    ProxyResolution {
        mpv_proxy,
        ytdlp_proxy,
        warnings: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliyt_platform::{PlatformError, PlatformResult};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingSystemProxy {
        result: Result<Option<String>, String>,
        calls: AtomicUsize,
    }

    impl CountingSystemProxy {
        fn ok(val: Option<&str>) -> Self {
            Self {
                result: Ok(val.map(str::to_string)),
                calls: AtomicUsize::new(0),
            }
        }

        fn err(msg: &str) -> Self {
            Self {
                result: Err(msg.to_string()),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl SystemProxy for CountingSystemProxy {
        fn raw_system_proxy(&self) -> PlatformResult<Option<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.clone().map_err(PlatformError::Other)
        }
    }

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn proxy_resolution_priority_disable_explicit_env_system() {
        let sys = CountingSystemProxy::ok(Some("127.0.0.1:7890"));

        // 1) 禁用开关优先于一切，且绝不调用 SystemProxy
        let res_no = resolve_playback_proxy(
            true,
            Some("http://127.0.0.1:9999"),
            Some(&sys),
            map_env(&[("HTTPS_PROXY", "http://127.0.0.1:8888")]),
            |_, _| false,
        );
        assert_eq!(res_no.mpv_proxy, None);
        assert_eq!(res_no.ytdlp_proxy, None);
        assert!(res_no.warnings.is_empty());
        assert_eq!(sys.calls(), 0, "禁用代理时不得读取系统代理");

        // BILIYT_NO_PROXY=1 同样短路且不读系统代理
        let res_env_no = resolve_playback_proxy(
            false,
            Some("http://127.0.0.1:9999"),
            Some(&sys),
            map_env(&[("BILIYT_NO_PROXY", "1")]),
            |_, _| false,
        );
        assert_eq!(res_env_no.mpv_proxy, None);
        assert_eq!(sys.calls(), 0);

        // 2) 显式代理 > 环境变量 > 系统代理（不触碰系统代理）
        let res_explicit = resolve_playback_proxy(
            false,
            Some("http://127.0.0.1:9999"),
            Some(&sys),
            map_env(&[("HTTPS_PROXY", "http://127.0.0.1:8888")]),
            |_, _| false,
        );
        assert_eq!(
            res_explicit.mpv_proxy.as_deref(),
            Some("http://127.0.0.1:9999")
        );
        assert_eq!(
            res_explicit.ytdlp_proxy.as_deref(),
            Some("http://127.0.0.1:9999")
        );
        assert_eq!(sys.calls(), 0);

        // BILIYT_PROXY 同样优先于 HTTPS_PROXY 和系统代理
        let res_biliyt_proxy = resolve_playback_proxy(
            false,
            None,
            Some(&sys),
            map_env(&[
                ("BILIYT_PROXY", "http://127.0.0.1:7777"),
                ("HTTPS_PROXY", "http://127.0.0.1:8888"),
            ]),
            |_, _| false,
        );
        assert_eq!(
            res_biliyt_proxy.mpv_proxy.as_deref(),
            Some("http://127.0.0.1:7777")
        );
        assert_eq!(sys.calls(), 0);

        // 3) 环境变量 HTTPS_PROXY > 系统代理（resolve_proxy_with 内部先查环境变量）
        let res_env = resolve_playback_proxy(
            false,
            None,
            Some(&sys),
            map_env(&[("HTTPS_PROXY", "http://127.0.0.1:8888")]),
            |_, _| false,
        );
        assert_eq!(res_env.mpv_proxy.as_deref(), Some("http://127.0.0.1:8888"));
        assert_eq!(
            res_env.ytdlp_proxy.as_deref(),
            Some("http://127.0.0.1:8888")
        );
        assert_eq!(sys.calls(), 0);

        // 4) 仅系统代理生效（无 scheme 时自动补 http://）
        let res_sys = resolve_playback_proxy(false, None, Some(&sys), map_env(&[]), |_, _| false);
        assert_eq!(res_sys.mpv_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(
            res_sys.ytdlp_proxy.as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert!(res_sys.warnings.is_empty());
        assert_eq!(sys.calls(), 1);

        // 5) 系统代理读取失败时产生告警并按无代理继续
        let sys_err = CountingSystemProxy::err("gsettings timed out");
        let res_err =
            resolve_playback_proxy(false, None, Some(&sys_err), map_env(&[]), |_, _| false);
        assert_eq!(res_err.mpv_proxy, None);
        assert_eq!(res_err.ytdlp_proxy, None);
        assert_eq!(res_err.warnings.len(), 1);
        assert!(res_err.warnings[0].contains("gsettings timed out"));
    }
}
