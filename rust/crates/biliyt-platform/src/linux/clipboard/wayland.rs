//! Wayland 剪贴板能力探测与 `ext-data-control-v1` / `wlr-data-control-unstable-v1` 实现。
//!
//! - 纯 Rust `wayland-client`（不开启 `system` feature，不硬链 `libwayland-client`）；
//! - 能力探测 [`probe_wayland_globals`] **绝对只读**：仅发送 `wl_display.get_registry` + `wl_display.sync`，
//!   收集 `wl_registry.global` 接口名后立刻断开，不建 surface、不绑 seat、不碰 selection；
//! - `data-control` 读写与监听代码优先使用 `ext_data_control_manager_v1`，其次 `zwlr_data_control_manager_v1`；
//!   所有等待（roundtrip、管道读取、空闲监听）均带超时或 80ms poll 切片，确保停机远快于 1 秒。
//! - **未实机验证说明**：本机为 GNOME Shell 50.1（实测不暴露 `ext`/`wlr` data-control），且未安装
//!   sway/cage 等支持 data-control 的合成器，因此 `data-control` 读写与监听分支仅经过编译与纯函数逻辑验证，
//!   尚未在支持该协议的合成器上实机联调。

use std::collections::HashMap;
use std::io;
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
};

use crate::linux::clipboard::{poll_fd_readable, WaylandDataControlProtocol, MAX_CLIPBOARD_BYTES};
use crate::traits::{ClipboardEvent, ClipboardWatch, PlatformError, PlatformResult, WorkerHandle};

const IDLE_POLL_SLICE: Duration = Duration::from_millis(80);
const PREFERRED_TEXT_MIMES: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];

fn resolve_wayland_socket_path(
    wayland_display: &str,
    xdg_runtime_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let display_path = Path::new(wayland_display);
    if display_path.is_absolute() {
        return Ok(display_path.to_path_buf());
    }
    let Some(runtime_dir) = xdg_runtime_dir.filter(|p| p.is_absolute()) else {
        return Err("XDG_RUNTIME_DIR 未设置或非绝对路径".to_string());
    };
    Ok(runtime_dir.join(display_path))
}

fn connect_wayland(
    wayland_display: &str,
    xdg_runtime_dir: Option<&Path>,
) -> Result<Connection, String> {
    let socket_path = resolve_wayland_socket_path(wayland_display, xdg_runtime_dir)?;
    let stream = UnixStream::connect(&socket_path)
        .map_err(|e| format!("连接 {} 失败: {e}", socket_path.display()))?;
    Connection::from_socket(stream).map_err(|e| format!("初始化 Wayland 连接失败: {e}"))
}

// ============================================================================
// 1. 只读 globals 探测（不建 surface、不碰 selection）
// ============================================================================

struct GlobalProbeState {
    globals: Vec<String>,
    sync_done: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for GlobalProbeState {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            state.globals.push(interface);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for GlobalProbeState {
    fn event(
        state: &mut Self,
        _proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.sync_done = true;
        }
    }
}

/// 只读连接 Wayland 合成器并列出 `wl_registry` 中的全部 global 接口名（带超时保护）。
pub fn probe_wayland_globals(
    wayland_display: &str,
    xdg_runtime_dir: Option<&Path>,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let conn = connect_wayland(wayland_display, xdg_runtime_dir)?;
    let display = conn.display();
    let mut queue: EventQueue<GlobalProbeState> = conn.new_event_queue();
    let qh = queue.handle();

    let _registry = display.get_registry(&qh, ());
    let _cb = display.sync(&qh, ());
    conn.flush()
        .map_err(|e| format!("发送 Wayland registry 查询失败: {e}"))?;

    let mut state = GlobalProbeState {
        globals: Vec::new(),
        sync_done: false,
    };
    let deadline = Instant::now() + timeout;

    while !state.sync_done {
        queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("分发 Wayland registry 事件失败: {e}"))?;
        if state.sync_done {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("探测 Wayland registry 超时".to_string());
        }
        if let Some(guard) = conn.prepare_read() {
            let wait = (deadline - now).min(Duration::from_millis(50));
            match poll_fd_readable(guard.connection_fd().as_raw_fd(), wait) {
                Ok(true) => {
                    if let Err(err) = guard.read() {
                        if !is_would_block(&err) {
                            return Err(format!("读取 Wayland socket 失败: {err}"));
                        }
                    }
                }
                Ok(false) => drop(guard),
                Err(err) => return Err(format!("poll Wayland socket 失败: {err}")),
            }
        }
    }

