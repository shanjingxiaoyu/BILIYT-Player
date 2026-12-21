//! 传输无关的 mpv JSON 行协议骨架与单实例热唤起消息编解码。
//!
//! 本模块不绑定任何操作系统传输原语（不引入 `interprocess` 等未验证依赖）：
//! - [`MpvJsonLineConn`] 包裹任意 `Read + Write` 流，T10（命名管道文件句柄）与 T13（Unix Domain Socket）
//!   套进来即可获得完整行缓冲、分片拼包、单行多对象拆分与坏行容错能力；
//! - [`ActivationMessage`] 编解码采用版本化单行 JSON，解码侧强制执行体积上限与 `http(s)://` 二次校验。

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};

use serde_json::{json, Value};

use crate::traits::{MpvCommand, MpvEventRead, MpvEventStream, PlatformError, PlatformResult};

/// mpv JSON IPC 单行最大允许字节数（1 MiB），防止不发换行符的对端耗尽内存。
pub const MPV_IPC_MAX_LINE_BYTES: usize = 1024 * 1024;
/// 单实例热唤起协议版本号。
pub const ACTIVATION_PROTOCOL_VERSION: u32 = 1;
/// 单条热唤起消息最大允许字节数（防恶意或异常对端发超大帧耗尽内存）。
pub const ACTIVATION_MAX_BYTES: usize = 8192;

// ============================================================================
// mpv JSON 行协议
// ============================================================================

/// 将 [`MpvCommand`] 编码为 mpv JSON IPC 单行命令（`{"command":[...]}\n`）。
///
/// 严格保留 `serde_json::Value` 的真实类型（例如 `observe_property` 的 `id` 保持为整数 `2`）。
pub fn encode_mpv_command(cmd: &MpvCommand) -> String {
    let mut s = json!({ "command": cmd.args }).to_string();
    s.push('\n');
    s
}

/// 从单行文本解析一条或多条 mpv JSON 对象事件。
///
/// - 空行或纯空白返回空列表；
/// - 正常单条 JSON 对象返回 1 个元素；
/// - 同一行拼接了多个 JSON 对象（如 `{"event":"a"}{"event":"b"}`）时按顺序全部拆出；
/// - 畸形 JSON 行或非对象值安全跳过，绝不 panic。
pub fn decode_mpv_event_line(line: &str) -> Vec<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return if val.is_object() {
            vec![val]
        } else {
            Vec::new()
        };
    }

    let mut out = Vec::new();
    let stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    for item in stream {
        match item {
            Ok(val) if val.is_object() => out.push(val),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    out
}

/// 传输无关的 mpv JSON 行连接（包裹任意 `Read + Write` 流）。
///
/// 扛住分片到达、单次 read 含多行、一行多条 JSON 对象、空行、坏 JSON 行（跳过不崩）、
/// 非法 UTF-8 字节（替换解码不崩）以及对端关闭（干净返回 `Ok(None)`）。
#[derive(Debug)]
pub struct MpvJsonLineConn<S> {
    reader: BufReader<S>,
    pending: VecDeque<Value>,
    line_buf: Vec<u8>,
}

impl<S: Read + Write> MpvJsonLineConn<S> {
    /// 包裹底层全双工流创建连接。
    pub fn new(stream: S) -> Self {
        Self {
            reader: BufReader::new(stream),
            pending: VecDeque::new(),
            line_buf: Vec::new(),
        }
    }

    /// 取回底层流。
    pub fn into_inner(self) -> S {
        self.reader.into_inner()
    }

    /// 发送一条 mpv JSON 命令并刷出缓冲。
    pub fn send_command(&mut self, cmd: &MpvCommand) -> PlatformResult<()> {
        let payload = encode_mpv_command(cmd);
        let stream = self.reader.get_mut();
        stream.write_all(payload.as_bytes())?;
        stream.flush()?;
        Ok(())
    }

    /// 读取下一条合法 JSON 对象事件：
    /// - 底层流返回 `WouldBlock` / `TimedOut` 时保留 `line_buf` 中已读半行字节并返回 `Ok(MpvEventRead::Timeout)`；
    /// - 单行字节数超过 [`MPV_IPC_MAX_LINE_BYTES`] 时清空缓冲并返回 `Err(PlatformError::InvalidData)` 供会话重连；
    /// - 对端关闭时先消费缓冲中残余合法事件，随后返回 `Ok(MpvEventRead::Eof)`。
    pub fn read_event(&mut self) -> PlatformResult<MpvEventRead> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(MpvEventRead::Event(ev));
            }

            let available = match self.reader.fill_buf() {
                Ok(buf) => buf,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    // 严禁清空 self.line_buf：半行到达后超时，下轮到达剩余字节必须继续拼装
                    return Ok(MpvEventRead::Timeout);
                }
                Err(err) => return Err(err.into()),
            };

            if available.is_empty() {
                if self.line_buf.is_empty() {
                    return Ok(MpvEventRead::Eof);
                }
                let line = String::from_utf8_lossy(&self.line_buf);
                for ev in decode_mpv_event_line(&line) {
                    self.pending.push_back(ev);
                }
                self.line_buf.clear();
                if let Some(ev) = self.pending.pop_front() {
                    return Ok(MpvEventRead::Event(ev));
                }
                return Ok(MpvEventRead::Eof);
            }

            let (take_len, saw_newline) = match available.iter().position(|&b| b == b'\n') {
                Some(idx) => (idx + 1, true),
                None => (available.len(), false),
            };

            if self.line_buf.len() + take_len > MPV_IPC_MAX_LINE_BYTES {
                self.reader.consume(take_len);
                self.line_buf.clear();
                return Err(PlatformError::InvalidData(format!(
                    "mpv IPC 单行长度超出上限 {MPV_IPC_MAX_LINE_BYTES} 字节"
                )));
            }

            self.line_buf.extend_from_slice(&available[..take_len]);
            self.reader.consume(take_len);

            if saw_newline {
                let line = String::from_utf8_lossy(&self.line_buf);
                for ev in decode_mpv_event_line(&line) {
                    self.pending.push_back(ev);
                }
                self.line_buf.clear();
            }
        }
    }
}

