//! B 站扫码登录状态机：对照 `qr_login_sessdata` 的纯逻辑部分。
//!
//! 网络抽 [`QrTransport`] trait（组装层实现 HTTPS），二维码绘制、.env 落盘
//! 属平台/GUI 层。状态码：0 成功 / 86038 失效 / 86090 已扫待确认 / 86101 未扫 / 其余未知码继续轮询。

use serde_json::Value;

pub const STATUS_WAIT_SCAN: &str = "请用 B 站 App 扫码登录";
pub const STATUS_SCANNED: &str = "已扫码，请在手机上确认…";
pub const STATUS_SUCCESS: &str = "登录成功！";

/// poll 接口相对路径（与 Python `qr_login_sessdata` 一致）。
pub fn poll_path(qrcode_key: &str) -> String {
    format!("/x/passport-login/web/qrcode/poll?qrcode_key={qrcode_key}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollOutcome {
    /// 登录成功，携带 SESSDATA。
    Success(String),
    /// 二维码失效（86038），须重新申请并中止本次登录。
    Expired,
    /// 已扫码，待手机确认（86090），继续轮询。
    ScannedWaiting,
    /// 未扫码（86101），继续轮询不刷屏。
    NotScanned,
    /// code=0 但响应头与 data.url 均未解析到 SESSDATA：原版中止并返回 None。
    MissingSessdata,
    /// 未知状态码（如 99999）：原版忽略并继续轮询直至成功/取消/超时。
    Unknown(i64),
}

impl PollOutcome {
    /// 对应的 UI 状态文案提示（如有）。
    pub fn status_hint(&self) -> Option<&'static str> {
        match self {
            PollOutcome::ScannedWaiting => Some(STATUS_SCANNED),
            PollOutcome::Success(_) => Some(STATUS_SUCCESS),
            _ => None,
        }
    }
}

/// generate 响应解析 → (qr_url, qrcode_key)。
pub fn parse_generate(body: &str) -> Result<(String, String), String> {
    let j: Value = serde_json::from_str(body).map_err(|_| "二维码接口返回异常".to_string())?;
    let code = j.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let msg = j
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(format!("二维码申请失败: {msg}"));
    }
    let data = j.get("data").ok_or("二维码接口返回异常")?;
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .ok_or("二维码接口返回异常")?;
    let key = data
        .get("qrcode_key")
        .and_then(Value::as_str)
        .ok_or("二维码接口返回异常")?;
    Ok((url.to_string(), key.to_string()))
}

