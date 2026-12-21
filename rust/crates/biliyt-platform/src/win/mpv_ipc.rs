//! Windows mpv 命名管道 IPC 客户端（实现 [`MpvIpc`]，流包裹进 [`MpvJsonLineConn`]）。
//!
//! - 默认管道名取自 `biliyt_core::mpv::IPC_PIPE`（`\\.\pipe\bili-mpv-ipc`）；
//! - 连接时遇到 `ERROR_PIPE_BUSY` 通过 `WaitNamedPipeW` 退避重试至调用方 `timeout`；
//! - `probe_endpoint` 在端点不存在或超时忙时返回 `Ok(false)`，非预期系统错误返回 `Err`；
//! - 事件长连接底层流 [`NamedPipeStream`] 使用 `PeekNamedPipe` 轮询实现有界读超时（默认 250ms，
//!   严格 `<= 500ms` 硬契约），且仅读取不超过 `avail` 的字节数避免阻塞 `ReadFile`；管道断开映射为
//!   EOF（`Ok(0)`），半行跨超时缓冲由 [`MpvJsonLineConn`] 完整保留。

use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use biliyt_core::mpv::IPC_PIPE;

use crate::env_store::resolve_ipc_path_from_env;
use crate::ipc::{encode_mpv_command, MpvJsonLineConn};
use crate::traits::{MpvCommand, MpvEventStream, MpvIpc, PlatformError, PlatformResult};
use crate::win::ffi::{
    is_pipe_eof_error, last_error_code, last_os_error, os_error_from_win32, to_wide_null,
    write_all_handle, CreateFileW, OwnedHandle, PeekNamedPipe, ReadFile, WaitNamedPipeW, WriteFile,
    DWORD, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA_U32, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT,
    GENERIC_READ, GENERIC_WRITE, OPEN_EXISTING,
};

/// 事件长连接单次读超时（硬契约要求 <= 500ms，取 250ms 兼顾退出响应与低 CPU 轮询）。
pub const DEFAULT_EVENT_READ_TIMEOUT: Duration = Duration::from_millis(250);
const PEEK_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 带读超时语义的 Windows 命名管道双向字节流（包裹进 [`MpvJsonLineConn`] 实现 [`MpvEventStream`]）。
#[derive(Debug)]
pub struct NamedPipeStream {
    handle: OwnedHandle,
    read_timeout: Duration,
}

impl NamedPipeStream {
    /// 包裹已打开的命名管道客户端句柄，并将读超时钳制在 500ms 以内。
    pub fn new(handle: OwnedHandle, read_timeout: Duration) -> Self {
        let clamped = read_timeout.clamp(Duration::from_millis(20), Duration::from_millis(500));
        Self {
            handle,
            read_timeout: clamped,
        }
    }
}

impl Read for NamedPipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let deadline = Instant::now() + self.read_timeout;
        loop {
            let mut avail: DWORD = 0;
            // SAFETY: `self.handle` 是有效的命名管道客户端句柄，`&mut avail` 可写。
            let peek_ok = unsafe {
                PeekNamedPipe(
                    self.handle.as_raw(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut avail,
                    null_mut(),
                )
            };
            if peek_ok == 0 {
                let err = last_error_code();
                if is_pipe_eof_error(err) {
                    return Ok(0);
                }
                return Err(os_error_from_win32(err));
            }

            if avail > 0 {
                let to_read = buf.len().min(avail as usize).min(u32::MAX as usize) as DWORD;
                let mut n_read: DWORD = 0;
                // SAFETY: `to_read <= buf.len()`，且 `PeekNamedPipe` 已确认有至少 `to_read` 字节可读。
                let read_ok = unsafe {
                    ReadFile(
                        self.handle.as_raw(),
                        buf.as_mut_ptr().cast::<c_void>(),
                        to_read,
                        &mut n_read,
                        null_mut(),
                    )
                };
                if read_ok != 0 {
                    return Ok(n_read as usize);
                }
                let err = last_error_code();
                if err == ERROR_MORE_DATA_U32 && n_read > 0 {
                    return Ok(n_read as usize);
                }
                if is_pipe_eof_error(err) {
                    return Ok(0);
                }
                return Err(os_error_from_win32(err));
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "mpv IPC 命名管道读超时",
                ));
            }
            thread::sleep(PEEK_POLL_INTERVAL.min(deadline - now));
        }
    }
}

impl Write for NamedPipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_write = buf.len().min(u32::MAX as usize) as DWORD;
        let mut written: DWORD = 0;
        // SAFETY: `self.handle` 有效，`buf` 至少包含 `to_write` 字节可读内存，`&mut written` 可写。
        let ok = unsafe {
            WriteFile(
                self.handle.as_raw(),
                buf.as_ptr().cast::<c_void>(),
                to_write,
                &mut written,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        // 不调用会阻塞等待对端读空的 `FlushFileBuffers`；`WriteFile` 已直写内核管道缓冲。
        Ok(())
    }
}

