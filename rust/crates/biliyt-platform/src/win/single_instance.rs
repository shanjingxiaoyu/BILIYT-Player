//! Windows 单实例守卫与热唤起命名管道 IPC（实现 [`SingleInstance`]）。
//!
//! - **互斥体命名取舍**：默认使用 `Local\BiliYTPlayer_SingleInstance`，与 legacy Python 版保持同名，
//!   避免用户电脑上同时跑起 Rust 版与 legacy 日用版两个主实例抢占 mpv 管道。
//! - **热唤起通道**：使用按当前用户 + 会话 ID 隔离的命名管道
//!   `\\.\pipe\BiliYTPlayer_SingleInstance_IPC_<user>_s<session>`（与 mpv IPC 管道隔离，
//!   避免多用户/多会话下全局管道命名空间碰撞），严格走版本化 JSON 行协议
//!   （[`encode_activation_message`] / [`decode_activation_message`]），绝不触碰系统剪贴板。
//! - **防挂死设计**：
//!   1. 无人连接时停止：`WorkerHandle::with_on_stop` 发起一次哑连接唤醒阻塞中的 `ConnectNamedPipe`；
//!   2. 客户端连上不发数据/只发半行：服务端用 `PeekNamedPipe` 轮询配合 ~2 秒总时限与停止标志，
//!      超时立即断开该客户端并继续服务后续请求，绝不死等阻塞 `ReadFile`。

