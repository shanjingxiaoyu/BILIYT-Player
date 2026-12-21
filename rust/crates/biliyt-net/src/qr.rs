//! B 站扫码登录网络传输实现：实现 `biliyt_core::qr::QrTransport`。
//!
//! 走独立直连（`.no_proxy()` + `rustls`）客户端，提取 `Set-Cookie` 响应头原文并透传 `buvid3` Cookie。

use crate::http_util::{
    build_direct_client, format_set_cookie_headers, is_timeout_error, read_text_response,
};
use biliyt_core::mpv::UA;
use biliyt_core::qr::{poll_path, QrTransport};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, COOKIE, USER_AGENT};
use std::fmt;
use std::time::Duration;

pub const DEFAULT_PASSPORT_BASE: &str = "https://passport.bilibili.com";
const GENERATE_PATH: &str = "/x/passport-login/web/qrcode/generate";
const DEFAULT_QR_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct BiliQrConfig {
    pub base_url: String,
    pub timeout: Duration,
    pub timeout_retries: usize,
}

impl Default for BiliQrConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_PASSPORT_BASE.to_string(),
            timeout: DEFAULT_QR_TIMEOUT,
            timeout_retries: 1,
        }
    }
}

pub struct BiliQrTransport {
    client: Client,
    base_url: String,
    timeout_retries: usize,
}

impl fmt::Debug for BiliQrTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BiliQrTransport")
            .field("base_url", &self.base_url)
            .field("timeout_retries", &self.timeout_retries)
            .finish()
    }
}

impl BiliQrTransport {
    pub fn new(config: BiliQrConfig) -> Result<Self, String> {
        let client = build_direct_client(config.timeout)
            .map_err(|e| format!("创建扫码 HTTP 客户端失败: {e}"))?;
        Ok(Self {
            client,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            timeout_retries: config.timeout_retries,
        })
    }

    pub fn with_default() -> Result<Self, String> {
        Self::new(BiliQrConfig::default())
    }

    fn get_raw(&self, path: &str, cookie: Option<&str>) -> Result<(String, String), String> {
        let url = format!("{}{}", self.base_url, path);
        let max_attempts = self.timeout_retries.saturating_add(1);
        for attempt in 1..=max_attempts {
            let mut req = self
                .client
                .get(&url)
                .header(USER_AGENT, UA)
                .header(ACCEPT, "application/json");
            if let Some(c) = cookie.filter(|s| !s.is_empty()) {
                req = req.header(COOKIE, c);
            }
            match req.send() {
                Ok(resp) => {
                    let (status, headers, body) = match read_text_response(resp) {
                        Ok(res) => res,
                        Err(e) => {
                            if is_timeout_error(&e) {
                                if attempt < max_attempts {
                                    continue;
                                }
                                return Err(format!("扫码请求超时（尝试 {max_attempts} 次）"));
                            }
                            return Err(format!("扫码网络请求失败: {e}"));
                        }
                    };
                    if !body.is_empty() && serde_json::from_str::<serde_json::Value>(&body).is_ok()
                    {
                        return Ok((format_set_cookie_headers(&headers), body));
                    }
                    if !(200..300).contains(&status) {
                        return Err(format!("扫码接口返回 HTTP {status}"));
                    }
                    if body.is_empty() {
                        return Err("扫码接口返回空响应体".to_string());
                    }
                    return Ok((format_set_cookie_headers(&headers), body));
                }
                Err(e) => {
                    if is_timeout_error(&e) {
                        if attempt < max_attempts {
                            continue;
                        }
                        return Err(format!("扫码请求超时（尝试 {max_attempts} 次）"));
                    }
                    return Err(format!("扫码网络请求失败: {e}"));
                }
            }
        }
        Err(format!("扫码请求超时（尝试 {max_attempts} 次）"))
    }
}

impl QrTransport for BiliQrTransport {
    fn generate(&mut self) -> Result<(String, String), String> {
        self.get_raw(GENERATE_PATH, None)
    }

    fn poll(&mut self, qrcode_key: &str, cookie: &str) -> Result<(String, String), String> {
        let path = poll_path(qrcode_key);
        self.get_raw(&path, Some(cookie))
    }
}