    Ok(state.globals)
}

fn is_would_block(err: &wayland_client::backend::WaylandError) -> bool {
    matches!(
        err,
        wayland_client::backend::WaylandError::Io(io_err)
            if io_err.kind() == io::ErrorKind::WouldBlock
    )
}

// ============================================================================
// 2. data-control 协议（ext_data_control_v1 优先，zwlr_data_control_v1 其次）
// ============================================================================

enum BoundOffer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

impl BoundOffer {
    fn id(&self) -> ObjectId {
        match self {
            BoundOffer::Ext(o) => o.id(),
            BoundOffer::Wlr(o) => o.id(),
        }
    }

    fn receive(&self, mime_type: String, fd: std::os::unix::io::BorrowedFd<'_>) {
        match self {
            BoundOffer::Ext(o) => o.receive(mime_type, fd),
            BoundOffer::Wlr(o) => o.receive(mime_type, fd),
        }
    }

    fn destroy(&self) {
        match self {
            BoundOffer::Ext(o) => o.destroy(),
            BoundOffer::Wlr(o) => o.destroy(),
        }
    }
}

struct DataControlState {
    protocol: WaylandDataControlProtocol,
    seat: Option<wl_seat::WlSeat>,
    ext_manager: Option<ExtDataControlManagerV1>,
    wlr_manager: Option<ZwlrDataControlManagerV1>,
    ext_device: Option<ExtDataControlDeviceV1>,
    wlr_device: Option<ZwlrDataControlDeviceV1>,
    pending_mimes: HashMap<ObjectId, Vec<String>>,
    current_selection: Option<(BoundOffer, Vec<String>)>,
    selection_seq: u64,
    finished: bool,
    sync_done: bool,
}

impl DataControlState {
    fn new(protocol: WaylandDataControlProtocol) -> Self {
        Self {
            protocol,
            seat: None,
            ext_manager: None,
            wlr_manager: None,
            ext_device: None,
            wlr_device: None,
            pending_mimes: HashMap::new(),
            current_selection: None,
            selection_seq: 0,
            finished: false,
            sync_done: false,
        }
    }

    fn replace_selection(&mut self, offer: Option<BoundOffer>) {
        if let Some((old, _)) = self.current_selection.take() {
            old.destroy();
        }
        if let Some(new_offer) = offer {
            let mimes = self
                .pending_mimes
                .remove(&new_offer.id())
                .unwrap_or_default();
            self.current_selection = Some((new_offer, mimes));
        }
        self.selection_seq = self.selection_seq.wrapping_add(1);
    }

