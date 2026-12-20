//! YouTube CDN 限流判定与会话缓存（纯逻辑，零网络/时钟依赖）。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 中 `_YT_THROTTLED`、`_YT_THROTTLE_TTL`、
//! `resolve_yt_play` L2104-L2170 与 `_yt_is_throttled` L2189-L2244：
//! - 仅明确 HTTP `403` 判定为 CDN 限流锁片并缓存 `true`。
//! - 仅 HTTP `2xx`（200..=299）判定为不限流并缓存 `false`。
//! - 探测失败（状态码 `0`）、`416`、`5xx`、其他 `4xx`/`3xx` 均不误判、不缓存。
//! - 小文件（`< 4 MiB`）或缺失 `filesize`/`filesize_approx` 或缺失 URL 跳过探测，
//!   且**绝不缓存**“不限流”。
//! - 缓存有效期 30 分钟（1800 秒），按 `(ytdlp_proxy, probe_proxy)` 组合隔离；
//!   代理变化或过期即重新探测。

use crate::yt::safe_int;
use serde_json::Value;

/// 限流缓存有效期（秒）：30 分钟。
pub const THROTTLE_TTL_SECS: f64 = 30.0 * 60.0;

/// 触发中段 Range 探测的最小文件大小（4 MiB）。
pub const MIN_PROBE_FILESIZE: u64 = 4 * 1024 * 1024;

/// 中段 Range 探测字节长度（1 MiB）。
pub const PROBE_RANGE_LEN: u64 = 1024 * 1024;

/// 缓存隔离键：`(ytdlp_proxy, probe_proxy)`（空串代表无代理）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct ProxyKey {
    pub ytdlp_proxy: String,
    pub probe_proxy: String,
}

impl ProxyKey {
    pub fn new(ytdlp_proxy: Option<&str>, probe_proxy: Option<&str>) -> Self {
        Self {
            ytdlp_proxy: ytdlp_proxy.unwrap_or("").to_string(),
            probe_proxy: probe_proxy.unwrap_or("").to_string(),
        }
    }
}

/// 中段有界 Range 探测计划（含闭区间 `bytes={start}-{end}`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRange {
    pub url: String,
    pub start: u64,
    pub end: u64,
}

impl ProbeRange {
    pub fn range_header(&self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

/// 单次探测 HTTP 状态码的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDecision {
    /// HTTP 403：确认 CDN 限流，应缓存 `true`。
    Throttled,
    /// HTTP 2xx：确认未限流，应缓存 `false`。
    NotThrottled,
    /// 0（网络失败）/ 416 / 5xx / 其他状态码：不误判、不缓存。
    Inconclusive,
}

impl ProbeDecision {
    pub fn is_throttled(self) -> bool {
        matches!(self, ProbeDecision::Throttled)
    }

