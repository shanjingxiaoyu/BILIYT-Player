//! X11 剪贴板后端（纯 Rust `x11rb::rust_connection::RustConnection`，不链接 `libX11`/`libxcb`）。
//!
//! - 读取 `CLIPBOARD` selection，优先 `UTF8_STRING`，不支持时退 `STRING`（ISO-8859-1）；
//! - 空剪贴板或非文本（如纯图片）返回 `Ok("")`，连不上 X11、超时或超出 4 MiB 上限返回 `Err`；
//! - 支持大文本 `INCR` 分片传输（所有等待带超时与字节上限，绝不挂死）；
//! - 后台监听优先使用 `XFixes` selection owner 变化通知，不可用时退到 `poll_interval` 轮询；
//! - 连续相同文本不重复投递，停机标志置位后在 100ms 级别内退出（远快于 1 秒契约）。

use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{self, ConnectionExt as XfixesExt};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, Property, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

use crate::linux::clipboard::{poll_fd_readable, MAX_CLIPBOARD_BYTES};
use crate::traits::{ClipboardEvent, ClipboardWatch, PlatformError, PlatformResult, WorkerHandle};

/// X11 空闲等待的 poll 切片上限（保证停机在 ~80ms 内响应，远小于 1 秒契约）。
const IDLE_POLL_SLICE: Duration = Duration::from_millis(80);
/// 非 XFixes 轮询模式的最小休眠切片（同样保证停机快于 1 秒）。
const FALLBACK_SLEEP_SLICE: Duration = Duration::from_millis(50);
/// 后台监听路径的单次剪贴板读超时上限（避免 selection owner 挂住时停机破 1 秒契约）。
const WATCH_READ_TIMEOUT_CAP: Duration = Duration::from_millis(800);

/// 校验 X11 `DISPLAY` 字符串，防止极端大显示号在 `x11rb-protocol` 中计算 TCP 端口 `6000 + display` 溢出 panic。
fn connect_x11(display: &str) -> Result<(RustConnection, usize), String> {
    if let Some((_, rest)) = display.rsplit_once(':') {
        let num_str = rest.split('.').next().unwrap_or("");
        if let Ok(num) = num_str.parse::<u32>() {
            if num > (u16::MAX as u32 - 6000) {
                return Err(format!("X11 显示号超出有效范围: {display}"));
            }
        }
    }
    RustConnection::connect(Some(display))
        .map_err(|err| format!("无法连接 X11 显示 {display}: {err}"))
}

/// 快速探测 X11 显示是否可连接。
pub fn probe_x11_display(display: &str) -> Result<(), String> {
    connect_x11(display).map(|_| ())
}

#[derive(Debug, Clone, Copy)]
struct ClipboardAtoms {
    clipboard: Atom,
    utf8_string: Atom,
    string: Atom,
    incr: Atom,
    property: Atom,
}

impl ClipboardAtoms {
    fn intern(conn: &RustConnection) -> PlatformResult<Self> {
        let clipboard = intern_atom(conn, b"CLIPBOARD")?;
        let utf8_string = intern_atom(conn, b"UTF8_STRING")?;
        let incr = intern_atom(conn, b"INCR")?;
        let property = intern_atom(conn, b"BILIYT_CLIPBOARD_PROP")?;
        Ok(Self {
            clipboard,
            utf8_string,
            string: Atom::from(AtomEnum::STRING),
            incr,
            property,
        })
    }
}

fn intern_atom(conn: &RustConnection, name: &[u8]) -> PlatformResult<Atom> {
    let reply = conn
        .intern_atom(false, name)
        .map_err(|e| PlatformError::Other(format!("X11 intern_atom 请求失败: {e}")))?
        .reply()
        .map_err(|e| PlatformError::Other(format!("X11 intern_atom 响应失败: {e}")))?;
    Ok(reply.atom)
}

/// 持有独立 X11 连接与隐藏接收窗口的剪贴板读取器。
struct X11ClipboardReader {
    conn: RustConnection,
    window: Window,
    atoms: ClipboardAtoms,
}