/// 打开 mpv 命名管道客户端连接；管道忙时通过 `WaitNamedPipeW` 退避重试至 `timeout`。
fn open_mpv_pipe(pipe_name: &str, timeout: Duration) -> Result<OwnedHandle, (u32, io::Error)> {
    let pipe_wide = to_wide_null(pipe_name);
    let deadline = Instant::now() + timeout;

    loop {
        // SAFETY: `pipe_wide` 为 NUL 结尾宽串，以双向读写方式打开已有 mpv 命名管道。
        let raw = unsafe {
            CreateFileW(
                pipe_wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if let Some(handle) = OwnedHandle::from_raw(raw) {
            return Ok(handle);
        }

        let err = last_error_code();
        if err == ERROR_PIPE_BUSY {
            let now = Instant::now();
            if now >= deadline {
                return Err((
                    err,
                    io::Error::new(io::ErrorKind::TimedOut, os_error_from_win32(err)),
                ));
            }
            let wait_ms = ((deadline - now).as_millis().min(200) as u32).max(1);
            // SAFETY: `pipe_wide` 为 NUL 结尾宽串，等待命名管道实例空闲。
            let _ = unsafe { WaitNamedPipeW(pipe_wide.as_ptr(), wait_ms) };
            continue;
        }

        return Err((err, os_error_from_win32(err)));
    }
}

/// Windows mpv 命名管道 IPC 客户端实现。
#[derive(Debug, Clone)]
pub struct WindowsMpvIpc {
    endpoint: String,
    event_read_timeout: Duration,
}

impl WindowsMpvIpc {
    /// 构造默认 mpv IPC 客户端（绑定 `\\.\pipe\bili-mpv-ipc`）。
    pub fn new() -> Self {
        Self {
            endpoint: IPC_PIPE.to_string(),
            event_read_timeout: DEFAULT_EVENT_READ_TIMEOUT,
        }
    }

    /// 使用指定管道名构造（专供气密测试或显式端点覆盖）。
    pub fn with_pipe(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            event_read_timeout: DEFAULT_EVENT_READ_TIMEOUT,
        }
    }

    /// 调整事件长连接的单次读超时（自动钳制在 20ms..=500ms）。
    pub fn with_event_read_timeout(mut self, timeout: Duration) -> Self {
        self.event_read_timeout =
            timeout.clamp(Duration::from_millis(20), Duration::from_millis(500));
        self
    }
}

impl Default for WindowsMpvIpc {
    fn default() -> Self {
        Self::new()
    }
}

/// 构造默认 Windows mpv IPC 客户端（尊重 `BILIYT_IPC_PATH` 覆盖，默认 `\\.\pipe\bili-mpv-ipc`）。
pub fn default_mpv_ipc() -> WindowsMpvIpc {
    WindowsMpvIpc::with_pipe(resolve_ipc_path_from_env(None, IPC_PIPE))
}

/// 按显式参数 / `BILIYT_IPC_PATH` / 默认 `IPC_PIPE` 构造 Windows mpv IPC 客户端。
pub fn mpv_ipc_from_env(explicit: Option<&str>) -> WindowsMpvIpc {
    WindowsMpvIpc::with_pipe(resolve_ipc_path_from_env(explicit, IPC_PIPE))
}

impl MpvIpc for WindowsMpvIpc {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn probe_endpoint(&self, timeout: Duration) -> PlatformResult<bool> {
        match open_mpv_pipe(&self.endpoint, timeout) {
            Ok(_handle) => Ok(true),
            Err((code, _))
                if code == ERROR_FILE_NOT_FOUND as u32
                    || code == ERROR_PIPE_BUSY
                    || code == ERROR_SEM_TIMEOUT =>
            {
                Ok(false)
            }
            Err((_, err)) => Err(PlatformError::Io(err)),
        }
    }

    fn send_command(&self, cmd: &MpvCommand, timeout: Duration) -> PlatformResult<()> {
        let handle =
            open_mpv_pipe(&self.endpoint, timeout).map_err(|(_, e)| PlatformError::Io(e))?;
        let payload = encode_mpv_command(cmd);
        write_all_handle(&handle, payload.as_bytes()).map_err(PlatformError::Io)?;
        Ok(())
    }

    fn connect_events(&self, timeout: Duration) -> PlatformResult<Box<dyn MpvEventStream>> {
        let handle =
            open_mpv_pipe(&self.endpoint, timeout).map_err(|(_, e)| PlatformError::Io(e))?;
        let stream = NamedPipeStream::new(handle, self.event_read_timeout);
        Ok(Box::new(MpvJsonLineConn::new(stream)))
    }
}