    fn cleanup(&mut self) {
        if let Some((old, _)) = self.current_selection.take() {
            old.destroy();
        }
        if let Some(dev) = self.ext_device.take() {
            dev.destroy();
        }
        if let Some(dev) = self.wlr_device.take() {
            dev.destroy();
        }
        if let Some(mgr) = self.ext_manager.take() {
            mgr.destroy();
        }
        if let Some(mgr) = self.wlr_manager.take() {
            mgr.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for DataControlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(1), qh, ());
                    state.seat = Some(seat);
                }
                "ext_data_control_manager_v1"
                    if state.protocol == WaylandDataControlProtocol::ExtV1
                        && state.ext_manager.is_none() =>
                {
                    let mgr = registry.bind::<ExtDataControlManagerV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    );
                    state.ext_manager = Some(mgr);
                }
                "zwlr_data_control_manager_v1"
                    if state.protocol == WaylandDataControlProtocol::WlrV1
                        && state.wlr_manager.is_none() =>
                {
                    let mgr = registry.bind::<ZwlrDataControlManagerV1, _, _>(
                        name,
                        version.min(2),
                        qh,
                        (),
                    );
                    state.wlr_manager = Some(mgr);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for DataControlState {
    fn event(
        state: &mut Self,
        _proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.sync_done = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for DataControlState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for DataControlState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtDataControlManagerV1,
        _event: wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for DataControlState {
    fn event(
        state: &mut Self,
        _proxy: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.pending_mimes.insert(id.id(), Vec::new());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.replace_selection(id.map(BoundOffer::Ext));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                state.pending_mimes.remove(&offer.id());
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(DataControlState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for DataControlState {
    fn event(
        state: &mut Self,
        proxy: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state
                .pending_mimes
                .entry(proxy.id())
                .or_default()
                .push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for DataControlState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrDataControlManagerV1,
        _event: wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for DataControlState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.pending_mimes.insert(id.id(), Vec::new());
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.replace_selection(id.map(BoundOffer::Wlr));
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                state.pending_mimes.remove(&offer.id());
                offer.destroy();
            }
            zwlr_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(DataControlState, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for DataControlState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state
                .pending_mimes
                .entry(proxy.id())
                .or_default()
                .push(mime_type);
        }
    }
}

fn bounded_roundtrip(
    conn: &Connection,
    queue: &mut EventQueue<DataControlState>,
    state: &mut DataControlState,
    timeout: Duration,
) -> PlatformResult<()> {
    state.sync_done = false;
    let _cb = conn.display().sync(&queue.handle(), ());
    conn.flush()
        .map_err(|e| PlatformError::Other(format!("Wayland flush 失败: {e}")))?;

    let deadline = Instant::now() + timeout;
    while !state.sync_done {
        queue
            .dispatch_pending(state)
            .map_err(|e| PlatformError::Other(format!("Wayland 分发事件失败: {e}")))?;
        if state.sync_done {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(PlatformError::Other(
                "Wayland data-control 同步超时".to_string(),
            ));
        }
        if let Some(guard) = conn.prepare_read() {
            let wait = (deadline - now).min(Duration::from_millis(50));
            match poll_fd_readable(guard.connection_fd().as_raw_fd(), wait)? {
                true => {
                    if let Err(err) = guard.read() {
                        if !is_would_block(&err) {
                            return Err(PlatformError::Other(format!(
                                "读取 Wayland socket 失败: {err}"
                            )));
                        }
                    }
                }
                false => drop(guard),
            }
        }
    }
    Ok(())
}

fn bind_data_control_session(
    wayland_display: &str,
    xdg_runtime_dir: Option<&Path>,
    protocol: WaylandDataControlProtocol,
    timeout: Duration,
) -> PlatformResult<(Connection, EventQueue<DataControlState>, DataControlState)> {
    let conn = connect_wayland(wayland_display, xdg_runtime_dir).map_err(PlatformError::Other)?;
    let mut queue: EventQueue<DataControlState> = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = DataControlState::new(protocol);
    bounded_roundtrip(&conn, &mut queue, &mut state, timeout)?;

    let Some(seat) = state.seat.as_ref() else {
        return Err(PlatformError::Unsupported(
            "Wayland 合成器未提供 wl_seat，无法绑定剪贴板设备".to_string(),
        ));
    };

    match protocol {
        WaylandDataControlProtocol::ExtV1 => {
            let Some(mgr) = state.ext_manager.as_ref() else {
                return Err(PlatformError::Unsupported(
                    "Wayland 合成器缺少 ext_data_control_manager_v1".to_string(),
                ));
            };
            let dev = mgr.get_data_device(seat, &qh, ());
            state.ext_device = Some(dev);
        }
        WaylandDataControlProtocol::WlrV1 => {
            let Some(mgr) = state.wlr_manager.as_ref() else {
                return Err(PlatformError::Unsupported(
                    "Wayland 合成器缺少 zwlr_data_control_manager_v1".to_string(),
                ));
            };
            let dev = mgr.get_data_device(seat, &qh, ());
            state.wlr_device = Some(dev);
        }
    }

    bounded_roundtrip(&conn, &mut queue, &mut state, timeout)?;
    Ok((conn, queue, state))
}

fn pick_best_mime(mimes: &[String]) -> Option<&'static str> {
    PREFERRED_TEXT_MIMES
        .into_iter()
        .find(|&preferred| mimes.iter().any(|m| m == preferred))
}

fn create_nonblocking_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` 为栈上 2 元素数组，pipe2 成功后写入两个合法 fd。
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` 成功返回的 fd 归调用方所有。
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

/// 在超时与可选 `stop` 标志约束下从非阻塞管道读取剪贴板文本。
///
/// - `stop` 置位时立即返回 `Ok(None)`，避免退出时 join 卡满整个超时窗口；
/// - 正常读到 EOF 返回 `Ok(Some(text))`；
/// - 超时或超过 `MAX_CLIPBOARD_BYTES` 返回 `Err(...)`。
fn read_pipe_bytes_bounded(
    read_fd: &OwnedFd,
    mime: &str,
    timeout: Duration,
    stop: Option<&AtomicBool>,
) -> PlatformResult<Option<String>> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];
    let deadline = Instant::now() + timeout;

    loop {
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Ok(None);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(PlatformError::Other(
                "读取 Wayland 剪贴板管道超时".to_string(),
            ));
        }
        let wait = (deadline - now).min(Duration::from_millis(50));
        if !poll_fd_readable(read_fd.as_raw_fd(), wait)? {
            continue;
        }
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Ok(None);
        }
        // SAFETY: `read_fd` 有效，`tmp` 为可写缓冲区。
        let n = unsafe { libc::read(read_fd.as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len()) };
        if n == 0 {
            break;
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(PlatformError::Io(err));
        }
        let n = n as usize;
        if out.len().saturating_add(n) > MAX_CLIPBOARD_BYTES {
            return Err(PlatformError::Other(format!(
                "Wayland 剪贴板内容过大，超过 {} 字节上限",
                MAX_CLIPBOARD_BYTES
            )));
        }
        out.extend_from_slice(&tmp[..n]);
    }

    let text = if mime == "STRING" {
        out.into_iter().map(char::from).collect()
    } else {
        String::from_utf8_lossy(&out).into_owned()
    };
    Ok(Some(text))
}

