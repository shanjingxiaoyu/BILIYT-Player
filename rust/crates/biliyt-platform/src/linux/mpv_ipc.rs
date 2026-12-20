//! Linux mpv Unix Domain Socket IPC 客户端（实现 [`MpvIpc`]）。
//!
//! 传输协议复用通用层 [`MpvJsonLineConn`]：
//! - `probe_endpoint` 连不上（不存在/被拒绝）返回 `Ok(false)`，连上立刻关闭返回 `Ok(true)`；
//! - `send_command` 走短连接写完即关；
//! - `connect_events` 将 `UnixStream` 配 `250ms` 读超时（严格满足契约 `<= 500ms`）后套入
//!   [`MpvJsonLineConn`]，确保长片无事件期间退出不挂死。

use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::ipc::MpvJsonLineConn;
use crate::traits::{MpvCommand, MpvEventStream, MpvIpc, PlatformResult};

/// 默认长连接读超时（250ms <= 500ms 契约上限）。
pub const DEFAULT_EVENT_READ_TIMEOUT: Duration = Duration::from_millis(250);
/// 契约允许的最大读超时。
pub const MAX_EVENT_READ_TIMEOUT: Duration = Duration::from_millis(500);
/// 默认写超时兜底。
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Linux mpv Unix Domain Socket IPC 后端。
#[derive(Debug, Clone)]
pub struct LinuxMpvIpc {
    endpoint: String,
    event_read_timeout: Duration,
}

impl LinuxMpvIpc {
    /// 以指定 socket 路径构造 IPC 客户端。
    pub fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            event_read_timeout: DEFAULT_EVENT_READ_TIMEOUT,
        }
    }

    /// 覆盖事件流读超时（自动钳制在 `1ms..=500ms` 契约范围内）。
    pub fn with_event_read_timeout(mut self, timeout: Duration) -> Self {
        self.event_read_timeout = timeout.clamp(Duration::from_millis(1), MAX_EVENT_READ_TIMEOUT);
        self
    }
}

impl MpvIpc for LinuxMpvIpc {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn probe_endpoint(&self, _timeout: Duration) -> PlatformResult<bool> {
        match UnixStream::connect(&self.endpoint) {
            Ok(stream) => {
                drop(stream);
                Ok(true)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn send_command(&self, cmd: &MpvCommand, timeout: Duration) -> PlatformResult<()> {
        let stream = UnixStream::connect(&self.endpoint)?;
        let write_timeout = if timeout.is_zero() {
            DEFAULT_WRITE_TIMEOUT
        } else {
            timeout
        };
        stream.set_write_timeout(Some(write_timeout))?;
        let mut conn = MpvJsonLineConn::new(stream);
        conn.send_command(cmd)
    }

    fn connect_events(&self, timeout: Duration) -> PlatformResult<Box<dyn MpvEventStream>> {
        let stream = UnixStream::connect(&self.endpoint)?;
        stream.set_read_timeout(Some(self.event_read_timeout))?;
        let write_timeout = if timeout.is_zero() {
            DEFAULT_WRITE_TIMEOUT
        } else {
            timeout
        };
        stream.set_write_timeout(Some(write_timeout))?;
        Ok(Box::new(MpvJsonLineConn::new(stream)))
    }
}