use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::ipc::{
    decode_activation_message, encode_activation_message, ActivationMessage, ACTIVATION_MAX_BYTES,
};
use crate::traits::{
    PlatformError, PlatformResult, SingleInstance, SingleInstanceListener, SingleInstanceOutcome,
    WorkerHandle,
};
use crate::win::ffi::{
    from_wide_bounded, is_pipe_eof_error, last_error_code, last_os_error, os_error_from_win32,
    to_wide_null, write_all_handle, ConnectNamedPipe, CreateFileW, CreateMutexW, CreateNamedPipeW,
    DisconnectNamedPipe, GetCurrentProcessId, GetUserNameW, OwnedHandle, PeekNamedPipe,
    ProcessIdToSessionId, ReadFile, WaitNamedPipeW, DWORD, ERROR_ALREADY_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, FILE_FLAG_FIRST_PIPE_INSTANCE, GENERIC_WRITE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

/// 默认单实例互斥体名称（与 legacy 同名，防 Rust 版与 Python 日用版双开冲突）。
pub const DEFAULT_MUTEX_NAME: &str = r"Local\BiliYTPlayer_SingleInstance";
/// 默认热唤起命名管道前缀（实际管道名追加 `_<user>_s<session>` 按用户与会话隔离）。
pub const DEFAULT_ACTIVATION_PIPE_NAME: &str = r"\\.\pipe\BiliYTPlayer_SingleInstance_IPC";
/// 管道名中用户名段最大长度（截断以控制总长度远低于 Windows 256 字符限制）。
const MAX_PIPE_USER_LEN: usize = 64;

/// 清洗管道名中的用户名段：仅保留 ASCII 字母、数字、`-` 与 `_`，其余字符替换为 `_`，
/// 并截断至 [`MAX_PIPE_USER_LEN`] 个字符；空串或纯空白回退为 `"default"`。
pub fn sanitize_pipe_user_segment(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "default".to_string();
    }
    trimmed
        .chars()
        .take(MAX_PIPE_USER_LEN)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 生成按用户与会话隔离的热唤起命名管道名（监听端与转发端必须共用本函数）。
pub fn format_activation_pipe_name(prefix: &str, session_id: u32, user: &str) -> String {
    let clean_user = sanitize_pipe_user_segment(user);
    format!("{prefix}_{clean_user}_s{session_id}")
}

fn current_session_id() -> u32 {
    let mut sid: DWORD = 0;
    // SAFETY: `GetCurrentProcessId` 无前提条件；`&mut sid` 为有效可写 `DWORD` 指针。
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
    if ok != 0 {
        sid
    } else {
        0
    }
}

fn current_username_from_win32() -> Option<String> {
    let mut buf = [0u16; 257];
    let mut len: DWORD = buf.len() as DWORD;
    // SAFETY: `buf` 长度为 257 个 UTF-16 单元（UNLEN 256 + 结尾 NUL），`len` 传入精确容量。
    let ok = unsafe { GetUserNameW(buf.as_mut_ptr(), &mut len) };
    if ok != 0 {
        let units = (len as usize).min(buf.len());
        let name = from_wide_bounded(&buf[..units]);
        return (!name.trim().is_empty()).then_some(name);
    }
    let err = last_error_code();
    if err == ERROR_INSUFFICIENT_BUFFER && len > 0 {
        let mut dyn_buf = vec![0u16; len as usize];
        let mut dyn_len: DWORD = dyn_buf.len() as DWORD;
        // SAFETY: `dyn_buf` 长度等于上一次调用返回的所需字符数 `len`（含结尾 NUL）。
        let ok2 = unsafe { GetUserNameW(dyn_buf.as_mut_ptr(), &mut dyn_len) };
        if ok2 != 0 {
            let units = (dyn_len as usize).min(dyn_buf.len());
            let name = from_wide_bounded(&dyn_buf[..units]);
            return (!name.trim().is_empty()).then_some(name);
        }
    }
    None
}

fn current_pipe_user() -> String {
    if let Some(name) = current_username_from_win32() {
        return name;
    }
    if let Ok(name) = std::env::var("USERNAME") {
        if !name.trim().is_empty() {
            return name;
        }
    }
    "default".to_string()
}

/// 返回当前进程（当前用户 + 当前会话）的热唤起命名管道名。
pub fn default_activation_pipe_name() -> String {
    format_activation_pipe_name(
        DEFAULT_ACTIVATION_PIPE_NAME,
        current_session_id(),
        &current_pipe_user(),
    )
}

/// 单个客户端连接后等待其发完消息的总时限（防恶意外连占坑不发数据）。
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// 转发端连接命名管道（含竞态重试与忙退避）的总时限。
const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// 读循环与唤醒重试的轮询间隔。
const POLL_STEP: Duration = Duration::from_millis(10);

/// 线程退出标志守卫，确保任意退出路径均置位 `exited`。
struct ExitFlagGuard(Arc<AtomicBool>);

impl Drop for ExitFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Windows 单实例守卫与热唤起实现。
#[derive(Debug, Clone)]
pub struct WindowsSingleInstance {
    mutex_name: String,
    pipe_name: String,
    client_read_timeout: Duration,
    forward_timeout: Duration,
}

impl WindowsSingleInstance {
    /// 构造默认日用单实例守卫（管道名按当前用户 + 会话 ID 隔离）。
    pub fn new() -> Self {
        Self {
            mutex_name: DEFAULT_MUTEX_NAME.to_string(),
            pipe_name: default_activation_pipe_name(),
            client_read_timeout: CLIENT_READ_TIMEOUT,
            forward_timeout: FORWARD_CONNECT_TIMEOUT,
        }
    }

    /// 使用自定义互斥体名与命名管道名构造（专供气密并行测试，避免与日用实例碰撞）。
    pub fn with_names(mutex_name: impl Into<String>, pipe_name: impl Into<String>) -> Self {
        Self {
            mutex_name: mutex_name.into(),
            pipe_name: pipe_name.into(),
            client_read_timeout: CLIENT_READ_TIMEOUT,
            forward_timeout: FORWARD_CONNECT_TIMEOUT,
        }
    }

    /// 调整服务端单客户端读取超时（测试场景可按需覆盖，默认 2 秒）。
    pub fn with_client_read_timeout(mut self, timeout: Duration) -> Self {
        self.client_read_timeout = timeout;
        self
    }

    /// 调整转发连接重试总超时（默认 2 秒）。
    pub fn with_forward_timeout(mut self, timeout: Duration) -> Self {
        self.forward_timeout = timeout;
        self
    }

    pub fn mutex_name(&self) -> &str {
        &self.mutex_name
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }
}

impl Default for WindowsSingleInstance {
    fn default() -> Self {
        Self::new()
    }
}

fn create_activation_pipe_instance(pipe_wide: &[u16]) -> io::Result<OwnedHandle> {
    let in_buf = (ACTIVATION_MAX_BYTES + 1024) as DWORD;
    // 加上 FILE_FLAG_FIRST_PIPE_INSTANCE 防止其他进程抢注同名热唤起管道
    // SAFETY: `pipe_wide` 为 NUL 结尾宽串，创建仅接受本机客户端的字节流命名管道实例。
    let raw = unsafe {
        CreateNamedPipeW(
            pipe_wide.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            in_buf,
            0,
            null(),
        )
    };
    OwnedHandle::from_raw(raw).ok_or_else(last_os_error)
}

/// 以 `PeekNamedPipe` 轮询方式读取单条热唤起消息，严守总时限、字节上限与停止标志。
fn read_activation_bytes_bounded(
    pipe: &OwnedHandle,
    stop: &AtomicBool,
    timeout: Duration,
) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let max_cap = ACTIVATION_MAX_BYTES + 1;
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }

        let mut avail: DWORD = 0;
        // SAFETY: `pipe` 是已连接的有效命名管道服务端句柄，`&mut avail` 可写。
        let peek_ok = unsafe {
            PeekNamedPipe(
                pipe.as_raw(),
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
                break;
            }
            // 其他异常（管道已坏等）直接放弃本次连接
            break;
        }

        if avail > 0 {
            let remaining_cap = max_cap.saturating_sub(buf.len());
            if remaining_cap == 0 {
                break;
            }
            let to_read = (avail as usize).min(remaining_cap).min(chunk.len()) as DWORD;
            let mut n_read: DWORD = 0;
            // SAFETY: `to_read <= chunk.len()`，且已通过 `PeekNamedPipe` 确认至少有 `to_read` 字节可读，
            // 不会无限阻塞。
            let read_ok = unsafe {
                ReadFile(
                    pipe.as_raw(),
                    chunk.as_mut_ptr().cast::<c_void>(),
                    to_read,
                    &mut n_read,
                    null_mut(),
                )
            };
            if read_ok == 0 {
                let err = last_error_code();
                if is_pipe_eof_error(err) {
                    break;
                }
                break;
            }
            if n_read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n_read as usize]);
            if buf.contains(&b'\n') || buf.len() > ACTIVATION_MAX_BYTES {
                break;
            }
            continue;
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(POLL_STEP.min(deadline - now));
    }

    buf
}

