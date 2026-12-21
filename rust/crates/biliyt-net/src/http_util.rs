use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, SET_COOKIE};
use reqwest::Proxy;
use std::error::Error;
use std::time::Duration;

/// 构造不走任何代理（显式 `.no_proxy()`）的 `rustls` 同步 HTTP 客户端。
pub(crate) fn build_direct_client(timeout: Duration) -> Result<Client, reqwest::Error> {
    Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(timeout)
        .build()
}

/// 构造可配代理的 `rustls` 同步 HTTP 客户端：
/// - `Some(url)`（非空）：显式经该代理访问；
/// - `None` / 空串：显式 `.no_proxy()` 直连（不读取环境变量或系统代理）。
pub(crate) fn build_proxied_client(
    proxy: Option<&str>,
    timeout: Duration,
) -> Result<Client, reqwest::Error> {
    let builder = Client::builder().timeout(timeout).connect_timeout(timeout);
    match proxy.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => builder.proxy(Proxy::all(url)?).build(),
        None => builder.no_proxy().build(),
    }
}

/// 判断 `reqwest::Error` 是否属于超时（用于连接/读取超时重试）。
pub(crate) fn is_timeout_error(err: &reqwest::Error) -> bool {
    if err.is_timeout() {
        return true;
    }
    let mut cur: Option<&(dyn std::error::Error + 'static)> = err.source();
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
        cur = e.source();
    }
    false
}

/// 将响应中的所有 `Set-Cookie` 头格式化为 `Set-Cookie: <val>\r\n` 文本块，
/// 供 `biliyt_core::qr::{extract_cookie, extract_buvid3_cookie}` 解析。
pub(crate) fn format_set_cookie_headers(headers: &HeaderMap) -> String {
    let mut out = String::new();
    for val in headers.get_all(SET_COOKIE) {
        let s = String::from_utf8_lossy(val.as_bytes());
        out.push_str("Set-Cookie: ");
        out.push_str(&s);
        out.push_str("\r\n");
    }
    out
}

/// 将 `(k, v)` 切片安全写入 `HeaderMap`（跳过空键、hop-by-hop 头及含非法字符的项）。
pub(crate) fn append_sanitized_headers(
    map: &mut HeaderMap,
    headers: &[(String, String)],
    skip_names: &[&str],
) {
    for (k, v) in headers {
        let kt = k.trim();
        if kt.is_empty() {
            continue;
        }
        let kl = kt.to_ascii_lowercase();
        if skip_names.contains(&kl.as_str()) {
            continue;
        }
        let clean_v = v.replace(['\r', '\n'], "");
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(kt.as_bytes()),
            HeaderValue::from_str(&clean_v),
        ) {
            map.insert(name, val);
        }
    }
}

/// 读取阻塞响应全部文本，确保在请求生命周期内完成错误分类。
pub(crate) fn read_text_response(
    resp: Response,
) -> Result<(u16, HeaderMap, String), reqwest::Error> {
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp.text()?;
    Ok((status, headers, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_headers_skips_hop_by_hop_and_strips_crlf() {
        let mut map = HeaderMap::new();
        append_sanitized_headers(
            &mut map,
            &[
                ("".into(), "ignored".into()),
                ("Host".into(), "evil.com".into()),
                ("Range".into(), "bytes=0-1".into()),
                ("User-Agent".into(), "UA\r\nInjected".into()),
                ("X-Custom".into(), "val".into()),
            ],
            &["host", "range", "content-length", "accept-encoding"],
        );
        assert!(!map.contains_key("host"));
        assert!(!map.contains_key("range"));
        assert_eq!(
            map.get("user-agent").unwrap().to_str().unwrap(),
            "UAInjected"
        );
        assert_eq!(map.get("x-custom").unwrap().to_str().unwrap(), "val");
    }

    #[test]
    fn format_set_cookie_headers_preserves_multiple_cookies() {
        let mut map = HeaderMap::new();
        map.append(
            SET_COOKIE,
            HeaderValue::from_static("buvid3=FAKE_B3; Path=/"),
        );
        map.append(
            SET_COOKIE,
            HeaderValue::from_static("SESSDATA=FAKE_SD; Path=/"),
        );
        let txt = format_set_cookie_headers(&map);
        assert!(txt.contains("Set-Cookie: buvid3=FAKE_B3; Path=/\r\n"));
        assert!(txt.contains("Set-Cookie: SESSDATA=FAKE_SD; Path=/\r\n"));
    }
}
