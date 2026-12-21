//! Windows 原生剪贴板读取与后台监听（实现 [`ClipboardWatcher`]）。
//!
//! 与 legacy 每 0.3s 强开一次剪贴板不同，监听线程轮询无锁的 `GetClipboardSequenceNumber`，
//! 仅在序列号变化时才调用 `OpenClipboard` 读取文本；并在启动时先投递一次当前非空文本以保留
//! legacy「启动即处理当前剪贴板」体验。

use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::traits::{
    ClipboardCapability, ClipboardEvent, ClipboardWatch, ClipboardWatcher, PlatformError,
    PlatformResult, WorkerHandle,
};
use crate::win::ffi::{
    from_wide_bounded, last_error_code, last_os_error, os_error_from_win32, CloseClipboard,
    GetClipboardData, GetClipboardSequenceNumber, GlobalLock, GlobalSize, GlobalUnlock,
    IsClipboardFormatAvailable, OpenClipboard, CF_UNICODETEXT, ERROR_SUCCESS, HGLOBAL,
};

/// `OpenClipboard` 短暂被其他程序占用时的退避重试序列（总计约 100ms）。
const OPEN_CLIPBOARD_BACKOFF_MS: [u64; 5] = [10, 15, 20, 25, 30];
/// 监听循环休眠切片上限，确保停止标志置位后约 50ms 内（远低于 1 秒契约）即可退出。
const STOP_CHECK_SLICE: Duration = Duration::from_millis(50);

/// RAII 剪贴板打开守卫，离开作用域必调 `CloseClipboard`。
struct ClipboardOpenGuard;

impl Drop for ClipboardOpenGuard {
    fn drop(&mut self) {
        // SAFETY: 仅在 `OpenClipboard` 返回非零成功后构造本守卫，释放时配对调用 `CloseClipboard`。
        unsafe {
            CloseClipboard();
        }
    }
}

/// RAII 全局内存锁守卫，离开作用域必调 `GlobalUnlock`。
struct GlobalLockGuard(HGLOBAL);

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 是已通过 `GlobalLock` 锁定的有效剪贴板内存句柄，配对解锁一次。
        unsafe {
            GlobalUnlock(self.0);
        }
    }
}

/// Windows 剪贴板读取与后台监听实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsClipboard;

impl WindowsClipboard {
    pub fn new() -> Self {
        Self
    }
}

/// 打开剪贴板（被其他程序短暂占用时小退避重试），失败返回最后一次 Win32 错误。
fn open_clipboard_with_retry() -> PlatformResult<ClipboardOpenGuard> {
    let mut last_err = 0u32;
    for (attempt, &delay_ms) in OPEN_CLIPBOARD_BACKOFF_MS.iter().enumerate() {
        // SAFETY: 传入 `NULL` 表示以当前任务为所有者打开系统剪贴板。
        let ok = unsafe { OpenClipboard(null_mut()) };
        if ok != 0 {
            return Ok(ClipboardOpenGuard);
        }
        last_err = last_error_code();
        if attempt + 1 < OPEN_CLIPBOARD_BACKOFF_MS.len() {
            thread::sleep(Duration::from_millis(delay_ms));
        }
    }
    Err(PlatformError::Io(os_error_from_win32(last_err)))
}

/// 按 trait 契约读取 Windows 剪贴板文本：
/// - 剪贴板为空或非文本格式返回 `Ok(String::new())`；
/// - 底层打不开剪贴板或锁内存失败返回 `Err`（绝不以空串静默吞错）。
fn read_clipboard_text_win32() -> PlatformResult<String> {
    let _clip_guard = open_clipboard_with_retry()?;

    // SAFETY: 已成功持有剪贴板打开锁，查询 `CF_UNICODETEXT` 格式是否存在。
    let has_unicode = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) };
    if has_unicode == 0 {
        // 剪贴板为空或当前为图片/文件等非文本内容，按契约返回空串
        return Ok(String::new());
    }

    // SAFETY: 已持有剪贴板打开锁，`GetClipboardData` 返回系统托管的 HGLOBAL（不得手动释放）。
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        let err = last_error_code();
        if err == ERROR_SUCCESS as u32 {
            return Ok(String::new());
        }
        // 二次确认格式是否在竞态中被清空
        // SAFETY: 仍持有剪贴板打开锁。
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
            return Ok(String::new());
        }
        return Err(PlatformError::Io(os_error_from_win32(err)));
    }

    // SAFETY: `handle` 为 `GetClipboardData` 返回的非空全局内存句柄。
    let byte_len = unsafe { GlobalSize(handle) };
    if byte_len < 2 {
        return Ok(String::new());
    }

    // SAFETY: `handle` 为有效非空 HGLOBAL，锁定后由 `_lock_guard` 在退出作用域时解锁。
    let ptr = unsafe { GlobalLock(handle) };
    if ptr.is_null() {
        return Err(PlatformError::Io(last_os_error()));
    }
    let _lock_guard = GlobalLockGuard(handle);

    let max_u16 = byte_len / std::mem::size_of::<u16>();
    // SAFETY: `GlobalLock` 返回至少 `byte_len` 字节可读内存，按 `GlobalSize` 封顶构造 UTF-16 切片，
    // 并在首个 NUL 处截断，绝不越界扫描。
    let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), max_u16) };
    Ok(from_wide_bounded(slice))
}

