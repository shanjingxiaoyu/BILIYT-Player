//! YouTube CDN 中段 Range 限流探测客户端（`reqwest` + `rustls`，proxy/直连显式可配）。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 的 `_probe_url_range` 与 `biliyt_core::throttle`：
//! - `proxy = Some(url)` 时经该 HTTP 代理探测；`proxy = None` 时显式 `.no_proxy()` 直连。
//! - 任何网络失败、超时或响应体读取异常均返回状态码 `0`（由 `throttle` 判定为 `Inconclusive` 且不缓存）。

use crate::http_util::{append_sanitized_headers, build_proxied_client};
use biliyt_core::throttle::{ProbeDecision, ProbeRange, ProxyKey, ThrottleCache};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, RANGE};
use std::fmt;
use std::io;
use std::time::Duration;

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_SKIP_HEADERS: [&str; 4] = ["host", "range", "content-length", "accept-encoding"];

#[derive(Debug, Clone)]
pub struct YtProbeConfig {
    pub proxy: Option<String>,
    pub timeout: Duration,
}

impl Default for YtProbeConfig {
    fn default() -> Self {
        Self {
            proxy: None,
            timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }
}

#[derive(Debug)]
pub struct YtProbeError(pub String);

impl fmt::Display for YtProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "创建 YouTube 探测客户端失败: {}", self.0)
    }
}

impl std::error::Error for YtProbeError {}

pub struct YtProbeClient {
    client: Client,
    proxy: Option<String>,
}

impl fmt::Debug for YtProbeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YtProbeClient")
            .field("proxy", &self.proxy)
            .finish()
    }
}

impl YtProbeClient {
    pub fn new(config: YtProbeConfig) -> Result<Self, YtProbeError> {
        let proxy = config
            .proxy
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let client = build_proxied_client(proxy.as_deref(), config.timeout)
            .map_err(|e| YtProbeError(e.to_string()))?;
        Ok(Self { client, proxy })
    }

    pub fn direct(timeout: Duration) -> Result<Self, YtProbeError> {
        Self::new(YtProbeConfig {
            proxy: None,
            timeout,
        })
    }

    pub fn with_proxy(proxy: impl Into<String>, timeout: Duration) -> Result<Self, YtProbeError> {
        Self::new(YtProbeConfig {
            proxy: Some(proxy.into()),
            timeout,
        })
    }

    /// 对给定 `ProbeRange` 发一次有界 `Range: bytes=start-end` GET 请求，返回 HTTP 状态码；
    /// 失败/超时返回 `0`。
    pub fn probe_range(&self, range: &ProbeRange, headers: &[(String, String)]) -> u16 {
        let mut hdrs = HeaderMap::new();
        append_sanitized_headers(&mut hdrs, headers, &PROBE_SKIP_HEADERS);
        if !hdrs.contains_key(ACCEPT) {
            hdrs.insert(ACCEPT, HeaderValue::from_static("*/*"));
        }
        let Ok(range_val) = HeaderValue::from_str(&range.range_header()) else {
            return 0;
        };
        hdrs.insert(RANGE, range_val);

        let Ok(mut resp) = self.client.get(&range.url).headers(hdrs).send() else {
            return 0;
        };
        let status = resp.status().as_u16();
        if io::copy(&mut resp, &mut io::sink()).is_err() {
            return 0;
        }
        status
    }

    /// 探测并直接写入 `biliyt_core::throttle::ThrottleCache`。
    pub fn probe_and_record(
        &self,
        cache: &mut ThrottleCache,
        proxy_key: ProxyKey,
        range: &ProbeRange,
        headers: &[(String, String)],
        now_secs: f64,
    ) -> (u16, ProbeDecision) {
        let status = self.probe_range(range, headers);
        let decision = cache.record_status(proxy_key, status, now_secs);
        (status, decision)
    }
}