fn serve_activation_loop(
    mutex_handle: OwnedHandle,
    first_pipe: OwnedHandle,
    pipe_wide: Vec<u16>,
    stop: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    client_read_timeout: Duration,
    tx: mpsc::Sender<ActivationMessage>,
) {
    // 互斥体句柄固定在此线程栈帧顶部，直至监听线程完全退出后才在 Drop 中关闭
    let _mutex_guard = mutex_handle;
    let _exit_guard = ExitFlagGuard(exited);
    let mut pending_pipe = Some(first_pipe);

    while !stop.load(Ordering::Acquire) {
        let pipe = match pending_pipe.take() {
            Some(p) => p,
            None => match create_activation_pipe_instance(&pipe_wide) {
                Ok(p) => p,
                Err(_) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
            },
        };

        if stop.load(Ordering::Acquire) {
            break;
        }

        // SAFETY: `pipe` 是有效命名管道服务端句柄；停止时 `on_stop` 通过哑连接解除阻塞。
        let conn_ok = unsafe { ConnectNamedPipe(pipe.as_raw(), null_mut()) };
        if conn_ok == 0 {
            let err = last_error_code();
            // ERROR_PIPE_CONNECTED (535)：客户端在 CreateNamedPipeW 后、ConnectNamedPipe 前已连上；
            // ERROR_NO_DATA (232)：客户端连上、写完数据并已提前关闭写端，内核缓冲中仍可能有待读字节。
            if err != ERROR_PIPE_CONNECTED && err != ERROR_NO_DATA {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(POLL_STEP);
                continue;
            }
        }

        if stop.load(Ordering::Acquire) {
            // SAFETY: 已成功连接客户端，退出前断开以释放客户端连接。
            unsafe {
                DisconnectNamedPipe(pipe.as_raw());
            }
            break;
        }

        let raw_bytes = read_activation_bytes_bounded(&pipe, &stop, client_read_timeout);

        // 断开并关闭当前管道实例（下一轮重建新实例，保证客户端收到清晰 EOF）。
        // 已知限制（本单不重构）：drop(pipe) 到下一轮 create_activation_pipe_instance 之间存在极短
        // 0 实例窗口，转发端依赖 forward_activation 的 ERROR_FILE_NOT_FOUND 重试兜底。
        // SAFETY: `pipe` 为当前已连接的服务端命名管道句柄。
        unsafe {
            DisconnectNamedPipe(pipe.as_raw());
        }
        drop(pipe);

        if stop.load(Ordering::Acquire) {
            break;
        }
        // 空连接（含 `on_stop` 哑连接）或超限/畸形/非法协议消息一律静默丢弃，不杀监听线程
        if raw_bytes.is_empty() || raw_bytes.len() > ACTIVATION_MAX_BYTES {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&raw_bytes) else {
            continue;
        };
        let Ok(msg) = decode_activation_message(line) else {
            continue;
        };
        if tx.send(msg).is_err() {
            break;
        }
    }
}