impl X11ClipboardReader {
    fn connect(display: &str) -> PlatformResult<Self> {
        let (conn, screen_num) = connect_x11(display).map_err(PlatformError::Other)?;
        let atoms = ClipboardAtoms::intern(&conn)?;
        let root = conn.setup().roots[screen_num].root;
        let window = conn
            .generate_id()
            .map_err(|e| PlatformError::Other(format!("X11 分配窗口 ID 失败: {e}")))?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| PlatformError::Other(format!("X11 创建剪贴板接收窗口失败: {e}")))?;
        conn.flush()
            .map_err(|e| PlatformError::Other(format!("X11 flush 失败: {e}")))?;
        Ok(Self {
            conn,
            window,
            atoms,
        })
    }

    fn read_text(&self, timeout: Duration) -> PlatformResult<String> {
        let owner = self
            .conn
            .get_selection_owner(self.atoms.clipboard)
            .map_err(|e| PlatformError::Other(format!("X11 查询 CLIPBOARD owner 失败: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Other(format!("X11 查询 CLIPBOARD owner 响应失败: {e}")))?
            .owner;
        if owner == x11rb::NONE {
            return Ok(String::new());
        }

        let deadline = Instant::now() + timeout;
        // 优先 UTF8_STRING
        if let Some(bytes) = self.request_target(self.atoms.utf8_string, deadline)? {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        // 退回 STRING（ICCCM 规范为 ISO-8859-1）
        if let Some(bytes) = self.request_target(self.atoms.string, deadline)? {
            return Ok(bytes.into_iter().map(char::from).collect());
        }
        // 非文本内容（例如纯图片）按契约返回空串
        Ok(String::new())
    }

    fn request_target(&self, target: Atom, deadline: Instant) -> PlatformResult<Option<Vec<u8>>> {
        // 先清理残留事件与旧属性，避免串读
        while self
            .conn
            .poll_for_event()
            .map_err(|e| PlatformError::Other(format!("X11 排空事件失败: {e}")))?
            .is_some()
        {}
        self.conn
            .delete_property(self.window, self.atoms.property)
            .map_err(|e| PlatformError::Other(format!("X11 清理旧剪贴板属性失败: {e}")))?;
        self.conn
            .convert_selection(
                self.window,
                self.atoms.clipboard,
                target,
                self.atoms.property,
                x11rb::CURRENT_TIME,
            )
            .map_err(|e| PlatformError::Other(format!("X11 convert_selection 失败: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| PlatformError::Other(format!("X11 flush 失败: {e}")))?;

        let max_words = (MAX_CLIPBOARD_BYTES / 4) as u32;
        loop {
            while let Some(ev) = self
                .conn
                .poll_for_event()
                .map_err(|e| PlatformError::Other(format!("X11 读取事件失败: {e}")))?
            {
                if let Event::SelectionNotify(sn) = ev {
                    if sn.requestor != self.window
                        || sn.selection != self.atoms.clipboard
                        || sn.target != target
                    {
                        continue;
                    }
                    if sn.property == x11rb::NONE {
                        return Ok(None);
                    }
                    let prop = self
                        .conn
                        .get_property(true, self.window, sn.property, AtomEnum::ANY, 0, max_words)
                        .map_err(|e| PlatformError::Other(format!("X11 get_property 失败: {e}")))?
                        .reply()
                        .map_err(|e| {
                            PlatformError::Other(format!("X11 get_property 响应失败: {e}"))
                        })?;

                    if prop.type_ == self.atoms.incr {
                        return self.read_incr_property(sn.property, deadline).map(Some);
                    }
                    if prop.bytes_after > 0 || prop.value.len() > MAX_CLIPBOARD_BYTES {
                        return Err(PlatformError::Other(format!(
                            "X11 剪贴板内容过大，超过 {} 字节上限",
                            MAX_CLIPBOARD_BYTES
                        )));
                    }
                    return Ok(Some(prop.value));
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(PlatformError::Other(
                    "读取 X11 剪贴板超时（selection owner 未及时应答）".to_string(),
                ));
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let _ = poll_fd_readable(self.conn.stream().as_raw_fd(), wait)?;
        }
    }

    /// 读取 X11 ICCCM `INCR` 分片传输（`get_property(delete=true)` 已触发首片发送）。
    fn read_incr_property(&self, prop_atom: Atom, deadline: Instant) -> PlatformResult<Vec<u8>> {
        let mut buf = Vec::new();
        let max_words = (MAX_CLIPBOARD_BYTES / 4) as u32;

        loop {
            while let Some(ev) = self
                .conn
                .poll_for_event()
                .map_err(|e| PlatformError::Other(format!("X11 INCR 读取事件失败: {e}")))?
            {
                if let Event::PropertyNotify(pn) = ev {
                    if pn.window != self.window
                        || pn.atom != prop_atom
                        || pn.state != Property::NEW_VALUE
                    {
                        continue;
                    }
                    let chunk = self
                        .conn
                        .get_property(true, self.window, prop_atom, AtomEnum::ANY, 0, max_words)
                        .map_err(|e| {
                            PlatformError::Other(format!("X11 INCR get_property 失败: {e}"))
                        })?
                        .reply()
                        .map_err(|e| {
                            PlatformError::Other(format!("X11 INCR get_property 响应失败: {e}"))
                        })?;

                    if chunk.value.is_empty() && chunk.bytes_after == 0 {
                        return Ok(buf);
                    }
                    if chunk.bytes_after > 0
                        || buf.len().saturating_add(chunk.value.len()) > MAX_CLIPBOARD_BYTES
                    {
                        return Err(PlatformError::Other(format!(
                            "X11 INCR 剪贴板内容过大，超过 {} 字节上限",
                            MAX_CLIPBOARD_BYTES
                        )));
                    }
                    buf.extend_from_slice(&chunk.value);
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(PlatformError::Other(
                    "读取 X11 INCR 大剪贴板超时".to_string(),
                ));
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let _ = poll_fd_readable(self.conn.stream().as_raw_fd(), wait)?;
        }
    }
}

impl Drop for X11ClipboardReader {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }
}

/// 一次性读取指定 X11 显示的 `CLIPBOARD` 文本。
pub fn read_clipboard_text(display: &str, timeout: Duration) -> PlatformResult<String> {
    let reader = X11ClipboardReader::connect(display)?;
    reader.read_text(timeout)
}

/// 启动 X11 剪贴板后台监听（优先 XFixes selection owner 通知，不可用退到轮询）。
pub fn start_x11_watch(
    display: &str,
    poll_interval: Duration,
    read_timeout: Duration,
    force_poll_fallback: bool,
) -> PlatformResult<ClipboardWatch> {
    let reader = X11ClipboardReader::connect(display)?;

    // 单独的监听连接用于接收 XFixesSelectionNotify，避免与 ConvertSelection 事件交错
    let xfixes_listener = if force_poll_fallback {
        None
    } else {
        try_setup_xfixes_listener(display)?
    };

    let (tx, rx) = mpsc::channel::<ClipboardEvent>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let interval = poll_interval.max(FALLBACK_SLEEP_SLICE);
    // 后台监听路径钳制读超时 <= 800ms，确保 selection owner 挂住不回话时停机仍守 1 秒契约；
    // 手动 read_clipboard_text 保持调用方传入的超时（默认 2 秒）。
    let watch_read_timeout = read_timeout.min(WATCH_READ_TIMEOUT_CAP);

    let join = thread::Builder::new()
        .name("biliyt-x11-clipboard".to_string())
        .spawn(move || {
            let mut last_emitted: Option<String> = None;

            // 启动首读：若剪贴板已有非空文本，投递一次（对齐 Windows T10 与 legacy 行为）
            if let Ok(initial) = reader.read_text(watch_read_timeout) {
                if !initial.is_empty() {
                    if tx
                        .send(ClipboardEvent {
                            text: initial.clone(),
                        })
                        .is_err()
                    {
                        return;
                    }
                    last_emitted = Some(initial);
                }
            }

            if let Some((listener_conn, clipboard_atom)) = xfixes_listener {
                run_xfixes_loop(
                    &listener_conn,
                    clipboard_atom,
                    &reader,
                    watch_read_timeout,
                    &stop_flag,
                    &tx,
                    &mut last_emitted,
                );
            } else {
                run_poll_loop(
                    &reader,
                    interval,
                    watch_read_timeout,
                    &stop_flag,
                    &tx,
                    &mut last_emitted,
                );
            }
        })
        .map_err(PlatformError::Io)?;

    Ok(ClipboardWatch {
        receiver: rx,
        handle: WorkerHandle::new(stop, join),
    })
}

fn try_setup_xfixes_listener(display: &str) -> PlatformResult<Option<(RustConnection, Atom)>> {
    let (conn, screen_num) = connect_x11(display).map_err(PlatformError::Other)?;

    let has_xfixes = conn
        .xfixes_query_version(5, 0)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some();
    if !has_xfixes {
        return Ok(None);
    }

    let clipboard_atom = intern_atom(&conn, b"CLIPBOARD")?;
    let root = conn.setup().roots[screen_num].root;
    if conn
        .xfixes_select_selection_input(
            root,
            clipboard_atom,
            xfixes::SelectionEventMask::SET_SELECTION_OWNER,
        )
        .is_err()
    {
        return Ok(None);
    }
    conn.flush()
        .map_err(|e| PlatformError::Other(format!("X11 XFixes flush 失败: {e}")))?;
    Ok(Some((conn, clipboard_atom)))
}

fn emit_if_changed(
    text: String,
    last_emitted: &mut Option<String>,
    tx: &mpsc::Sender<ClipboardEvent>,
) -> bool {
    if text.is_empty() {
        *last_emitted = None;
        return true;
    }
    if last_emitted.as_deref() == Some(text.as_str()) {
        return true;
    }
    *last_emitted = Some(text.clone());
    tx.send(ClipboardEvent { text }).is_ok()
}

fn run_xfixes_loop(
    listener_conn: &RustConnection,
    clipboard_atom: Atom,
    reader: &X11ClipboardReader,
    read_timeout: Duration,
    stop: &AtomicBool,
    tx: &mpsc::Sender<ClipboardEvent>,
    last_emitted: &mut Option<String>,
) {
    let fd = listener_conn.stream().as_raw_fd();
    while !stop.load(Ordering::Acquire) {
        let mut saw_change = false;
        loop {
            match listener_conn.poll_for_event() {
                Ok(Some(Event::XfixesSelectionNotify(ev))) => {
                    if ev.selection == clipboard_atom {
                        saw_change = true;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return,
            }
        }

        if saw_change {
            if stop.load(Ordering::Acquire) {
                return;
            }
            if let Ok(text) = reader.read_text(read_timeout) {
                if !emit_if_changed(text, last_emitted, tx) {
                    return;
                }
            }
            continue;
        }

        match poll_fd_readable(fd, IDLE_POLL_SLICE) {
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

fn run_poll_loop(
    reader: &X11ClipboardReader,
    interval: Duration,
    read_timeout: Duration,
    stop: &AtomicBool,
    tx: &mpsc::Sender<ClipboardEvent>,
    last_emitted: &mut Option<String>,
) {
    while !stop.load(Ordering::Acquire) {
        let sleep_deadline = Instant::now() + interval;
        while !stop.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= sleep_deadline {
                break;
            }
            thread::sleep((sleep_deadline - now).min(FALLBACK_SLEEP_SLICE));
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        if let Ok(text) = reader.read_text(read_timeout) {
            if !emit_if_changed(text, last_emitted, tx) {
                return;
            }
        }
    }
}