/// 查询系统剪贴板序列号（无需打开剪贴板）。
fn clipboard_sequence_number_win32() -> u32 {
    // SAFETY: `GetClipboardSequenceNumber` 无前提条件且线程安全。
    unsafe { GetClipboardSequenceNumber() }
}

/// 分片休眠：把较长的 `dur` 拆为不超过 [`STOP_CHECK_SLICE`] 的小片，每片前检查停止标志。
fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    if dur.is_zero() {
        return;
    }
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(STOP_CHECK_SLICE));
    }
}

/// 可注入序列号源与文本源的剪贴板监听核心循环（供气密单元测试复用，不碰真实剪贴板）。
///
/// 行为约定：
/// 1. **启动首读**：保留 legacy「启动即处理当前剪贴板」行为——若启动瞬间剪贴板已有非空文本，
///    先投递一次并记为 `last_text`；
/// 2. **序列号驱动**：后续仅在 `get_seq()` 发生变化时调用 `read_text()`；
/// 3. **内容去重**：序列号变化但文本与上次投递内容相同时不重复投递；剪贴板清空/变非文本时重置去重记忆；
/// 4. **瞬态容错**：若 `read_text()` 返回短暂错误，不推进 `last_seq`，下轮重试；
/// 5. **快速退出**：休眠按 50ms 切片检查 `stop`，停止后远快于 1 秒退出。
pub fn run_clipboard_watch_loop<FSeq, FRead>(
    poll_interval: Duration,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<ClipboardEvent>,
    mut get_seq: FSeq,
    mut read_text: FRead,
) where
    FSeq: FnMut() -> u32,
    FRead: FnMut() -> PlatformResult<String>,
{
    let effective_interval = if poll_interval.is_zero() {
        Duration::from_millis(10)
    } else {
        poll_interval
    };

    let mut last_seq = get_seq();
    let mut last_text: Option<String> = None;
    let mut pending_initial_read = true;

    // 启动首读：保留 legacy「启动即处理当前剪贴板」行为（剪贴板已有非空文本时先投递一次）；
    // 若首读遇剪贴板短暂被占用返回 Err，则保留 pending_initial_read = true，下一轮无论序列号是否变化必重试。
    if !stop.load(Ordering::Acquire) {
        if let Ok(text) = read_text() {
            pending_initial_read = false;
            if !text.is_empty() {
                last_text = Some(text.clone());
                if tx.send(ClipboardEvent { text }).is_err() {
                    return;
                }
            }
        }
    }

    while !stop.load(Ordering::Acquire) {
        sleep_interruptible(effective_interval, &stop);
        if stop.load(Ordering::Acquire) {
            break;
        }

        let seq = get_seq();
        if !pending_initial_read && seq == last_seq {
            continue;
        }

        match read_text() {
            Ok(text) => {
                last_seq = seq;
                pending_initial_read = false;
                if text.is_empty() {
                    last_text = None;
                } else if last_text.as_deref() != Some(text.as_str()) {
                    last_text = Some(text.clone());
                    if tx.send(ClipboardEvent { text }).is_err() {
                        break;
                    }
                }
            }
            Err(_) => {
                // 剪贴板短暂被占用等错误：不推进 last_seq 且保留 pending_initial_read，下个轮询片重试
            }
        }
    }
}

/// 用自定义假源启动剪贴板后台监听会话（供单元测试验证投递、去重与快速停止）。
pub fn start_clipboard_watch_with<FSeq, FRead>(
    poll_interval: Duration,
    get_seq: FSeq,
    read_text: FRead,
) -> PlatformResult<ClipboardWatch>
where
    FSeq: FnMut() -> u32 + Send + 'static,
    FRead: FnMut() -> PlatformResult<String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let join = thread::Builder::new()
        .name("biliyt-win-clipboard".to_string())
        .spawn(move || {
            run_clipboard_watch_loop(poll_interval, stop_c, tx, get_seq, read_text);
        })
        .map_err(PlatformError::Io)?;

    Ok(ClipboardWatch {
        receiver: rx,
        handle: WorkerHandle::new(stop, join),
    })
}

impl ClipboardWatcher for WindowsClipboard {
    fn capability(&self) -> ClipboardCapability {
        ClipboardCapability::Supported
    }

    fn read_text(&self) -> PlatformResult<String> {
        read_clipboard_text_win32()
    }

    fn start_watch(&self, poll_interval: Duration) -> PlatformResult<ClipboardWatch> {
        start_clipboard_watch_with(
            poll_interval,
            clipboard_sequence_number_win32,
            read_clipboard_text_win32,
        )
    }
}