/// 唤醒阻塞在 `ConnectNamedPipe` 上的监听线程（发起一次空连接即关）。
fn wake_activation_server(pipe_wide: &[u16], exited: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !exited.load(Ordering::Acquire) && Instant::now() < deadline {
        // SAFETY: `pipe_wide` 为 NUL 结尾宽串，打开已有命名管道服务端实例作为哑连接唤醒。
        let raw = unsafe {
            CreateFileW(
                pipe_wide.as_ptr(),
                GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if let Some(_dummy) = OwnedHandle::from_raw(raw) {
            // 拿到句柄即完成唤醒，离开作用域关闭（发送 0 字节会被服务端丢弃）
            return;
        }
        let err = last_error_code();
        if err == ERROR_PIPE_BUSY {
            // SAFETY: `pipe_wide` 为 NUL 结尾宽串，短等待 50ms 避免死等。
            unsafe {
                WaitNamedPipeW(pipe_wide.as_ptr(), 50);
            }
        } else if err == ERROR_FILE_NOT_FOUND as u32 {
            thread::sleep(POLL_STEP);
        } else {
            return;
        }
    }
}

impl SingleInstance for WindowsSingleInstance {
    fn acquire(&self) -> PlatformResult<SingleInstanceOutcome> {
        let mutex_wide = to_wide_null(&self.mutex_name);
        // SAFETY: `mutex_wide` 为 NUL 结尾宽串，不要求初始拥有权（`bInitialOwner = 0`）。
        let raw_mutex = unsafe { CreateMutexW(null(), 0, mutex_wide.as_ptr()) };
        // 紧跟 CreateMutexW 立刻获取 GetLastError，中间绝不插任何 Win32 调用
        let err = last_error_code();

        let Some(mutex_handle) = OwnedHandle::from_raw(raw_mutex) else {
            return Err(PlatformError::Io(os_error_from_win32(err)));
        };

        if err == ERROR_ALREADY_EXISTS {
            // 关闭当前进程对已有互斥体的句柄引用，不影响主实例持有的互斥体生命周期
            drop(mutex_handle);
            return Ok(SingleInstanceOutcome::AlreadyRunning);
        }

        let pipe_wide = to_wide_null(&self.pipe_name);
        let first_pipe = create_activation_pipe_instance(&pipe_wide).map_err(PlatformError::Io)?;

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));

        let stop_thread = Arc::clone(&stop);
        let exited_thread = Arc::clone(&exited);
        let pipe_wide_thread = pipe_wide.clone();
        let client_read_timeout = self.client_read_timeout;

        let join = thread::Builder::new()
            .name("biliyt-win-single-instance".to_string())
            .spawn(move || {
                serve_activation_loop(
                    mutex_handle,
                    first_pipe,
                    pipe_wide_thread,
                    stop_thread,
                    exited_thread,
                    client_read_timeout,
                    tx,
                );
            })
            .map_err(PlatformError::Io)?;

        let on_stop = move || {
            wake_activation_server(&pipe_wide, &exited);
        };

        Ok(SingleInstanceOutcome::Primary(SingleInstanceListener {
            receiver: rx,
            handle: WorkerHandle::with_on_stop(stop, on_stop, Some(join)),
        }))
    }

    fn forward_activation(&self, msg: &ActivationMessage) -> PlatformResult<()> {
        let encoded = encode_activation_message(msg)?;
        let pipe_wide = to_wide_null(&self.pipe_name);
        let deadline = Instant::now() + self.forward_timeout;

        loop {
            // SAFETY: `pipe_wide` 为 NUL 结尾宽串，尝试以写权限连接主实例热唤起命名管道。
            let raw = unsafe {
                CreateFileW(
                    pipe_wide.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    0,
                    null_mut(),
                )
            };
            if let Some(handle) = OwnedHandle::from_raw(raw) {
                write_all_handle(&handle, encoded.as_bytes()).map_err(PlatformError::Io)?;
                return Ok(());
            }

            let err = last_error_code();
            let now = Instant::now();
            if now >= deadline {
                return Err(PlatformError::Other(format!(
                    "转发热唤起消息到管道 {} 超时（可能旧版 Python 版正在运行，或主实例刚退出；底层错误: {}）",
                    self.pipe_name,
                    os_error_from_win32(err)
                )));
            }
            let remaining = deadline - now;

            if err == ERROR_PIPE_BUSY {
                let wait_ms = (remaining.as_millis().min(200) as u32).max(1);
                // SAFETY: `pipe_wide` 为 NUL 结尾宽串，按剩余时间片等待管道空闲。
                unsafe {
                    WaitNamedPipeW(pipe_wide.as_ptr(), wait_ms);
                }
            } else if err == ERROR_FILE_NOT_FOUND as u32 {
                // 处理「主实例刚拿到互斥体、管道尚未就绪」或「刚断开上一个客户端正在重建实例」的短暂竞态
                thread::sleep(Duration::from_millis(20).min(remaining));
            } else {
                return Err(PlatformError::Io(os_error_from_win32(err)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_pipe_user_segment_replaces_special_chars_and_empty_fallback() {
        assert_eq!(sanitize_pipe_user_segment("Alice_01-dev"), "Alice_01-dev");
        assert_eq!(
            sanitize_pipe_user_segment(r"DOMAIN\Alice Smith.jr"),
            "DOMAIN_Alice_Smith_jr"
        );
        assert_eq!(sanitize_pipe_user_segment(""), "default");
        assert_eq!(sanitize_pipe_user_segment("   \t "), "default");
    }

    #[test]
    fn sanitize_pipe_user_segment_truncates_long_names() {
        let long = "a".repeat(MAX_PIPE_USER_LEN + 20);
        let cleaned = sanitize_pipe_user_segment(&long);
        assert_eq!(cleaned.len(), MAX_PIPE_USER_LEN);
        assert!(cleaned.chars().all(|c| c == 'a'));
    }

    #[test]
    fn format_activation_pipe_name_isolates_user_and_session() {
        let a_s1 = format_activation_pipe_name(DEFAULT_ACTIVATION_PIPE_NAME, 1, "Alice");
        let b_s1 = format_activation_pipe_name(DEFAULT_ACTIVATION_PIPE_NAME, 1, "Bob");
        let a_s2 = format_activation_pipe_name(DEFAULT_ACTIVATION_PIPE_NAME, 2, "Alice");
        assert_eq!(a_s1, r"\\.\pipe\BiliYTPlayer_SingleInstance_IPC_Alice_s1");
        assert_ne!(a_s1, b_s1);
        assert_ne!(a_s1, a_s2);
    }
}