    pub fn should_cache(self) -> bool {
        matches!(self, ProbeDecision::Throttled | ProbeDecision::NotThrottled)
    }
}

/// 仅 403 判限流、仅 2xx 判不限流并缓存；0 / 416 / 5xx / 其他一律不误判、不缓存。
pub fn classify_probe_status(status: u16) -> ProbeDecision {
    if status == 403 {
        ProbeDecision::Throttled
    } else if (200..300).contains(&status) {
        ProbeDecision::NotThrottled
    } else {
        ProbeDecision::Inconclusive
    }
}

/// 根据视频格式元信息计算中段 Range 探测计划；无有效 URL 或大小 `< 4 MiB` 返回 `None`（跳过探测且不缓存）。
pub fn plan_probe_range(
    url: Option<&str>,
    filesize: Option<u64>,
    filesize_approx: Option<u64>,
) -> Option<ProbeRange> {
    let url = url.filter(|s| !s.is_empty())?;
    let size = filesize
        .filter(|&s| s > 0)
        .or_else(|| filesize_approx.filter(|&s| s > 0))
        .unwrap_or(0);
    if size < MIN_PROBE_FILESIZE {
        return None;
    }
    let mid = size / 2;
    Some(ProbeRange {
        url: url.to_string(),
        start: mid,
        end: mid + PROBE_RANGE_LEN - 1,
    })
}

/// 从 `yt-dlp -J` 的格式对象（`video_fmt`）计算探测计划，兼容字符串/浮点脏字段与 `filesize or filesize_approx`。
pub fn plan_probe_range_from_fmt(fmt: &Value) -> Option<ProbeRange> {
    let url = fmt
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let fs = safe_int(fmt.get("filesize"), 0);
    let fsa = safe_int(fmt.get("filesize_approx"), 0);
    let size = if fs > 0 { fs } else { fsa };
    if size < MIN_PROBE_FILESIZE as i64 {
        return None;
    }
    let mid = (size as u64) / 2;
    Some(ProbeRange {
        url: url.to_string(),
        start: mid,
        end: mid + PROBE_RANGE_LEN - 1,
    })
}

/// 对照 `_yt_is_throttled` L2229-L2230：从 `yt-dlp -J --format ...` 输出中选取待探测格式。
pub fn pick_probe_format_from_ytdlp_json(data: &Value) -> Option<&Value> {
    if let Some(req) = data.get("requested_formats").and_then(Value::as_array) {
        if !req.is_empty() {
            return req
                .iter()
                .find(|x| x.get("vcodec").and_then(Value::as_str) != Some("none"))
                .or_else(|| req.first());
        }
    }
    data.is_object().then_some(data)
}

#[derive(Debug, Clone, PartialEq)]
struct ThrottleEntry {
    throttled: bool,
    timestamp_secs: f64,
    proxy_key: ProxyKey,
}

/// 会话级限流缓存（时间由调用方显式注入，保持零 OS/时钟依赖）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThrottleCache {
    entry: Option<ThrottleEntry>,
}

