#![cfg(target_os = "linux")]

//! T13-2 Linux 剪贴板集成测试：
//! - Wayland 会话判定与 globals → 能力映射（纯函数 + 不可达 socket 降级，不碰真实 Wayland 会话）；
//! - X11 真测：自拉隔离 `Xvfb`（`-nolisten tcp`，测完清理进程），用 `x11rb` 编写 selection owner 辅助，
//!   验证空剪贴板、中文文本、长文本、INCR 分片、非文本、XFixes 后台监听、相同文本去重、轮询回退、
//!   空闲停机 < 1 秒。若 `Xvfb` 不存在则显式打印原因跳过，绝不假绿。

use std::env;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use biliyt_platform::linux::{
    classify_wayland_globals, detect_display_session, map_wayland_probe_result,
    wayland_mode_to_capability, DisplaySession, LinuxClipboardWatcher, WaylandClipboardMode,
    WaylandDataControlProtocol,
};
use biliyt_platform::{ClipboardCapability, ClipboardWatcher, PlatformError};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SelectionNotifyEvent, Window, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::COPY_DEPTH_FROM_PARENT;

// ============================================================================
// 1. Wayland 会话判定与 globals 映射（纯函数 + 断连降级）
// ============================================================================

#[test]
fn wayland_session_detection_and_globals_mapping_matrix() {
    // 1) WAYLAND_DISPLAY 与 DISPLAY 同时存在时，必须走 Wayland（绝不借 XWayland 冒充）
    assert_eq!(
        detect_display_session(Some("wayland-0"), Some(":0")),
        DisplaySession::Wayland {
            display: "wayland-0".to_string()
        }
    );
    assert_eq!(
        detect_display_session(Some("wayland-1"), None),
        DisplaySession::Wayland {
            display: "wayland-1".to_string()
        }
    );
    assert_eq!(
        detect_display_session(Some("   "), Some(":99")),
        DisplaySession::X11 {
            display: ":99".to_string()
        }
    );
    assert_eq!(
        detect_display_session(None, Some(":1")),
        DisplaySession::X11 {
            display: ":1".to_string()
        }
    );
    assert_eq!(detect_display_session(None, None), DisplaySession::Headless);
    assert_eq!(
        detect_display_session(Some(""), Some("  ")),
        DisplaySession::Headless
    );

    // 2) ext 优先于 wlr
    let both = classify_wayland_globals([
        "wl_compositor",
        "zwlr_data_control_manager_v1",
        "ext_data_control_manager_v1",
    ]);
    assert_eq!(
        both,
        WaylandClipboardMode::DataControl(WaylandDataControlProtocol::ExtV1)
    );
    assert_eq!(
        wayland_mode_to_capability(&both),
        ClipboardCapability::Supported
    );

    // 3) 仅 ext
    let ext_only = classify_wayland_globals(["wl_seat", "ext_data_control_manager_v1"]);
    assert_eq!(
        ext_only,
        WaylandClipboardMode::DataControl(WaylandDataControlProtocol::ExtV1)
    );
    assert_eq!(
        wayland_mode_to_capability(&ext_only),
        ClipboardCapability::Supported
    );

    // 4) 仅 wlr
    let wlr_only = classify_wayland_globals(["wl_seat", "zwlr_data_control_manager_v1"]);
    assert_eq!(
        wlr_only,
        WaylandClipboardMode::DataControl(WaylandDataControlProtocol::WlrV1)
    );
    assert_eq!(
        wayland_mode_to_capability(&wlr_only),
        ClipboardCapability::Supported
    );

    // 5) 均无（GNOME 50 典型列表：仅 wl_data_device_manager + primary_selection）
    // 后端只陈述原因（不嵌入 GUI 引导、无尾部句号），引导由 GUI 层统一拼接。
    let gnome_like = classify_wayland_globals([
        "wl_compositor",
        "wl_seat",
        "wl_data_device_manager",
        "zwp_primary_selection_device_manager_v1",
    ]);
    match &gnome_like {
        WaylandClipboardMode::Unsupported { reason } => {
            assert!(
                reason.contains("Wayland"),
                "reason missing Wayland: {reason}"
            );
            assert!(
                !reason.ends_with('。'),
                "reason should not end with period: {reason}"
            );
            assert!(
                !reason.contains("Ctrl+V"),
                "backend reason should not embed GUI guidance: {reason}"
            );
            assert!(
                !reason.contains("biliyt://"),
                "backend reason should not embed GUI guidance: {reason}"
            );
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(matches!(
        wayland_mode_to_capability(&gnome_like),
        ClipboardCapability::UnsupportedBackground { .. }
    ));

    // 6) 探测连接失败降级为 Unsupported，仅陈述原因不含尾部句号或 GUI 引导
    let probe_err = map_wayland_probe_result(Err("socket 不存在".to_string()));
    match &probe_err {
        WaylandClipboardMode::Unsupported { reason } => {
            assert!(reason.contains("socket 不存在"));
            assert!(
                !reason.ends_with('。'),
                "reason should not end with period: {reason}"
            );
            assert!(
                !reason.contains("Ctrl+V"),
                "backend reason should not embed GUI guidance: {reason}"
            );
            assert!(
                !reason.contains("biliyt://"),
                "backend reason should not embed GUI guidance: {reason}"
            );
        }
        other => panic!("expected Unsupported on probe error, got {other:?}"),
    }
}

#[test]
fn wayland_unreachable_socket_degrades_cleanly_without_touching_xwayland() {
    // 即使同时传入 DISPLAY=":0"，WAYLAND_DISPLAY 非空也绝不回退到 XWayland
    let fake_runtime = env::temp_dir().join(format!("biliyt-wl-missing-{}", std::process::id()));
    let watcher = LinuxClipboardWatcher::with_env(
        Some("definitely-nonexistent-wayland-99"),
        Some(":0"),
        Some(fake_runtime),
    );
    assert!(matches!(watcher.session(), DisplaySession::Wayland { .. }));

    let cap1 = watcher.capability();
    let cap2 = watcher.capability();
    assert_eq!(cap1, cap2);
    match cap1 {
        ClipboardCapability::UnsupportedBackground { reason } => {
            assert!(reason.contains("Wayland"), "unexpected reason: {reason}");
            assert!(
                !reason.ends_with('。'),
                "unexpected trailing period: {reason}"
            );
            assert!(
                !reason.contains("Ctrl+V"),
                "backend reason should not embed GUI guidance: {reason}"
            );
        }
        other => panic!("expected UnsupportedBackground, got {other:?}"),
    }

    match watcher.start_watch(Duration::from_millis(100)) {
        Err(PlatformError::Unsupported(msg)) => {
            assert!(msg.contains("Wayland"), "unexpected msg: {msg}");
            assert!(!msg.ends_with('。'), "unexpected trailing period: {msg}");
        }
        other => panic!("expected Err(Unsupported), got {other:?}"),
    }

    match watcher.read_text() {
        Err(PlatformError::Unsupported(msg)) => {
            assert!(msg.contains("Wayland"), "unexpected msg: {msg}");
            assert!(!msg.ends_with('。'), "unexpected trailing period: {msg}");
        }
        other => panic!("expected Err(Unsupported), got {other:?}"),
    }
}

#[test]
fn headless_and_unreachable_x11_degrade_cleanly() {
    let headless = LinuxClipboardWatcher::with_env(None, None, None);
    assert_eq!(headless.session(), &DisplaySession::Headless);
    assert!(matches!(
        headless.capability(),
        ClipboardCapability::UnsupportedBackground { .. }
    ));
    assert!(matches!(
        headless.start_watch(Duration::from_millis(100)),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        headless.read_text(),
        Err(PlatformError::Unsupported(_))
    ));

    for bad_disp in [":599", ":59999"] {
        let bad_x11 = LinuxClipboardWatcher::for_x11_display(bad_disp);
        assert!(matches!(
            bad_x11.capability(),
            ClipboardCapability::UnsupportedBackground { .. }
        ));
        assert!(bad_x11.read_text().is_err());
        assert!(matches!(
            bad_x11.start_watch(Duration::from_millis(100)),
            Err(PlatformError::Unsupported(_))
        ));
    }
}

// ============================================================================
// 2. X11 真测基础设施（自拉 Xvfb + x11rb SelectionOwner 辅助）
// ============================================================================

struct XvfbGuard {
    display: String,
    child: Child,
}

impl XvfbGuard {
    fn try_spawn() -> Option<Self> {
        let xvfb_bin = if Path::new("/usr/bin/Xvfb").is_file() {
            "/usr/bin/Xvfb"
        } else {
            "Xvfb"
        };
        if Command::new(xvfb_bin)
            .arg("-help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return None;
        }

        // 挑选空闲显示号，避免撞到宿主或同进程并发测试
        static DISP_SEQ: AtomicU32 = AtomicU32::new(0);
        let base =
            100 + ((std::process::id() % 300) + DISP_SEQ.fetch_add(40, Ordering::Relaxed)) % 500;
        for offset in 0..40 {
            let disp_num = base + offset;
            let lock_path = format!("/tmp/.X{disp_num}-lock");
            let sock_path = format!("/tmp/.X11-unix/X{disp_num}");
            if Path::new(&lock_path).exists() || Path::new(&sock_path).exists() {
                continue;
            }
            let display = format!(":{disp_num}");
            let mut child = match Command::new(xvfb_bin)
                .args([
                    &display,
                    "-screen",
                    "0",
                    "320x240x24",
                    "-nolisten",
                    "tcp",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(_) => continue,
            };

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if RustConnection::connect(Some(&display)).is_ok() {
                    return Some(Self { display, child });
                }
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        None
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone)]
enum OwnerPayload {
    Utf8(Vec<u8>),
    IncrUtf8 { data: Vec<u8>, chunk_size: usize },
    NonText,
}

enum OwnerCmd {
    SetPayload(OwnerPayload, mpsc::Sender<()>),
    Clear(mpsc::Sender<()>),
}

struct TestSelectionOwner {
    tx: mpsc::Sender<OwnerCmd>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl TestSelectionOwner {
    fn spawn(display: &str) -> Self {
        let disp = display.to_string();
        let (tx, rx) = mpsc::channel::<OwnerCmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let (ready_tx, ready_rx) = mpsc::channel::<()>();

        let join = thread::Builder::new()
            .name("test-x11-selection-owner".to_string())
            .spawn(move || {
                let (conn, screen_num) = RustConnection::connect(Some(&disp)).unwrap();
                let root = conn.setup().roots[screen_num].root;
                let win: Window = conn.generate_id().unwrap();
                conn.create_window(
                    COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_ONLY,
                    0,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                conn.flush().unwrap();

                let clipboard = intern(&conn, b"CLIPBOARD");
                let utf8_string = intern(&conn, b"UTF8_STRING");
                let incr = intern(&conn, b"INCR");
                let string_atom = Atom::from(AtomEnum::STRING);

                let payload: Arc<Mutex<Option<OwnerPayload>>> = Arc::new(Mutex::new(None));
                let _ = ready_tx.send(());

                // 跟踪正在进行的 INCR 传输：(requestor, prop, data, offset, chunk_size)
                let mut active_incr: Option<(Window, Atom, Vec<u8>, usize, usize)> = None;

                while !stop_flag.load(Ordering::Acquire) {
                    while let Ok(cmd) = rx.try_recv() {
                        match cmd {
                            OwnerCmd::SetPayload(p, ack) => {
                                *payload.lock().unwrap() = Some(p);
                                conn.set_selection_owner(win, clipboard, x11rb::CURRENT_TIME)
                                    .unwrap();
                                conn.flush().unwrap();
                                let _ = ack.send(());
                            }
                            OwnerCmd::Clear(ack) => {
                                *payload.lock().unwrap() = None;
                                conn.set_selection_owner(
                                    x11rb::NONE,
                                    clipboard,
                                    x11rb::CURRENT_TIME,
                                )
                                .unwrap();
                                conn.flush().unwrap();
                                let _ = ack.send(());
                            }
                        }
                    }

                    while let Ok(Some(ev)) = conn.poll_for_event() {
                        match ev {
                            Event::SelectionRequest(req) => {
                                let current = payload.lock().unwrap().clone();
                                let prop = if req.property == x11rb::NONE {
                                    req.target
                                } else {
                                    req.property
                                };
                                let mut reply_prop = x11rb::NONE;

                                if req.selection == clipboard {
                                    if let Some(p) = current {
                                        match p {
                                            OwnerPayload::Utf8(bytes)
                                                if req.target == utf8_string
                                                    || req.target == string_atom =>
                                            {
                                                conn.change_property8(
                                                    PropMode::REPLACE,
                                                    req.requestor,
                                                    prop,
                                                    req.target,
                                                    &bytes,
                                                )
                                                .unwrap();
                                                reply_prop = prop;
                                            }
                                            OwnerPayload::IncrUtf8 { data, chunk_size }
                                                if req.target == utf8_string =>
                                            {
                                                // 监听 requestor 属性删除事件以逐片推送
                                                let _ = conn.change_window_attributes(
                                                    req.requestor,
                                                    &ChangeWindowAttributesAux::new()
                                                        .event_mask(EventMask::PROPERTY_CHANGE),
                                                );
                                                let total = data.len() as u32;
                                                conn.change_property32(
                                                    PropMode::REPLACE,
                                                    req.requestor,
                                                    prop,
                                                    incr,
                                                    &[total],
                                                )
                                                .unwrap();
                                                active_incr = Some((
                                                    req.requestor,
                                                    prop,
                                                    data,
                                                    0,
                                                    chunk_size,
                                                ));
                                                reply_prop = prop;
                                            }
                                            _ => {}
                                        }
                                    }
                                }

                                let notify = SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: 0,
                                    time: req.time,
                                    requestor: req.requestor,
                                    selection: req.selection,
                                    target: req.target,
                                    property: reply_prop,
                                };
                                let _ = conn.send_event(
                                    false,
                                    req.requestor,
                                    EventMask::NO_EVENT,
                                    notify,
                                );
                                let _ = conn.flush();
                            }
                            Event::PropertyNotify(pn) if pn.state == Property::DELETE => {
                                let mut finished = false;
                                if let Some((req_win, prop, ref data, ref mut off, chunk_size)) =
                                    active_incr
                                {
                                    if pn.window == req_win && pn.atom == prop {
                                        if *off < data.len() {
                                            let end = (*off + chunk_size).min(data.len());
                                            let _ = conn.change_property8(
                                                PropMode::REPLACE,
                                                req_win,
                                                prop,
                                                utf8_string,
                                                &data[*off..end],
                                            );
                                            *off = end;
                                        } else {
                                            // 发送零长度属性标志 INCR 结束
                                            let _ = conn.change_property8(
                                                PropMode::REPLACE,
                                                req_win,
                                                prop,
                                                utf8_string,
                                                &[],
                                            );
                                            finished = true;
                                        }
                                        let _ = conn.flush();
                                    }
                                }
                                if finished {
                                    active_incr = None;
                                }
                            }
                            _ => {}
                        }
                    }

                    thread::sleep(Duration::from_millis(5));
                }

                let _ = conn.destroy_window(win);
                let _ = conn.flush();
            })
            .unwrap();

        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        Self {
            tx,
            stop,
            join: Some(join),
        }
    }

    fn set_utf8(&self, text: &str) {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.tx
            .send(OwnerCmd::SetPayload(
                OwnerPayload::Utf8(text.as_bytes().to_vec()),
                ack_tx,
            ))
            .unwrap();
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    fn set_incr_utf8(&self, text: &str, chunk_size: usize) {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.tx
            .send(OwnerCmd::SetPayload(
                OwnerPayload::IncrUtf8 {
                    data: text.as_bytes().to_vec(),
                    chunk_size,
                },
                ack_tx,
            ))
            .unwrap();
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    fn set_non_text(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.tx
            .send(OwnerCmd::SetPayload(OwnerPayload::NonText, ack_tx))
            .unwrap();
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    fn clear(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.tx.send(OwnerCmd::Clear(ack_tx)).unwrap();
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}

impl Drop for TestSelectionOwner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Atom {
    conn.intern_atom(false, name).unwrap().reply().unwrap().atom
}

// ============================================================================
// 3. X11 真测（Xvfb + SelectionOwner）
// ============================================================================

#[test]
fn x11_clipboard_real_xvfb_read_watch_dedup_incr_and_idle_shutdown() {
    let Some(xvfb) = XvfbGuard::try_spawn() else {
        eprintln!("[SKIP] 未找到可用的 Xvfb，跳过 X11 剪贴板真机测试（非假绿）");
        return;
    };

    let watcher = LinuxClipboardWatcher::for_x11_display(&xvfb.display);
    assert_eq!(watcher.capability(), ClipboardCapability::Supported);

    // 1) 空剪贴板 -> Ok("")
    assert_eq!(watcher.read_text().unwrap(), "");

    let owner = TestSelectionOwner::spawn(&xvfb.display);

    // 2) 中文 UTF-8 读取
    let zh_text = "哔哩哔哩番剧测试 https://www.bilibili.com/video/BV1xx411c7mD?p=2 🎬";
    owner.set_utf8(zh_text);
    assert_eq!(watcher.read_text().unwrap(), zh_text);

    // 3) 长文本（64 KiB 单次传输）
    let long_text = format!(
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ#{}",
        "中文长文本A".repeat(4500)
    );
    owner.set_utf8(&long_text);
    assert_eq!(watcher.read_text().unwrap(), long_text);

    // 4) 超大文本走 INCR 分片传输（120 KiB，每片 16 KiB）
    let incr_text = format!("INCR_START_{}_INCR_END", "测试分片12345678".repeat(5000));
    owner.set_incr_utf8(&incr_text, 16 * 1024);
    assert_eq!(watcher.read_text().unwrap(), incr_text);

    // 5) 非文本内容 -> Ok("")
    owner.set_non_text();
    assert_eq!(watcher.read_text().unwrap(), "");

    // 6) 清空后 -> Ok("")
    owner.clear();
    assert_eq!(watcher.read_text().unwrap(), "");

    // 7) XFixes 后台监听：变化推送 + 相同文本不重复 + 新文本继续推送 + 空闲停机 < 1 秒
    let watch = watcher.start_watch(Duration::from_millis(150)).unwrap();

    // 首次设置文本 A
    let link_a = "https://www.bilibili.com/video/BV1GJ411x7h7";
    owner.set_utf8(link_a);
    let ev1 = watch
        .receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("should receive first clipboard change via XFixes");
    assert_eq!(ev1.text, link_a);

    // 连续重复设置相同文本 A（重新抢占 owner 触发 XFixesSelectionNotify，但内容相同 -> 不应重复投递）
    owner.set_utf8(link_a);
    assert!(
        watch
            .receiver
            .recv_timeout(Duration::from_millis(250))
            .is_err(),
        "identical consecutive clipboard text must NOT be emitted twice"
    );

    // 切换为新文本 B -> 立即收到
    let link_b = "https://www.youtube.com/watch?v=aqz-KE-bpKQ";
    owner.set_utf8(link_b);
    let ev2 = watch
        .receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("should receive second distinct clipboard change");
    assert_eq!(ev2.text, link_b);

    // 空闲停机测试：对端完全不再变化，调用 stop() 必须在 1 秒内返回
    let t_stop = Instant::now();
    watch.stop();
    let stop_elapsed = t_stop.elapsed();
    assert!(
        stop_elapsed < Duration::from_secs(1),
        "idle XFixes watch stop took too long: {stop_elapsed:?}"
    );

    // 8) 轮询回退路径验证：禁用 XFixes 强制按 poll_interval 轮询，同样可收变化且空闲停机 < 1 秒
    let poll_watcher =
        LinuxClipboardWatcher::for_x11_display(&xvfb.display).with_force_x11_poll_fallback(true);
    let poll_watch = poll_watcher.start_watch(Duration::from_millis(60)).unwrap();
    // 启动首读会投递当前的 link_b
    let ev_init = poll_watch
        .receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("poll fallback should emit initial clipboard text");
    assert_eq!(ev_init.text, link_b);

    let link_c = "https://www.bilibili.com/bangumi/play/ep123456";
    owner.set_utf8(link_c);
    let ev_poll = poll_watch
        .receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("poll fallback should detect change");
    assert_eq!(ev_poll.text, link_c);

    let t_poll_stop = Instant::now();
    poll_watch.stop();
    let poll_stop_elapsed = t_poll_stop.elapsed();
    assert!(
        poll_stop_elapsed < Duration::from_secs(1),
        "idle poll-fallback watch stop took too long: {poll_stop_elapsed:?}"
    );
}

#[test]
fn x11_watcher_caches_probe_result_and_handles_concurrent_capability_reads() {
    // 验证多次调用 capability() 缓存命中且线程安全（无需 Xvfb 即可测）
    let watcher = Arc::new(LinuxClipboardWatcher::with_env(None, None, None));
    let counter = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let w = Arc::clone(&watcher);
        let c = Arc::clone(&counter);
        handles.push(thread::spawn(move || {
            for _ in 0..10 {
                assert!(matches!(
                    w.capability(),
                    ClipboardCapability::UnsupportedBackground { .. }
                ));
                c.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(counter.load(Ordering::Relaxed), 40);
}

#[test]
fn x11_watch_stop_meets_one_second_contract_when_selection_owner_hangs() {
    let Some(xvfb) = XvfbGuard::try_spawn() else {
        eprintln!("[SKIP] 未找到可用的 Xvfb，跳过挂死 selection owner 停机测试（非假绿）");
        return;
    };

    // 造一个抢占 CLIPBOARD 但永不回应 SelectionRequest 的 owner
    let disp = xvfb.display.clone();
    let stop_owner = Arc::new(AtomicBool::new(false));
    let stop_owner_flag = Arc::clone(&stop_owner);
    let (owned_tx, owned_rx) = mpsc::channel::<()>();
    let (req_tx, req_rx) = mpsc::channel::<()>();
    let owner_join = thread::spawn(move || {
        let (conn, screen_num) = RustConnection::connect(Some(&disp)).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let win: Window = conn.generate_id().unwrap();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        let clipboard = intern(&conn, b"CLIPBOARD");
        conn.set_selection_owner(win, clipboard, x11rb::CURRENT_TIME)
            .unwrap();
        conn.flush().unwrap();
        let _ = owned_tx.send(());

        let mut notified = false;
        while !stop_owner_flag.load(Ordering::Acquire) {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                if matches!(ev, Event::SelectionRequest(_)) && !notified {
                    notified = true;
                    let _ = req_tx.send(());
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
    });

    owned_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // 默认 read_timeout 为 2 秒；监听路径应将其钳到 <= 800ms，使 stop() 在 1 秒内返回
    let watcher = LinuxClipboardWatcher::for_x11_display(&xvfb.display);
    let watch = watcher.start_watch(Duration::from_millis(100)).unwrap();
    req_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("watch thread should send SelectionRequest to hanging owner");

    let t_stop = Instant::now();
    watch.stop();
    let stop_elapsed = t_stop.elapsed();

    stop_owner.store(true, Ordering::Release);
    let _ = owner_join.join();

    assert!(
        stop_elapsed < Duration::from_secs(1),
        "watch stop with hanging owner exceeded 1s contract: {stop_elapsed:?}"
    );
}