fn read_offer_text(
    conn: &Connection,
    offer: &BoundOffer,
    mimes: &[String],
    timeout: Duration,
    stop: Option<&AtomicBool>,
) -> PlatformResult<Option<String>> {
    let Some(mime) = pick_best_mime(mimes) else {
        return Ok(Some(String::new()));
    };
    let (read_fd, write_fd) = create_nonblocking_pipe()?;
    offer.receive(mime.to_string(), write_fd.as_fd());
    conn.flush()
        .map_err(|e| PlatformError::Other(format!("Wayland offer.receive flush 失败: {e}")))?;
    // 关闭本端写端，以便对端写完关闭后立即收到 EOF
    drop(write_fd);

    read_pipe_bytes_bounded(&read_fd, mime, timeout, stop)
}

/// 通过 Wayland data-control 一次性读取当前剪贴板文本。
pub fn read_clipboard_text(
    wayland_display: &str,
    xdg_runtime_dir: Option<&Path>,
    protocol: WaylandDataControlProtocol,
    timeout: Duration,
) -> PlatformResult<String> {
    let (conn, _queue, mut state) =
        bind_data_control_session(wayland_display, xdg_runtime_dir, protocol, timeout)?;
    let res = match state.current_selection.as_ref() {
        Some((offer, mimes)) => {
            read_offer_text(&conn, offer, mimes, timeout, None).map(|opt| opt.unwrap_or_default())
        }
        None => Ok(String::new()),
    };
    state.cleanup();
    let _ = conn.flush();
    res
}