impl<S: Read + Write + Send> MpvEventStream for MpvJsonLineConn<S> {
    fn send_command(&mut self, cmd: &MpvCommand) -> PlatformResult<()> {
        MpvJsonLineConn::send_command(self, cmd)
    }

    fn read_event(&mut self) -> PlatformResult<MpvEventRead> {
        MpvJsonLineConn::read_event(self)
    }
}

// ============================================================================
// 单实例热唤起消息编解码
// ============================================================================

/// 单实例间传递的热唤起消息（仅走本机 IPC，绝不经由剪贴板）。
///
/// 协议版本与兼容策略（刻意保持 `v == 1`，不升版本号、不加新消息类型）：
/// - 为什么不升 `v`：旧实例解码器严格要求 `v == 1`，一旦升版本旧实例会直接拒收并丢失整条链接；
///   而旧解码器只读取认识的字段，未知字段会被安全忽略，因此仅在 `open_url` 中增加可选字段 `page_paused`。
/// - 四格兼容矩阵：
///   1. 新冷启动 → 旧常驻：旧解码器忽略未知字段 `page_paused`，链接送到、标志丢弃，退回旧行为直至用户重启旧实例；
///   2. 旧冷启动 → 新常驻：缺 `page_paused` 字段按 `false` 处理，链接正常播放；
///   3. 新冷启动 → 新常驻：`page_paused` 标志完整保留；
///   4. 无标志消息（`page_paused == false`）：编码时不输出 `page_paused` 键，与旧格式逐字一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationMessage {
    /// 打开指定 `http(s)://` 链接。`page_paused` 为真表示油猴脚本已在页面上同步暂停视频。
    OpenUrl { url: String, page_paused: bool },
    /// 将已运行主实例窗口提至前台。
    ShowWindow,
}

/// 校验 URL 仅允许合法 `http://` 或 `https://`（大小写不敏感，拒绝空白/控制字符与空主机段）。
///
/// 转发方和主实例解码侧均须调用本函数——主实例绝不信任管道对端已做过校验。
pub fn validate_http_url(raw: &str) -> PlatformResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::InvalidData("URL 不能为空".to_string()));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(PlatformError::InvalidData(
            "URL 含有非法空白或控制字符".to_string(),
        ));
    }
    let after_scheme = strip_prefix_ci(trimmed, "https://")
        .or_else(|| strip_prefix_ci(trimmed, "http://"))
        .ok_or_else(|| {
            PlatformError::InvalidData("仅放行 http:// 或 https:// 协议链接".to_string())
        })?;

    // 主机段（第一个 '/', '?', '#' 之前）必须非空，拒绝 http://?x、http://#a、http:///path
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return Err(PlatformError::InvalidData("URL 缺少主机地址".to_string()));
    }

    Ok(trimmed.to_string())
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    match s.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(prefix) => s.get(prefix.len()..),
        _ => None,
    }
}

