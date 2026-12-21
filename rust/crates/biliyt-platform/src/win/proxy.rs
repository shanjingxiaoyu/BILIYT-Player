//! Windows 系统代理注册表读取（实现 [`SystemProxy`]）。
//!
//! 仅负责从 `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` 提取原始代理串；
//! 环境变量优先级、PAC 识别、SOCKS 同机 HTTP 端口探测一律复用 `biliyt_platform::resolve_proxy`。

use biliyt_core::proxy::{classify, normalize_system_proxy, ProxyKind};

use crate::traits::{PlatformError, PlatformResult, SystemProxy};
use crate::win::ffi::{
    reg_open_key, reg_query_dword, reg_query_string, HKEY_CURRENT_USER, KEY_READ,
};

/// Windows 默认系统代理注册表子键（HKCU 下）。
pub const DEFAULT_INTERNET_SETTINGS_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

/// Windows 系统代理实现（支持注入测试子键，避免污染真实系统代理配置）。
#[derive(Debug, Clone)]
pub struct WindowsSystemProxy {
    subkey: String,
}

impl WindowsSystemProxy {
    /// 构造默认实例，读取 HKCU `Internet Settings`。
    pub fn new() -> Self {
        Self {
            subkey: DEFAULT_INTERNET_SETTINGS_SUBKEY.to_string(),
        }
    }

    /// 使用自定义 HKCU 子键构造（专供气密测试使用）。
    pub fn with_subkey(subkey: impl Into<String>) -> Self {
        Self {
            subkey: subkey.into(),
        }
    }

    pub fn subkey(&self) -> &str {
        &self.subkey
    }
}

impl Default for WindowsSystemProxy {
    fn default() -> Self {
        Self::new()
    }
}

/// 解析 Windows 注册表 `ProxyServer` 原始字符串（纯函数）。
///
/// 支持全部常见形态：
/// 1. 单值 `host:port`（如 `127.0.0.1:7890`）：原样返回，由通用层 `normalize_system_proxy` 补 `http://`；
/// 2. 单值带 scheme（如 `http://127.0.0.1:7890`、`socks5://127.0.0.1:1080`、含 `=` 查询串的 PAC URL）：原样返回；
/// 3. 分号分隔多协议映射 `http=h:1;https=h:2;ftp=h:3;socks=h:4`：
///    - 优先选 `https=`，其次 `http=`；
///    - 仅存在 `socks=` / `socks5=` / `socks4=` 时补对应 `socks5://` / `socks4://` 前缀
///      （若值已带 `://` 则原样保留），对齐 `biliyt_core::proxy::classify` 识别规则；
///    - 仅存在 `ftp=` 或全部为空段时返回 `None`。
pub fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 若 `://` 出现在首个 `=` 之前（或不含 `=`），说明是单个完整 URL（含带查询参数的 PAC URL）
    let scheme_pos = trimmed.find("://");
    let eq_pos = trimmed.find('=');
    let is_protocol_map = match (scheme_pos, eq_pos) {
        (_, None) => false,
        (Some(sp), Some(ep)) => ep < sp,
        (None, Some(_)) => true,
    };

    if !is_protocol_map {
        return Some(trimmed.to_string());
    }

    let mut https_val: Option<String> = None;
    let mut http_val: Option<String> = None;
    let mut socks_val: Option<(String, String)> = None;

    for segment in trimmed.split(';') {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        let Some((k, v)) = seg.split_once('=') else {
            continue;
        };
        let proto = k.trim().to_ascii_lowercase();
        let addr = v.trim();
        if addr.is_empty() {
            continue;
        }
        match proto.as_str() {
            "https" if https_val.is_none() => https_val = Some(addr.to_string()),
            "http" if http_val.is_none() => http_val = Some(addr.to_string()),
            "socks" | "socks5" | "socks4" if socks_val.is_none() => {
                socks_val = Some((proto, addr.to_string()));
            }
            _ => {}
        }
    }

    if let Some(addr) = https_val.or(http_val) {
        return Some(addr);
    }

    if let Some((proto, addr)) = socks_val {
        if addr.contains("://") {
            return Some(addr);
        }
        let scheme = if proto == "socks4" {
            "socks4"
        } else {
            "socks5"
        };
        return Some(format!("{scheme}://{addr}"));
    }

    None
}

impl SystemProxy for WindowsSystemProxy {
    fn raw_system_proxy(&self) -> PlatformResult<Option<String>> {
        let Some(key) =
            reg_open_key(HKEY_CURRENT_USER, &self.subkey, KEY_READ).map_err(PlatformError::Io)?
        else {
            return Ok(None);
        };

        let proxy_enable = reg_query_dword(&key, "ProxyEnable")
            .map_err(PlatformError::Io)?
            .unwrap_or(0);

        if proxy_enable != 0 {
            if let Some(server) =
                reg_query_string(&key, "ProxyServer").map_err(PlatformError::Io)?
            {
                if let Some(parsed) = parse_windows_proxy_server(&server) {
                    return Ok(Some(parsed));
                }
            }
        }

        // ProxyEnable 为 0/缺失（或未填可用 ProxyServer）时检查 AutoConfigURL（PAC 自动配置脚本）：
        // - 若 core `classify` 能识别为 `ProxyKind::Pac`（含 `.pac` 与 `://`），原样返回走通用 PAC 告警；
        // - 否则（例如 `http://wpad.corp/wpad.dat`）在 Windows 后端拦截并返回明确错误，避免被通用层误当
        //   HTTP 代理喂给 mpv `--http-proxy` / yt-dlp `--proxy`，`resolve_proxy_with` 会将其记入 warnings
        //   并按无代理继续。
        if let Some(pac) = reg_query_string(&key, "AutoConfigURL").map_err(PlatformError::Io)? {
            let trimmed = pac.trim();
            if !trimmed.is_empty() {
                let recognized_as_pac = normalize_system_proxy(trimmed)
                    .is_some_and(|norm| classify(&norm) == ProxyKind::Pac);
                if recognized_as_pac {
                    return Ok(Some(trimmed.to_string()));
                }
                return Err(PlatformError::Other(format!(
                    "检测到 PAC 自动配置脚本（{trimmed}），无法自动解析实际代理地址，请改用固定 HTTP/SOCKS 代理或设置代理环境变量"
                )));
            }
        }

        Ok(None)
    }
}