/// 启动 Wayland data-control 后台剪贴板监听线程（停机响应 <= 80ms）。
pub fn start_wayland_watch(
    wayland_display: &str,
    xdg_runtime_dir: Option<&Path>,
    protocol: WaylandDataControlProtocol,
    read_timeout: Duration,
) -> PlatformResult<ClipboardWatch> {
    let (conn, mut queue, mut state) =
        bind_data_control_session(wayland_display, xdg_runtime_dir, protocol, read_timeout)?;

    let (tx, rx) = mpsc::channel::<ClipboardEvent>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let join = thread::Builder::new()
        .name("biliyt-wayland-clipboard".to_string())
        .spawn(move || {
            let mut last_seq = 0u64;
            let mut last_emitted: Option<String> = None;

            while !stop_flag.load(Ordering::Acquire) {
                if queue.dispatch_pending(&mut state).is_err() {
                    break;
                }
                if state.finished {
                    break;
                }

                if state.selection_seq != last_seq {
                    last_seq = state.selection_seq;
                    match state.current_selection.as_ref() {
                        Some((offer, mimes)) => {
                            match read_offer_text(
                                &conn,
                                offer,
                                mimes,
                                read_timeout,
                                Some(stop_flag.as_ref()),
                            ) {
                                Ok(Some(text)) => {
                                    if text.is_empty() {
                                        last_emitted = None;
                                    } else if last_emitted.as_deref() != Some(text.as_str()) {
                                        last_emitted = Some(text.clone());
                                        if tx.send(ClipboardEvent { text }).is_err() {
                                            break;
                                        }
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => {}
                            }
                        }
                        None => {
                            last_emitted = None;
                        }
                    }
                }

                if conn.flush().is_err() {
                    break;
                }

                if let Some(guard) = conn.prepare_read() {
                    match poll_fd_readable(guard.connection_fd().as_raw_fd(), IDLE_POLL_SLICE) {
                        Ok(true) => {
                            if let Err(err) = guard.read() {
                                if !is_would_block(&err) {
                                    break;
                                }
                            }
                        }
                        Ok(false) => drop(guard),
                        Err(_) => break,
                    }
                }
            }

            state.cleanup();
            let _ = conn.flush();
        })
        .map_err(PlatformError::Io)?;

    Ok(ClipboardWatch {
        receiver: rx,
        handle: WorkerHandle::new(stop, join),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn read_pipe_bytes_bounded_returns_none_promptly_on_stop() {
        let (read_fd, write_fd) = create_nonblocking_pipe().expect("pipe2");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_setter = Arc::clone(&stop);

        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_setter.store(true, Ordering::Release);
            // 保持写端存活直至读取函数退出，确认退出由 stop 触发而非 EOF
            thread::sleep(Duration::from_millis(200));
            drop(write_fd);
        });

        let start = Instant::now();
        let res = read_pipe_bytes_bounded(
            &read_fd,
            "text/plain;charset=utf-8",
            Duration::from_secs(2),
            Some(stop.as_ref()),
        );
        let elapsed = start.elapsed();

        assert!(matches!(res, Ok(None)), "expected Ok(None), got {res:?}");
        assert!(
            elapsed < Duration::from_millis(500),
            "stop took too long: {elapsed:?}"
        );
        stopper.join().unwrap();
    }

    #[test]
    fn read_pipe_bytes_bounded_reads_normal_text_and_eof() {
        let (read_fd, write_fd) = create_nonblocking_pipe().expect("pipe2");
        let mut writer = std::fs::File::from(write_fd);
        writer.write_all("你好 Wayland".as_bytes()).unwrap();
        drop(writer);

        let stop = AtomicBool::new(false);
        let res = read_pipe_bytes_bounded(
            &read_fd,
            "text/plain;charset=utf-8",
            Duration::from_secs(1),
            Some(&stop),
        );
        assert_eq!(res.unwrap(), Some("你好 Wayland".to_string()));
    }
}