/// 从响应头提取 Set-Cookie 中的某个 cookie 值（大小写不敏感，到 `;` 止）。
pub fn extract_cookie(headers: &str, name: &str) -> Option<String> {
    for line in headers.lines() {
        let line = line.trim();
        let Some(rest) = strip_prefix_ci(line, "set-cookie:") else {
            continue;
        };
        let pair = rest.trim().split(';').next().unwrap_or("").trim();
        if let Some((k, v)) = pair.split_once('=') {
            if k.trim().eq_ignore_ascii_case(name) {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    // get() 在非 char boundary 处返回 None，避免中文行切片 panic
    match s.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(prefix) => s.get(prefix.len()..),
        _ => None,
    }
}

/// generate 的 buvid3 cookie（poll 须携带），返回 `buvid3=...` 串。
pub fn extract_buvid3_cookie(headers: &str) -> Option<String> {
    // 原版保留响应头里的原始大小写键名
    for line in headers.lines() {
        let Some(rest) = strip_prefix_ci(line.trim(), "set-cookie:") else {
            continue;
        };
        let pair = rest.trim().split(';').next().unwrap_or("").trim();
        if let Some((k, v)) = pair.split_once('=') {
            if k.trim().eq_ignore_ascii_case("buvid3") {
                return Some(format!("{}={}", k.trim(), v.trim()));
            }
        }
    }
    None
}

/// SESSDATA 兜底：部分网关把它放在 data.url 的 query 里。
pub fn sessdata_from_url(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for part in query.split(['&', ';']) {
        if let Some(v) = part.strip_prefix("SESSDATA=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// poll 状态码分类。code=0 时 SESSDATA 先取 Set-Cookie，兜底 data.url query。
pub fn classify_poll(code: i64, headers: &str, data_url: &str) -> PollOutcome {
    match code {
        0 => match extract_cookie(headers, "SESSDATA")
            .filter(|s| !s.is_empty())
            .or_else(|| sessdata_from_url(data_url))
        {
            Some(s) if !s.is_empty() => PollOutcome::Success(s),
            _ => PollOutcome::MissingSessdata,
        },
        86038 => PollOutcome::Expired,
        86090 => PollOutcome::ScannedWaiting,
        86101 => PollOutcome::NotScanned,
        other => PollOutcome::Unknown(other),
    }
}

/// poll 响应体解析 → (code, data.url)。字段缺失按原版默认 code=-1。
pub fn parse_poll_body(body: &str) -> Result<(i64, String), String> {
    let j: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let data = j.get("data").cloned().unwrap_or(Value::Null);
    let code = data.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((code, url))
}

/// 网络传输抽象：返回 (响应头原文, 响应体)。
pub trait QrTransport {
    fn generate(&mut self) -> Result<(String, String), String>;
    fn poll(&mut self, qrcode_key: &str, cookie: &str) -> Result<(String, String), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrState {
    Idle,
    /// 已申请二维码，等待扫码（携带轮询所需信息）。
    Waiting {
        qr_url: String,
        qrcode_key: String,
        cookie: String,
    },
    Done(String),
    Failed(String),
}

/// 扫码状态机：`start` 申请二维码，`step` 轮询一次。
/// 轮询间隔（原版 2s）、超时（180s）、取消由组装层调度。
pub struct QrLogin<T: QrTransport> {
    transport: T,
    pub state: QrState,
}

impl<T: QrTransport> QrLogin<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            state: QrState::Idle,
        }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn start(&mut self) -> Result<&str, String> {
        let (headers, body) = self.transport.generate()?;
        let (qr_url, qrcode_key) = parse_generate(&body)?;
        let cookie = extract_buvid3_cookie(&headers).unwrap_or_default();
        self.state = QrState::Waiting {
            qr_url,
            qrcode_key,
            cookie,
        };
        match &self.state {
            QrState::Waiting { qr_url, .. } => Ok(qr_url),
            _ => unreachable!(),
        }
    }

    /// 轮询一次。网络/解析失败返回 Err（原版记录后重试，不终止登录）。
    pub fn step(&mut self) -> Result<PollOutcome, String> {
        let (key, cookie) = match &self.state {
            QrState::Waiting {
                qrcode_key, cookie, ..
            } => (qrcode_key.clone(), cookie.clone()),
            QrState::Done(s) => return Ok(PollOutcome::Success(s.clone())),
            QrState::Failed(m) => return Err(m.clone()),
            QrState::Idle => return Err("尚未申请二维码".into()),
        };
        let (headers, body) = self.transport.poll(&key, &cookie)?;
        let (code, data_url) = parse_poll_body(&body)?;
        let outcome = classify_poll(code, &headers, &data_url);
        match &outcome {
            PollOutcome::Success(s) => self.state = QrState::Done(s.clone()),
            PollOutcome::Expired => self.state = QrState::Failed("二维码已失效".into()),
            PollOutcome::MissingSessdata => {
                self.state = QrState::Failed("登录成功但未解析到 SESSDATA".into())
            }
            PollOutcome::ScannedWaiting | PollOutcome::NotScanned | PollOutcome::Unknown(_) => {}
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_parse() {
        let body = r#"{"code":0,"data":{"url":"https://passport.bilibili.com/x/passport-login/web/qrcode?x=1","qrcode_key":"abc"}}"#;
        assert_eq!(parse_generate(body).unwrap().1, "abc");
        assert!(parse_generate(r#"{"code":-400,"message":"请求错误"}"#).is_err());
        assert!(parse_generate("not json").is_err());
    }

    #[test]
    fn cookie_extract() {
        let h = "HTTP/1.1 200 OK\r\nSet-Cookie: buvid3=XYZ123; Path=/; Domain=.bilibili.com\r\nSet-Cookie: b_nut=1; Path=/\r\n";
        assert_eq!(extract_buvid3_cookie(h).as_deref(), Some("buvid3=XYZ123"));
        assert_eq!(extract_cookie(h, "SESSDATA"), None);
        let h2 = "set-cookie: SESSDATA=abc%2Cdef; Expires=...; Path=/";
        assert_eq!(extract_cookie(h2, "sessdata").as_deref(), Some("abc%2Cdef"));
    }

    #[test]
    fn classify_codes() {
        assert_eq!(classify_poll(86101, "", ""), PollOutcome::NotScanned);
        assert_eq!(classify_poll(86090, "", ""), PollOutcome::ScannedWaiting);
        assert_eq!(classify_poll(86038, "", ""), PollOutcome::Expired);
        assert_eq!(classify_poll(99999, "", ""), PollOutcome::Unknown(99999));
        // 成功：头优先，空 Set-Cookie 仍兜底 url，都没有则 MissingSessdata
        assert_eq!(
            classify_poll(0, "Set-Cookie: SESSDATA=tok; Path=/", ""),
            PollOutcome::Success("tok".into())
        );
        assert_eq!(
            classify_poll(
                0,
                "Set-Cookie: SESSDATA=; Path=/",
                "https://x/cb?SESSDATA=tok2&DedeUserID=1"
            ),
            PollOutcome::Success("tok2".into())
        );
        assert_eq!(classify_poll(0, "", ""), PollOutcome::MissingSessdata);
    }

    struct FakeTransport {
        polls: Vec<(String, String)>,
    }
    impl QrTransport for FakeTransport {
        fn generate(&mut self) -> Result<(String, String), String> {
            Ok((
                "Set-Cookie: buvid3=B1; Path=/".into(),
                r#"{"code":0,"data":{"url":"https://qr","qrcode_key":"K1"}}"#.into(),
            ))
        }
        fn poll(&mut self, key: &str, cookie: &str) -> Result<(String, String), String> {
            assert_eq!(key, "K1");
            assert_eq!(cookie, "buvid3=B1");
            Ok(self.polls.remove(0))
        }
    }

    #[test]
    fn state_machine_flow_including_unknown_continue() {
        let t = FakeTransport {
            polls: vec![
                ("".into(), r#"{"data":{"code":86101}}"#.into()),
                ("".into(), r#"{"data":{"code":99999}}"#.into()),
                ("".into(), r#"{"data":{"code":86090}}"#.into()),
                (
                    "Set-Cookie: SESSDATA=final; Path=/".into(),
                    r#"{"data":{"code":0}}"#.into(),
                ),
            ],
        };
        let mut qr = QrLogin::new(t);
        assert_eq!(qr.start().unwrap(), "https://qr");
        assert_eq!(qr.step().unwrap(), PollOutcome::NotScanned);
        assert_eq!(qr.step().unwrap(), PollOutcome::Unknown(99999));
        assert!(matches!(qr.state, QrState::Waiting { .. }));
        assert_eq!(qr.step().unwrap(), PollOutcome::ScannedWaiting);
        assert_eq!(qr.step().unwrap(), PollOutcome::Success("final".into()));
        assert_eq!(qr.state, QrState::Done("final".into()));
    }

    #[test]
    fn missing_sessdata_transitions_to_failed() {
        let t = FakeTransport {
            polls: vec![("".into(), r#"{"data":{"code":0}}"#.into())],
        };
        let mut qr = QrLogin::new(t);
        qr.start().unwrap();
        assert_eq!(qr.step().unwrap(), PollOutcome::MissingSessdata);
        assert!(matches!(qr.state, QrState::Failed(_)));
    }

    #[test]
    fn review_cookie_extract_multibyte_no_panic() {
        // 响应头混入中文行时切片不得 panic
        assert_eq!(
            extract_cookie(
                "中文中文中文中文\nSet-Cookie: SESSDATA=tok; Path=/",
                "SESSDATA"
            )
            .as_deref(),
            Some("tok")
        );
        assert_eq!(extract_buvid3_cookie("中文中文中文中文"), None);
    }
}