/// 将热唤起消息编码为版本化单行 JSON（末尾带 `\n`）。
///
/// - 编码前校验 `OpenUrl` 仅放行 `http(s)://` 且总长度不超过 [`ACTIVATION_MAX_BYTES`]；
/// - 保持 `v == 1` 不变；`page_paused` 仅在为 `true` 时写入 `"page_paused":true`，
///   为 `false` 时省略该键，确保无标志消息与旧格式逐字一致。
pub fn encode_activation_message(msg: &ActivationMessage) -> PlatformResult<String> {
    let value = match msg {
        ActivationMessage::OpenUrl { url, page_paused } => {
            let clean = validate_http_url(url)?;
            if *page_paused {
                json!({
                    "v": ACTIVATION_PROTOCOL_VERSION,
                    "type": "open_url",
                    "url": clean,
                    "page_paused": true,
                })
            } else {
                json!({
                    "v": ACTIVATION_PROTOCOL_VERSION,
                    "type": "open_url",
                    "url": clean,
                })
            }
        }
        ActivationMessage::ShowWindow => {
            json!({
                "v": ACTIVATION_PROTOCOL_VERSION,
                "type": "show_window",
            })
        }
    };
    let mut line = value.to_string();
    line.push('\n');
    if line.len() > ACTIVATION_MAX_BYTES {
        return Err(PlatformError::InvalidData(format!(
            "热唤起消息长度 {} 超出上限 {}",
            line.len(),
            ACTIVATION_MAX_BYTES
        )));
    }
    Ok(line)
}

/// 解码单行版本化热唤起消息。
///
/// 严格执行：
/// 1. 长度上限 [`ACTIVATION_MAX_BYTES`]（在解析 JSON 之前拦截）；
/// 2. 拒绝内嵌换行符与畸形 JSON；
/// 3. 校验版本号必须等于 [`ACTIVATION_PROTOCOL_VERSION`]（保持 `v == 1`，原因见 [`ActivationMessage`]）；
/// 4. 仅识别 `"open_url"` 与 `"show_window"`，未知类型一律拒绝；
/// 5. `"open_url"` 必须再次通过 [`validate_http_url`] 校验，仅放行 `http(s)://`；
/// 6. 可选字段 `"page_paused"` 仅在 JSON 布尔 `true` 时视为真，缺字段、`false`、非布尔值一律按 `false`
///    处理且链接照收（绝不因标志写乱而丢弃链接）；`"show_window"` 忽略该字段。
pub fn decode_activation_message(raw_line: &str) -> PlatformResult<ActivationMessage> {
    if raw_line.len() > ACTIVATION_MAX_BYTES {
        return Err(PlatformError::InvalidData(format!(
            "热唤起消息长度 {} 超出上限 {}",
            raw_line.len(),
            ACTIVATION_MAX_BYTES
        )));
    }

    let line = raw_line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Err(PlatformError::InvalidData("热唤起消息为空".to_string()));
    }
    if line.contains('\n') || line.contains('\r') {
        return Err(PlatformError::InvalidData(
            "热唤起消息必须为单行 JSON".to_string(),
        ));
    }

    let val: Value = serde_json::from_str(line)
        .map_err(|e| PlatformError::InvalidData(format!("热唤起消息 JSON 解析失败: {e}")))?;
    let obj = val.as_object().ok_or_else(|| {
        PlatformError::InvalidData("热唤起消息根元素必须是 JSON 对象".to_string())
    })?;

    let version = obj
        .get("v")
        .and_then(Value::as_u64)
        .ok_or_else(|| PlatformError::InvalidData("热唤起消息缺少整数版本字段 v".to_string()))?;
    if version != u64::from(ACTIVATION_PROTOCOL_VERSION) {
        return Err(PlatformError::InvalidData(format!(
            "不支持的热唤起协议版本: {version}（期望 {}）",
            ACTIVATION_PROTOCOL_VERSION
        )));
    }

    let msg_type = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| PlatformError::InvalidData("热唤起消息缺少字符串字段 type".to_string()))?;

    match msg_type {
        "open_url" => {
            let raw_url = obj.get("url").and_then(Value::as_str).ok_or_else(|| {
                PlatformError::InvalidData("open_url 消息缺少字符串字段 url".to_string())
            })?;
            let url = validate_http_url(raw_url)?;
            let page_paused = obj
                .get("page_paused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(ActivationMessage::OpenUrl { url, page_paused })
        }
        "show_window" => Ok(ActivationMessage::ShowWindow),
        other => Err(PlatformError::InvalidData(format!(
            "未知的热唤起消息类型: {other}"
        ))),
    }
}

/// 从带缓冲流中按上限安全读取并解码一条热唤起消息；对端立即关闭返回 `Ok(None)`。
///
/// 最多读取 `ACTIVATION_MAX_BYTES + 1` 字节，防止未发送换行符的恶意对端导致无界内存分配。
pub fn read_activation_message<R: BufRead>(
    reader: &mut R,
) -> PlatformResult<Option<ActivationMessage>> {
    let mut buf = Vec::new();
    let limit = (ACTIVATION_MAX_BYTES + 1) as u64;
    let n = reader.take(limit).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > ACTIVATION_MAX_BYTES {
        return Err(PlatformError::InvalidData(format!(
            "热唤起消息超出上限 {ACTIVATION_MAX_BYTES} 字节"
        )));
    }
    let line = std::str::from_utf8(&buf)
        .map_err(|_| PlatformError::InvalidData("热唤起消息不是合法 UTF-8".to_string()))?;
    decode_activation_message(line).map(Some)
}