impl ThrottleCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 命中同代理组合且未过期（`now_secs - ts < 1800`）时返回缓存值。
    pub fn lookup(&self, proxy_key: &ProxyKey, now_secs: f64) -> Option<bool> {
        let e = self.entry.as_ref()?;
        if &e.proxy_key == proxy_key && (now_secs - e.timestamp_secs) < THROTTLE_TTL_SECS {
            Some(e.throttled)
        } else {
            None
        }
    }

    /// 记录一次探测返回码：仅 403 与 2xx 写入缓存，其余状态码不改写缓存。
    pub fn record_status(
        &mut self,
        proxy_key: ProxyKey,
        status: u16,
        now_secs: f64,
    ) -> ProbeDecision {
        let decision = classify_probe_status(status);
        match decision {
            ProbeDecision::Throttled => {
                self.entry = Some(ThrottleEntry {
                    throttled: true,
                    timestamp_secs: now_secs,
                    proxy_key,
                });
            }
            ProbeDecision::NotThrottled => {
                self.entry = Some(ThrottleEntry {
                    throttled: false,
                    timestamp_secs: now_secs,
                    proxy_key,
                });
            }
            ProbeDecision::Inconclusive => {}
        }
        decision
    }

    pub fn is_empty(&self) -> bool {
        self.entry.is_none()
    }

    pub fn clear(&mut self) {
        self.entry = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_classification_strictly_403_and_2xx() {
        assert_eq!(classify_probe_status(403), ProbeDecision::Throttled);
        assert!(classify_probe_status(403).is_throttled());
        assert!(classify_probe_status(403).should_cache());

        for code in [200, 206, 299] {
            let d = classify_probe_status(code);
            assert_eq!(d, ProbeDecision::NotThrottled, "code={code}");
            assert!(!d.is_throttled());
            assert!(d.should_cache());
        }

        for code in [0, 301, 302, 400, 404, 416, 429, 500, 502, 503] {
            let d = classify_probe_status(code);
            assert_eq!(d, ProbeDecision::Inconclusive, "code={code}");
            assert!(!d.is_throttled());
            assert!(!d.should_cache());
        }
    }

    #[test]
    fn probe_range_min_filesize_and_approx_fallback() {
        // 恰好 4MiB 触发探测
        let r = plan_probe_range(Some("https://cdn.example/v"), Some(4 * 1024 * 1024), None)
            .expect("4MiB should probe");
        assert_eq!(r.start, 2 * 1024 * 1024);
        assert_eq!(r.end, 3 * 1024 * 1024 - 1);
        assert_eq!(r.range_header(), "bytes=2097152-3145727");

        // 4MiB - 1 跳过探测
        assert_eq!(
            plan_probe_range(
                Some("https://cdn.example/v"),
                Some(4 * 1024 * 1024 - 1),
                None
            ),
            None
        );
        // 缺 filesize 回退 filesize_approx
        let r2 = plan_probe_range(Some("https://cdn.example/v"), Some(0), Some(10_000_000))
            .expect("approx should fallback");
        assert_eq!(r2.start, 5_000_000);
        assert_eq!(r2.end, 5_000_000 + 1024 * 1024 - 1);
        // 缺 URL 或缺大小均跳过
        assert_eq!(plan_probe_range(None, Some(10_000_000), None), None);
        assert_eq!(plan_probe_range(Some(""), Some(10_000_000), None), None);
        assert_eq!(
            plan_probe_range(Some("https://cdn.example/v"), None, None),
            None
        );

        // JSON 入口兼容字符串脏数字
        let fmt =
            json!({"url": "https://cdn.example/v", "filesize": 0, "filesize_approx": "8388608"});
        let r3 = plan_probe_range_from_fmt(&fmt).unwrap();
        assert_eq!(r3.start, 4_194_304);
    }

    #[test]
    fn cache_ttl_proxy_isolation_and_no_cache_on_inconclusive() {
        let mut cache = ThrottleCache::new();
        let k1 = ProxyKey::new(Some("http://127.0.0.1:7890"), Some("http://127.0.0.1:7890"));
        let k2 = ProxyKey::new(Some("socks5://127.0.0.1:1080"), None);

        // 416 / 500 / 0 不缓存
        for code in [0, 416, 500, 503] {
            assert_eq!(
                cache.record_status(k1.clone(), code, 100.0),
                ProbeDecision::Inconclusive
            );
            assert!(cache.is_empty());
            assert_eq!(cache.lookup(&k1, 100.0), None);
        }

        // 403 缓存 true，同 key TTL 内命中，异 key 不命中，满 1800s 过期
        assert_eq!(
            cache.record_status(k1.clone(), 403, 100.0),
            ProbeDecision::Throttled
        );
        assert_eq!(cache.lookup(&k1, 100.0), Some(true));
        assert_eq!(cache.lookup(&k1, 1899.9), Some(true));
        assert_eq!(cache.lookup(&k1, 1900.0), None);
        assert_eq!(cache.lookup(&k2, 100.0), None);

        // 206 缓存 false
        assert_eq!(
            cache.record_status(k2.clone(), 206, 2000.0),
            ProbeDecision::NotThrottled
        );
        assert_eq!(cache.lookup(&k2, 2005.0), Some(false));
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn pick_probe_format_prefers_video_in_requested_formats() {
        let data = json!({
            "requested_formats": [
                {"format_id": "251", "vcodec": "none", "acodec": "opus", "url": "https://a"},
                {"format_id": "303", "vcodec": "vp9", "acodec": "none", "url": "https://v"}
            ]
        });
        let f = pick_probe_format_from_ytdlp_json(&data).unwrap();
        assert_eq!(f["format_id"], "303");

        let single = json!({"format_id": "18", "vcodec": "avc1", "url": "https://m"});
        assert_eq!(
            pick_probe_format_from_ytdlp_json(&single).unwrap()["format_id"],
            "18"
        );
    }
}
