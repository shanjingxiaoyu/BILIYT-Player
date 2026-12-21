#![cfg(windows)]

//! T10 Windows 平台后端气密集成测试。
//!
//! 气密纪律：
//! - 注册表只读写带 `PID + 计数器` 的唯一测试子键并在 `Drop` 中彻底清理，绝不触碰真实 `biliyt` 或系统代理键；
//! - 绝不写系统剪贴板，也不对用户当前剪贴板内容做断言；
//! - 绝不真正发送媒体键（仅测序列组装与可注入回调）；
//! - 绝不读取或打印真实 `%APPDATA%\BiliYTPlayer\.env`；
//! - 绝不启动真实 mpv、不联网、不杀任何非本测试亲手拉起的进程；
//! - 管道名与互斥体名全部带 `PID + 计数器` 唯一化，可与日用实例及并行测试共存。

use std::env;
use std::ffi::{c_void, OsStr};
use std::fs;
use std::mem::{offset_of, size_of};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use biliyt_core::proxy::ProxyKind;
use biliyt_core::yt::VIRTUAL_GPU_KEYWORDS;
use biliyt_platform::win::ffi::{
    last_error_code, reg_create_key, reg_delete_key, reg_open_key, reg_query_string, reg_set_sz,
    to_wide_null, write_all_handle, ConnectNamedPipe, CreateFileW, CreateNamedPipeW,
    DisconnectNamedPipe, OwnedHandle, PeekNamedPipe, ReadFile, RegDeleteValueW, RegSetValueExW,
    DEVMODEW, DISPLAY_DEVICEW, DWORD, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, GENERIC_WRITE,
    HKEY_CURRENT_USER, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEY_CREATE_SUB_KEY, KEY_READ,
    KEY_SET_VALUE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, REG_DWORD,
    REG_EXPAND_SZ, REG_SZ, VK_MEDIA_PLAY_PAUSE,
};
use biliyt_platform::win::{
    build_media_pause_sequence, config_dir_with, credential_store_with, is_cargo_target_exe,
    parse_windows_proxy_server, pause_browser_media_with, probe_version_with_timeout,
    start_clipboard_watch_with, MediaKeyEvent,
};
use biliyt_platform::{
    filter_owned_mpv_pids, resolve_proxy_with, ActivationMessage, ClipboardCapability,
    ClipboardWatcher, CredentialStore, DepCheckRequest, DepChecker, HardwareProbe, MediaPause,
    MediaPauseReport, MpvCommand, MpvEventRead, MpvIpc, PlatformError, ProcessGuard,
    ProtocolRegistrar, ProtocolRegistrationStatus, ProxySource, Sessdata, SingleInstance,
    SingleInstanceOutcome, SystemProxy, WindowsClipboard, WindowsDepChecker, WindowsHardwareProbe,
    WindowsMediaPause, WindowsMpvIpc, WindowsProcessGuard, WindowsProtocolRegistrar,
    WindowsSingleInstance, WindowsSystemProxy,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
static UNIQUE_COUNTER: AtomicUsize = AtomicUsize::new(1);

fn unique_id() -> usize {
    UNIQUE_COUNTER.fetch_add(1, Ordering::SeqCst)
}

fn unique_pipe_name(tag: &str) -> String {
    format!(
        r"\\.\pipe\biliyt_t10_{}_{}_{}",
        tag,
        std::process::id(),
        unique_id()
    )
}

fn unique_mutex_name(tag: &str) -> String {
    format!(
        r"Local\BiliYTPlayer_T10_{}_{}_{}",
        tag,
        std::process::id(),
        unique_id()
    )
}

/// 临时目录 RAII 守卫。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "biliyt_platform_t10_{}_{}_{}",
            tag,
            std::process::id(),
            unique_id()
        ));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// HKCU 临时注册表子键 RAII 守卫（按传入的叶到根顺序删除）。
struct RegCleanupGuard {
    subkeys_leaf_first: Vec<String>,
}

impl RegCleanupGuard {
    fn new(subkeys_leaf_first: Vec<String>) -> Self {
        Self { subkeys_leaf_first }
    }
}

impl Drop for RegCleanupGuard {
    fn drop(&mut self) {
        for sub in &self.subkeys_leaf_first {
            let _ = reg_delete_key(HKEY_CURRENT_USER, sub);
        }
    }
}

/// 测试自拉子进程 RAII 守卫，防止断言失败时留下孤儿进程。
struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 现编一次微型 Rust 测试助手 exe（支持 `sleep <ms>` 与 `--version`），避免依赖系统工具或 `.cmd`。
fn test_helper_exe() -> &'static Path {
    static HELPER: OnceLock<PathBuf> = OnceLock::new();
    HELPER
        .get_or_init(|| {
            let dir = std::env::temp_dir().join(format!(
                "biliyt_platform_t10_helper_{}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create helper build dir");
            let src_path = dir.join("helper.rs");
            let exe_path = dir.join("helper.exe");

            let src = r#"
use std::env;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("--version") {
        let is_slow = env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().eq_ignore_ascii_case("slow_tool")))
            .unwrap_or(false);
        if is_slow {
            thread::sleep(Duration::from_secs(10));
        }
        println!("fake-tool 9.9.9-test");
        return;
    }
    if args.get(1).map(String::as_str) == Some("sleep") {
        let ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(15_000);
        thread::sleep(Duration::from_millis(ms));
        return;
    }
    if args.get(1).map(String::as_str) == Some("exit-code") {
        let code: i32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
        std::process::exit(code);
    }
    if args.get(1).map(String::as_str) == Some("slow-version") {
        thread::sleep(Duration::from_secs(5));
        println!("too-late 0.0.1");
    }
}
"#;
            fs::write(&src_path, src).expect("write helper.rs");
            let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let out = Command::new(rustc)
                .arg("--edition=2021")
                .arg(&src_path)
                .arg("-o")
                .arg(&exe_path)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .expect("run rustc to compile test helper");
            assert!(
                out.status.success(),
                "rustc failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            exe_path
        })
        .as_path()
}

/// 轮询等待条件满足（带超时上限），替代固定时长盲睡。
fn poll_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    pred()
}

// ============================================================================
// 1. 契约装配、FFI 布局与安全注册表边界
// ============================================================================

#[test]
fn public_types_are_object_safe_send_sync_and_layouts_match_win32() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<WindowsClipboard>();
    assert_send_sync::<WindowsSystemProxy>();
    assert_send_sync::<WindowsHardwareProbe>();
    assert_send_sync::<WindowsProtocolRegistrar>();
    assert_send_sync::<WindowsSingleInstance>();
    assert_send_sync::<WindowsProcessGuard>();
    assert_send_sync::<WindowsMediaPause>();
    assert_send_sync::<WindowsMpvIpc>();
    assert_send_sync::<WindowsDepChecker>();

    // 验证全部 9 个公开类型均可作为冻结 trait 对象装配
    let _: Box<dyn ClipboardWatcher> = Box::new(WindowsClipboard::new());
    let _: Box<dyn SystemProxy> = Box::new(WindowsSystemProxy::new());
    let _: Box<dyn HardwareProbe> = Box::new(WindowsHardwareProbe::new());
    let _: Box<dyn ProtocolRegistrar> = Box::new(WindowsProtocolRegistrar::new());
    let _: Box<dyn SingleInstance> = Box::new(WindowsSingleInstance::new());
    let _: Box<dyn ProcessGuard> = Box::new(WindowsProcessGuard::new());
    let _: Box<dyn MediaPause> = Box::new(WindowsMediaPause::new());
    let _: Box<dyn MpvIpc> = Box::new(WindowsMpvIpc::new());
    let _: Box<dyn DepChecker> = Box::new(WindowsDepChecker::new());

    // 完整 220 字节 DEVMODEW 布局与关键字段偏移硬校验
    assert_eq!(size_of::<DEVMODEW>(), 220);
    assert_eq!(offset_of!(DEVMODEW, dmSize), 68);
    assert_eq!(offset_of!(DEVMODEW, dmPelsWidth), 172);
    assert_eq!(offset_of!(DEVMODEW, dmPelsHeight), 176);
    assert_eq!(offset_of!(DEVMODEW, dmDisplayFrequency), 184);
    assert_eq!(size_of::<DISPLAY_DEVICEW>(), 840);
}

#[test]
fn reg_query_string_handles_non_nul_expand_sz_and_wrong_type() {
    let subkey = format!(
        r"Software\BiliYTPlayer_T10_RegTest_{}_{}",
        std::process::id(),
        unique_id()
    );
    let _cleanup = RegCleanupGuard::new(vec![subkey.clone()]);

    let key = reg_create_key(
        HKEY_CURRENT_USER,
        &subkey,
        KEY_SET_VALUE | KEY_CREATE_SUB_KEY | KEY_READ,
    )
    .expect("create test reg key");

    // 1) 正常 REG_SZ
    reg_set_sz(&key, "Normal", "hello-win32").unwrap();
    assert_eq!(
        reg_query_string(&key, "Normal").unwrap().as_deref(),
        Some("hello-win32")
    );

    // 2) 不带结尾 NUL 的 REG_SZ（直接写入原始 UTF-16 字节）
    let no_nul_name = to_wide_null("NoNul");
    let no_nul_units: Vec<u16> = "raw_no_nul".encode_utf16().collect();
    // SAFETY: 测试写入合法 UTF-16 字节切片到本测试专用子键，长度精确匹配 `no_nul_units`。
    let rc = unsafe {
        RegSetValueExW(
            key.as_raw(),
            no_nul_name.as_ptr(),
            0,
            REG_SZ,
            no_nul_units.as_ptr().cast::<u8>(),
            (no_nul_units.len() * 2) as DWORD,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(
        reg_query_string(&key, "NoNul").unwrap().as_deref(),
        Some("raw_no_nul")
    );

    // 3) REG_EXPAND_SZ 自动展开环境变量
    let expand_name = to_wide_null("ExpandMe");
    let expand_val = to_wide_null("%SystemRoot%\\System32");
    // SAFETY: 写入以 NUL 结尾的 `REG_EXPAND_SZ` 值到测试专用子键。
    let rc2 = unsafe {
        RegSetValueExW(
            key.as_raw(),
            expand_name.as_ptr(),
            0,
            REG_EXPAND_SZ,
            expand_val.as_ptr().cast::<u8>(),
            (expand_val.len() * 2) as DWORD,
        )
    };
    assert_eq!(rc2, 0);
    let expanded = reg_query_string(&key, "ExpandMe").unwrap().unwrap();
    assert!(
        !expanded.contains("%SystemRoot%") && expanded.to_ascii_lowercase().ends_with("system32"),
        "expected expanded SystemRoot path, got: {expanded}"
    );

    // 4) 类型不对（REG_DWORD）必须返回 InvalidData 错误
    let dword_name = to_wide_null("WrongType");
    let dword_val: u32 = 42;
    // SAFETY: 写入 4 字节 `REG_DWORD` 值到测试专用子键。
    let rc3 = unsafe {
        RegSetValueExW(
            key.as_raw(),
            dword_name.as_ptr(),
            0,
            REG_DWORD,
            (&dword_val as *const u32).cast::<u8>(),
            4,
        )
    };
    assert_eq!(rc3, 0);
    let err = reg_query_string(&key, "WrongType").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

// ============================================================================
// 2. 剪贴板（能力 + 注入假源测首读/去重/重试/快速退出，不写也不测用户剪贴板内容）
// ============================================================================

#[test]
fn clipboard_capability_and_watch_loop_emit_dedup_retry_and_fast_stop() {
    let cb = WindowsClipboard::new();
    assert_eq!(cb.capability(), ClipboardCapability::Supported);
    // 只读不写，不断言用户当前剪贴板内容，只确认 API 路径不崩溃
    let _ = cb.read_text();

    let seq = Arc::new(AtomicU32::new(10));
    let state: Arc<Mutex<(Result<String, String>, usize)>> = Arc::new(Mutex::new((
        Ok("https://www.bilibili.com/video/BV1initial".to_string()),
        0usize,
    )));

    let seq_c = Arc::clone(&seq);
    let state_c = Arc::clone(&state);
    let watch = start_clipboard_watch_with(
        Duration::from_millis(20),
        move || seq_c.load(Ordering::SeqCst),
        move || {
            let mut g = state_c.lock().unwrap();
            g.1 += 1;
            match &g.0 {
                Ok(s) => Ok(s.clone()),
                Err(msg) => Err(PlatformError::Other(msg.clone())),
            }
        },
    )
    .expect("start fake clipboard watch");

    // 1) 启动首读应投递当前非空剪贴板文本
    let ev1 = watch
        .receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("initial clipboard event");
    assert_eq!(ev1.text, "https://www.bilibili.com/video/BV1initial");

    // 2) 序列号变化但内容不变：去重不重复投递
    seq.store(11, Ordering::SeqCst);
    assert!(
        watch
            .receiver
            .recv_timeout(Duration::from_millis(120))
            .is_err(),
        "duplicate text with new seq must not re-emit"
    );

    // 3) 模拟一次瞬态读取失败，再恢复为新文本：不得漏事件
    {
        let mut g = state.lock().unwrap();
        g.0 = Err("transient lock".to_string());
    }
    seq.store(12, Ordering::SeqCst);
    assert!(poll_until(Duration::from_millis(400), || {
        state.lock().unwrap().1 >= 3
    }));
    {
        let mut g = state.lock().unwrap();
        g.0 = Ok("https://youtu.be/dQw4w9WgXcQ".to_string());
    }
    let ev2 = watch
        .receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("should recover from transient error and emit new text");
    assert_eq!(ev2.text, "https://youtu.be/dQw4w9WgXcQ");

    // 4) 清空剪贴板后再复制同文本，应允许重新投递
    {
        let mut g = state.lock().unwrap();
        g.0 = Ok(String::new());
    }
    seq.store(13, Ordering::SeqCst);
    assert!(poll_until(Duration::from_millis(400), || {
        state.lock().unwrap().1 >= 5
    }));
    {
        let mut g = state.lock().unwrap();
        g.0 = Ok("https://youtu.be/dQw4w9WgXcQ".to_string());
    }
    seq.store(14, Ordering::SeqCst);
    let ev3 = watch
        .receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("same text after clipboard cleared should emit");
    assert_eq!(ev3.text, "https://youtu.be/dQw4w9WgXcQ");

    watch.stop();

    // 5) 即使 poll_interval 很长（5s），stop 仍须在约 1 秒内迅速退出
    let long_watch = start_clipboard_watch_with(Duration::from_secs(5), || 1, || Ok(String::new()))
        .expect("start long-poll watch");
    let t0 = Instant::now();
    long_watch.stop();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "clipboard watch stop took too long: {elapsed:?}"
    );
}

#[test]
fn clipboard_watch_retries_initial_read_error_even_when_seq_unchanged() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);

    // 序列号全程固定为 42；首次读取返回 Err，第二次恢复 Ok，事件必须投递出来
    let watch = start_clipboard_watch_with(
        Duration::from_millis(20),
        || 42,
        move || {
            let n = attempts_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(PlatformError::Other("clipboard busy on startup".into()))
            } else {
                Ok("https://www.bilibili.com/video/BV1startupRetry".to_string())
            }
        },
    )
    .expect("start retry-initial clipboard watch");

    let ev = watch
        .receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("initial clipboard read failure must be retried even if seq unchanged");
    assert_eq!(ev.text, "https://www.bilibili.com/video/BV1startupRetry");
    assert!(attempts.load(Ordering::SeqCst) >= 2);

    watch.stop();
}

// ============================================================================
// 3. 系统代理（纯解析全形态 + 唯一测试子键 + resolve_proxy_with 联动验证）
// ============================================================================

#[test]
fn proxy_server_parser_covers_all_windows_forms() {
    assert_eq!(parse_windows_proxy_server(""), None);
    assert_eq!(parse_windows_proxy_server("   "), None);
    assert_eq!(
        parse_windows_proxy_server(" 127.0.0.1:7890 "),
        Some("127.0.0.1:7890".to_string())
    );
    assert_eq!(
        parse_windows_proxy_server("http://127.0.0.1:7890"),
        Some("http://127.0.0.1:7890".to_string())
    );
    assert_eq!(
        parse_windows_proxy_server("socks5://127.0.0.1:1080"),
        Some("socks5://127.0.0.1:1080".to_string())
    );
    // 带查询参数 `=` 的 PAC URL 不能被误判为 proto=addr 映射
    assert_eq!(
        parse_windows_proxy_server("http://127.0.0.1:7890/proxy.pac?token=abc"),
        Some("http://127.0.0.1:7890/proxy.pac?token=abc".to_string())
    );
    // 多协议映射：优先 https > http > socks，忽略 ftp、空段与多余空格
    assert_eq!(
        parse_windows_proxy_server(
            "http=127.0.0.1:7890;https=127.0.0.1:7891;ftp=127.0.0.1:21;socks=127.0.0.1:1080"
        ),
        Some("127.0.0.1:7891".to_string())
    );
    assert_eq!(
        parse_windows_proxy_server(" ; ftp = 127.0.0.1:21 ; http = 127.0.0.1:7890 ; "),
        Some("127.0.0.1:7890".to_string())
    );
    assert_eq!(
        parse_windows_proxy_server("ftp=127.0.0.1:21; socks = 127.0.0.1:1080 ; "),
        Some("socks5://127.0.0.1:1080".to_string())
    );
    assert_eq!(
        parse_windows_proxy_server("socks4=127.0.0.1:1080"),
        Some("socks4://127.0.0.1:1080".to_string())
    );
    assert_eq!(
        parse_windows_proxy_server("socks=socks5://127.0.0.1:1080"),
        Some("socks5://127.0.0.1:1080".to_string())
    );
    assert_eq!(parse_windows_proxy_server("ftp=127.0.0.1:21"), None);
    assert_eq!(parse_windows_proxy_server("http=;https= ; ;"), None);
}

#[test]
fn system_proxy_registry_and_resolve_proxy_with_socks_and_pac() {
    let subkey = format!(
        r"Software\BiliYTPlayer_T10_ProxyTest_{}_{}",
        std::process::id(),
        unique_id()
    );
    let _cleanup = RegCleanupGuard::new(vec![subkey.clone()]);
    let proxy = WindowsSystemProxy::with_subkey(&subkey);

    // 键不存在 -> Ok(None)
    assert_eq!(proxy.raw_system_proxy().unwrap(), None);

    let key = reg_create_key(
        HKEY_CURRENT_USER,
        &subkey,
        KEY_SET_VALUE | KEY_CREATE_SUB_KEY | KEY_READ,
    )
    .unwrap();

    let set_dword = |name: &str, val: u32| {
        let wn = to_wide_null(name);
        // SAFETY: 写入 4 字节 DWORD 到测试专用注册表子键。
        let rc = unsafe {
            RegSetValueExW(
                key.as_raw(),
                wn.as_ptr(),
                0,
                REG_DWORD,
                (&val as *const u32).cast::<u8>(),
                4,
            )
        };
        assert_eq!(rc, 0);
    };

    // 1) ProxyEnable=0 且无 PAC -> Ok(None)
    set_dword("ProxyEnable", 0);
    reg_set_sz(&key, "ProxyServer", "127.0.0.1:7890").unwrap();
    assert_eq!(proxy.raw_system_proxy().unwrap(), None);

    // 2) ProxyEnable=0 且 AutoConfigURL 含 .pac -> 原样返回，喂给 resolve_proxy_with 识别为 PAC 并告警
    reg_set_sz(&key, "AutoConfigURL", "http://127.0.0.1:7890/proxy.pac").unwrap();
    assert_eq!(
        proxy.raw_system_proxy().unwrap().as_deref(),
        Some("http://127.0.0.1:7890/proxy.pac")
    );
    let resolved_pac = resolve_proxy_with(&proxy, |_| None, |_, _| false);
    assert_eq!(resolved_pac.source, ProxySource::System);
    assert_eq!(resolved_pac.kind, Some(ProxyKind::Pac));
    assert_eq!(resolved_pac.mpv_proxy, None);
    assert_eq!(resolved_pac.ytdlp_proxy, None);
    assert!(!resolved_pac.warnings.is_empty());

    // 3) ProxyEnable=1 + 多协议仅 socks= -> 喂进 resolve_proxy_with 走通同机 HTTP 端口探测
    set_dword("ProxyEnable", 1);
    reg_set_sz(&key, "ProxyServer", "ftp=127.0.0.1:21;socks=127.0.0.1:1080").unwrap();
    let resolved_socks_hit = resolve_proxy_with(
        &proxy,
        |_| None,
        |host, port| host == "127.0.0.1" && port == 7890,
    );
    assert_eq!(resolved_socks_hit.source, ProxySource::System);
    assert_eq!(resolved_socks_hit.kind, Some(ProxyKind::Socks));
    assert_eq!(
        resolved_socks_hit.mpv_proxy.as_deref(),
        Some("http://127.0.0.1:7890/")
    );
    assert_eq!(
        resolved_socks_hit.ytdlp_proxy.as_deref(),
        Some("socks5://127.0.0.1:1080")
    );
    assert!(resolved_socks_hit.warnings.is_empty());

    // 同机无 HTTP 端口时，mpv 为 None 并产出告警，yt-dlp 保留 socks5://
    let resolved_socks_miss = resolve_proxy_with(&proxy, |_| None, |_, _| false);
    assert_eq!(resolved_socks_miss.kind, Some(ProxyKind::Socks));
    assert_eq!(resolved_socks_miss.mpv_proxy, None);
    assert_eq!(
        resolved_socks_miss.ytdlp_proxy.as_deref(),
        Some("socks5://127.0.0.1:1080")
    );
    assert!(!resolved_socks_miss.warnings.is_empty());

    // 4) ProxyEnable=1 + 纯 host:port -> 通用层自动补 http://
    reg_set_sz(&key, "ProxyServer", "127.0.0.1:7890").unwrap();
    let resolved_http = resolve_proxy_with(&proxy, |_| None, |_, _| false);
    assert_eq!(resolved_http.kind, Some(ProxyKind::Http));
    assert_eq!(
        resolved_http.mpv_proxy.as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(
        resolved_http.ytdlp_proxy.as_deref(),
        Some("http://127.0.0.1:7890")
    );
}

#[test]
fn system_proxy_wpad_non_pac_url_returns_no_proxy_with_warning() {
    let subkey = format!(
        r"Software\BiliYTPlayer_T10_WpadTest_{}_{}",
        std::process::id(),
        unique_id()
    );
    let _cleanup = RegCleanupGuard::new(vec![subkey.clone()]);
    let proxy = WindowsSystemProxy::with_subkey(&subkey);

    let key = reg_create_key(
        HKEY_CURRENT_USER,
        &subkey,
        KEY_SET_VALUE | KEY_CREATE_SUB_KEY | KEY_READ,
    )
    .unwrap();
    let enable: u32 = 0;
    let wn = to_wide_null("ProxyEnable");
    // SAFETY: 写入 4 字节 ProxyEnable=0 到测试专用子键。
    let rc = unsafe {
        RegSetValueExW(
            key.as_raw(),
            wn.as_ptr(),
            0,
            REG_DWORD,
            (&enable as *const u32).cast::<u8>(),
            4,
        )
    };
    assert_eq!(rc, 0);

    // 1) 非 .pac 后缀的 AutoConfigURL（如 wpad.dat）：不得被误当 HTTP 代理，双端均 None 且有告警
    reg_set_sz(&key, "AutoConfigURL", "http://wpad.corp/wpad.dat").unwrap();
    let raw_err = proxy.raw_system_proxy().unwrap_err();
    assert!(
        matches!(&raw_err, PlatformError::Other(msg) if msg.contains("PAC") && msg.contains("wpad.dat")),
        "unexpected wpad error: {raw_err:?}"
    );
    let resolved_wpad = resolve_proxy_with(&proxy, |_| None, |_, _| false);
    assert_eq!(resolved_wpad.mpv_proxy, None);
    assert_eq!(resolved_wpad.ytdlp_proxy, None);
    assert!(
        !resolved_wpad.warnings.is_empty()
            && resolved_wpad
                .warnings
                .iter()
                .any(|w| w.contains("wpad.dat") && w.contains("PAC")),
        "expected PAC warning mentioning wpad.dat, got: {:?}",
        resolved_wpad.warnings
    );

    // 2) 标准 .pac 地址保持原样走 core ProxyKind::Pac 通用告警
    reg_set_sz(&key, "AutoConfigURL", "http://127.0.0.1:7890/proxy.pac").unwrap();
    let resolved_pac = resolve_proxy_with(&proxy, |_| None, |_, _| false);
    assert_eq!(resolved_pac.kind, Some(ProxyKind::Pac));
    assert_eq!(resolved_pac.mpv_proxy, None);
    assert_eq!(resolved_pac.ytdlp_proxy, None);
    assert!(!resolved_pac.warnings.is_empty());
}

// ============================================================================
// 4. 硬件探测（force_fallback + 真机形状校验，不写死本机分辨率）
// ============================================================================

#[test]
fn hardware_probe_fallback_and_live_shape() {
    let probe = WindowsHardwareProbe::new();

    let fb = probe.probe(true).expect("force fallback should succeed");
    assert!(fb.display_is_fallback);
    assert_eq!(fb.profile.width, 1920);
    assert_eq!(fb.profile.height, 1080);
    assert_eq!(fb.profile.refresh_hz, 60);
    assert!(fb.profile.gpus.is_empty());
    assert!(!fb.notes.is_empty());

    let live = probe
        .probe(false)
        .expect("live hardware probe should succeed");
    assert!(live.profile.width > 0);
    assert!(live.profile.height > 0);
    assert!(live.profile.refresh_hz > 0);
    assert!(!live.display_source.is_empty());
    assert!(!live.gpu_source.is_empty());
    for gpu in &live.profile.gpus {
        let low = gpu.to_lowercase();
        for kw in VIRTUAL_GPU_KEYWORDS {
            assert!(
                !low.contains(kw),
                "virtual GPU keyword {kw:?} leaked into physical GPU list: {gpu:?}"
            );
        }
    }
}

// ============================================================================
// 5. 协议注册（唯一测试子键：Skipped / Registered / AlreadyCurrent / 自愈 / 注销）
// ============================================================================

#[test]
fn protocol_registrar_full_lifecycle_in_isolated_subkey() {
    let base = format!(
        r"Software\Classes\biliyt-test-{}-{}",
        std::process::id(),
        unique_id()
    );
    let _cleanup = RegCleanupGuard::new(vec![
        format!(r"{base}\shell\open\command"),
        format!(r"{base}\shell\open"),
        format!(r"{base}\shell"),
        base.clone(),
    ]);

    let reg = WindowsProtocolRegistrar::with_base_subkey(&base);

    // 1) Cargo target 路径判定与 force=false 跳过语义
    assert!(is_cargo_target_exe(Path::new(
        r"C:\repo\rust\target\debug\biliyt.exe"
    )));
    assert!(is_cargo_target_exe(Path::new(
        r"C:\repo\rust\target\release\biliyt.exe"
    )));
    assert!(!is_cargo_target_exe(Path::new(
        r"C:\Program Files\BiliYTPlayer\biliyt.exe"
    )));

    let target_exe = Path::new(r"C:\repo\rust\target\debug\biliyt.exe");
    let skipped = reg.ensure_registered(target_exe, false).unwrap();
    assert!(matches!(
        skipped,
        ProtocolRegistrationStatus::Skipped { .. }
    ));
    assert!(reg_open_key(HKEY_CURRENT_USER, &base, KEY_READ)
        .unwrap()
        .is_none());

    // 2) 首次注册正常路径
    let path_a = PathBuf::from(r"C:\FakeApp\V1\BiliYTPlayer.exe");
    let st1 = reg.ensure_registered(&path_a, false).unwrap();
    assert_eq!(
        st1,
        ProtocolRegistrationStatus::Registered {
            target_exe: path_a.clone()
        }
    );

    // 核对写入的注册表键值与 legacy 完全一致
    let base_key = reg_open_key(HKEY_CURRENT_USER, &base, KEY_READ)
        .unwrap()
        .expect("base key must exist");
    assert_eq!(
        reg_query_string(&base_key, "").unwrap().as_deref(),
        Some("URL:BiliYTPlayer Protocol")
    );
    assert_eq!(
        reg_query_string(&base_key, "URL Protocol")
            .unwrap()
            .as_deref(),
        Some("")
    );
    let cmd_key = reg_open_key(
        HKEY_CURRENT_USER,
        &format!(r"{base}\shell\open\command"),
        KEY_READ,
    )
    .unwrap()
    .expect("command key must exist");
    assert_eq!(
        reg_query_string(&cmd_key, "").unwrap().as_deref(),
        Some(r#""C:\FakeApp\V1\BiliYTPlayer.exe" "%1""#)
    );
    drop(base_key);
    drop(cmd_key);

    // 3) 再次注册相同路径（大小写不同）-> AlreadyCurrent
    let path_a_upper = PathBuf::from(r"c:\fakeapp\v1\biliytplayer.exe");
    assert_eq!(
        reg.ensure_registered(&path_a_upper, false).unwrap(),
        ProtocolRegistrationStatus::AlreadyCurrent
    );

    // 4) 程序搬家换路径 -> 自动覆写自愈返回 Registered
    let path_b = PathBuf::from(r"D:\MovedApp\BiliYTPlayer.exe");
    assert_eq!(
        reg.ensure_registered(&path_b, false).unwrap(),
        ProtocolRegistrationStatus::Registered {
            target_exe: path_b.clone()
        }
    );
    let cmd_key2 = reg_open_key(
        HKEY_CURRENT_USER,
        &format!(r"{base}\shell\open\command"),
        KEY_READ,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        reg_query_string(&cmd_key2, "").unwrap().as_deref(),
        Some(r#""D:\MovedApp\BiliYTPlayer.exe" "%1""#)
    );
    drop(cmd_key2);

    // 5) 注销返回 true，再注销返回 false
    assert!(reg.unregister().unwrap());
    assert!(!reg.unregister().unwrap());
}

#[test]
fn protocol_registrar_rejects_relative_path_and_repairs_missing_url_protocol() {
    let base = format!(
        r"Software\Classes\biliyt-test-edge-{}-{}",
        std::process::id(),
        unique_id()
    );
    let _cleanup = RegCleanupGuard::new(vec![
        format!(r"{base}\shell\open\command"),
        format!(r"{base}\shell\open"),
        format!(r"{base}\shell"),
        base.clone(),
    ]);

    let reg = WindowsProtocolRegistrar::with_base_subkey(&base);

    // 1) 非绝对路径（即使指向不存在的文件）必须直接返回 InvalidData，绝不写进注册表
    let rel_err = reg
        .ensure_registered(Path::new(r"relative\dir\BiliYTPlayer.exe"), true)
        .unwrap_err();
    assert!(
        matches!(rel_err, PlatformError::InvalidData(_)),
        "relative path must return InvalidData, got: {rel_err:?}"
    );
    assert!(reg_open_key(HKEY_CURRENT_USER, &base, KEY_READ)
        .unwrap()
        .is_none());

    // 2) command 已指向当前 exe 但根键 URL Protocol 值被删除时，必须覆写修复而非返 AlreadyCurrent
    let path_a = PathBuf::from(r"C:\FakeApp\Repair\BiliYTPlayer.exe");
    assert_eq!(
        reg.ensure_registered(&path_a, false).unwrap(),
        ProtocolRegistrationStatus::Registered {
            target_exe: path_a.clone()
        }
    );
    assert_eq!(
        reg.ensure_registered(&path_a, false).unwrap(),
        ProtocolRegistrationStatus::AlreadyCurrent
    );

    // 删除根键下的 "URL Protocol" 值
    let base_key = reg_open_key(HKEY_CURRENT_USER, &base, KEY_SET_VALUE)
        .unwrap()
        .expect("base key must exist");
    let val_name = to_wide_null("URL Protocol");
    // SAFETY: 删除本测试专用子键下的 `URL Protocol` 值以模拟残缺注册项。
    let rc = unsafe { RegDeleteValueW(base_key.as_raw(), val_name.as_ptr()) };
    assert_eq!(rc, 0);
    drop(base_key);

    // 再次 ensure_registered 必须发现缺失并修复返回 Registered
    assert_eq!(
        reg.ensure_registered(&path_a, false).unwrap(),
        ProtocolRegistrationStatus::Registered {
            target_exe: path_a.clone()
        }
    );
    let base_key_after = reg_open_key(HKEY_CURRENT_USER, &base, KEY_READ)
        .unwrap()
        .unwrap();
    assert_eq!(
        reg_query_string(&base_key_after, "URL Protocol")
            .unwrap()
            .as_deref(),
        Some("")
    );
}

// ============================================================================
// 6. 单实例与热唤起命名管道（主/次、转发、坏消息容错、挂起客户端/无人连接停止、重抢占）
// ============================================================================

fn open_raw_pipe_writer(pipe_name: &str) -> OwnedHandle {
    let wide = to_wide_null(pipe_name);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // SAFETY: 测试用原始命名管道客户端连接本测试专用管道。
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if let Some(h) = OwnedHandle::from_raw(raw) {
            return h;
        }
        assert!(
            Instant::now() < deadline,
            "failed to connect raw test client to {pipe_name}: err={}",
            last_error_code()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn single_instance_primary_secondary_forward_bad_payload_and_reacquire() {
    let mutex = unique_mutex_name("si_main");
    let pipe = unique_pipe_name("si_main");

    let primary = WindowsSingleInstance::with_names(&mutex, &pipe);
    let secondary = WindowsSingleInstance::with_names(&mutex, &pipe);

    let listener = match primary.acquire().unwrap() {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => panic!("first acquire must be Primary"),
    };

    // 同进程第二次 CreateMutexW 也返回 ERROR_ALREADY_EXISTS -> AlreadyRunning
    assert!(matches!(
        secondary.acquire().unwrap(),
        SingleInstanceOutcome::AlreadyRunning
    ));

    // 1) 转发 OpenUrl 与 ShowWindow
    let url_msg = ActivationMessage::OpenUrl {
        url: "https://www.bilibili.com/video/BV1xx411c7mD".to_string(),
        page_paused: false,
    };
    secondary.forward_activation(&url_msg).unwrap();
    assert_eq!(
        listener
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        url_msg
    );

    secondary
        .forward_activation(&ActivationMessage::ShowWindow)
        .unwrap();
    assert_eq!(
        listener
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        ActivationMessage::ShowWindow
    );

    // 2) 原始管道客户端发送坏消息（畸形 JSON、file:// 危险链接、超长载荷）不得杀死监听线程
    let bad_payloads: Vec<Vec<u8>> = vec![
        b"not valid json at all\n".to_vec(),
        br#"{"v":1,"type":"open_url","url":"file:///C:/Windows/win.ini"}"#.to_vec(),
        vec![b'a'; 10_000],
    ];
    for payload in bad_payloads {
        let h = open_raw_pipe_writer(&pipe);
        let _ = write_all_handle(&h, &payload);
        drop(h);
    }

    // 坏消息之后仍能正常接收下一条合法消息
    let after_bad = ActivationMessage::OpenUrl {
        url: "https://youtu.be/dQw4w9WgXcQ".to_string(),
        page_paused: false,
    };
    secondary.forward_activation(&after_bad).unwrap();
    assert_eq!(
        listener
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        after_bad
    );

    // 3) 无人连接时停止应在约 1 秒内干净退出
    let t0 = Instant::now();
    listener.stop();
    let stop_elapsed = t0.elapsed();
    assert!(
        stop_elapsed < Duration::from_secs(1),
        "idle stop took too long: {stop_elapsed:?}"
    );

    // 4) 主实例丢弃后，互斥体已释放，可以重新抢占成为主实例
    let listener2 = match secondary.acquire().unwrap() {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => {
            panic!("re-acquire after primary drop must succeed")
        }
    };
    listener2.stop();
}

#[test]
fn single_instance_silent_client_does_not_hang_stop_or_block_forever() {
    // 场景 A：客户端连上什么都不发，调用 stop 必须在约 2 秒内回来
    let mutex_a = unique_mutex_name("si_silent_stop");
    let pipe_a = unique_pipe_name("si_silent_stop");
    let si_a = WindowsSingleInstance::with_names(&mutex_a, &pipe_a);
    let listener_a = match si_a.acquire().unwrap() {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => panic!("expected Primary"),
    };
    let _silent_client = open_raw_pipe_writer(&pipe_a);
    let t0 = Instant::now();
    listener_a.stop();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "stop with silent client took too long: {elapsed:?}"
    );

    // 场景 B：不停止时，哑巴客户端超时断开后服务端继续为下一个合法客户端服务
    let mutex_b = unique_mutex_name("si_silent_recover");
    let pipe_b = unique_pipe_name("si_silent_recover");
    let si_b = WindowsSingleInstance::with_names(&mutex_b, &pipe_b)
        .with_client_read_timeout(Duration::from_millis(200));
    let listener_b = match si_b.acquire().unwrap() {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => panic!("expected Primary"),
    };
    let _silent_client_b = open_raw_pipe_writer(&pipe_b);
    si_b.forward_activation(&ActivationMessage::ShowWindow)
        .expect("forward after silent client timeout should succeed");
    assert_eq!(
        listener_b
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        ActivationMessage::ShowWindow
    );
    listener_b.stop();
}

#[test]
fn single_instance_rejects_squatted_pipe_and_forward_timeout_explains_context() {
    // 1) P2-1：先用原始 CreateNamedPipeW 占住同名管道，acquire 必须报错而不能成为主实例
    let mutex_sq = unique_mutex_name("si_squat");
    let pipe_sq = unique_pipe_name("si_squat");
    let _squatter = create_test_pipe_server(&pipe_sq);

    let si_sq = WindowsSingleInstance::with_names(&mutex_sq, &pipe_sq);
    let acquire_err = si_sq
        .acquire()
        .expect_err("acquire must fail when pipe name is already squatted");
    assert!(
        matches!(acquire_err, PlatformError::Io(_)),
        "expected Io error from FILE_FLAG_FIRST_PIPE_INSTANCE, got: {acquire_err:?}"
    );
    drop(_squatter);

    // 2) P2-5：无 Rust 管道服务端时转发超时必须返回带管道名与 Python/退出说明的 PlatformError::Other
    let mutex_to = unique_mutex_name("si_fwd_to");
    let pipe_to = unique_pipe_name("si_fwd_to");
    let si_to = WindowsSingleInstance::with_names(&mutex_to, &pipe_to)
        .with_forward_timeout(Duration::from_millis(120));
    let fwd_err = si_to
        .forward_activation(&ActivationMessage::ShowWindow)
        .unwrap_err();
    match fwd_err {
        PlatformError::Other(msg) => {
            assert!(
                msg.contains(&pipe_to),
                "forward timeout error must mention pipe name {pipe_to}: {msg}"
            );
            assert!(
                msg.contains("Python"),
                "forward timeout error must mention legacy Python hint: {msg}"
            );
        }
        other => panic!("expected PlatformError::Other on forward timeout, got: {other:?}"),
    }
}

// ============================================================================
// 7. 进程守卫（两个不同目录 mpv.exe，安全绳只杀本软件路径，绝不误杀独立 mpv）
// ============================================================================

#[test]
fn process_guard_enumerates_and_kills_only_owned_mpv_path() {
    let dir = TempDirGuard::new("proc_guard");
    let owned_dir = dir.path().join("owned");
    let foreign_dir = dir.path().join("foreign");
    fs::create_dir_all(&owned_dir).unwrap();
    fs::create_dir_all(&foreign_dir).unwrap();

    let helper = test_helper_exe();
    let owned_mpv = owned_dir.join("mpv.exe");
    let foreign_mpv = foreign_dir.join("mpv.exe");
    fs::copy(helper, &owned_mpv).expect("copy helper as owned mpv.exe");
    fs::copy(helper, &foreign_mpv).expect("copy helper as foreign mpv.exe");

    let owned_child = ChildGuard::new(
        Command::new(&owned_mpv)
            .args(["sleep", "20000"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn owned fake mpv"),
    );
    let foreign_child = ChildGuard::new(
        Command::new(&foreign_mpv)
            .args(["sleep", "20000"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn foreign fake mpv"),
    );

    let owned_pid = owned_child.id();
    let foreign_pid = foreign_child.id();
    let guard = WindowsProcessGuard::new();
    assert!(!guard.path_case_sensitive());
    assert!(guard.is_pid_alive(owned_pid).unwrap());
    assert!(guard.is_pid_alive(foreign_pid).unwrap());

    // 枚举应同时看到两个测试 mpv.exe 且路径准确
    let candidates = guard.list_candidate_processes().unwrap();
    let found_owned = candidates
        .iter()
        .find(|p| p.pid == owned_pid)
        .expect("owned fake mpv must appear in candidates");
    let found_foreign = candidates
        .iter()
        .find(|p| p.pid == foreign_pid)
        .expect("foreign fake mpv must appear in candidates");
    assert!(found_owned.exe_path.is_some());
    assert!(found_foreign.exe_path.is_some());

    // 通用安全绳只应选中 owned_mpv，绝不能包含 foreign_mpv
    let expected_owned = fs::canonicalize(&owned_mpv).unwrap_or(owned_mpv.clone());
    let selected = filter_owned_mpv_pids(&candidates, &expected_owned, guard.path_case_sensitive());
    assert_eq!(selected, vec![owned_pid]);
    assert!(!selected.contains(&foreign_pid));

    // 只杀 owned_pid，验证其死亡且 foreign_pid 依然存活
    guard.force_kill_pid(owned_pid).unwrap();
    assert!(
        poll_until(Duration::from_secs(2), || {
            matches!(guard.is_pid_alive(owned_pid), Ok(false))
        }),
        "owned fake mpv should exit after force_kill_pid"
    );
    assert!(
        guard.is_pid_alive(foreign_pid).unwrap(),
        "foreign fake mpv must remain alive"
    );

    // 清理测试自拉的 foreign_pid
    guard.terminate_pid(foreign_pid).unwrap();
    assert!(
        poll_until(Duration::from_secs(2), || {
            matches!(guard.is_pid_alive(foreign_pid), Ok(false))
        }),
        "foreign fake mpv should exit after terminate_pid"
    );

    drop(owned_child);
    drop(foreign_child);
}

#[test]
fn process_guard_is_pid_alive_returns_false_for_exit_code_259() {
    let helper = test_helper_exe();
    // 助手以退出码 259 (STILL_ACTIVE) 退出，父进程继续持有 Child 句柄保持 PID 仍挂在内核进程表中
    let mut child = Command::new(helper)
        .args(["exit-code", "259"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn exit-259 helper");
    let pid = child.id();

    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait exit-259 helper") {
            break st;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(259));

    // 在 drop(child) 之前（PID 句柄仍在内核中且退出码恰为 STILL_ACTIVE），is_pid_alive 必须判 false
    let guard = WindowsProcessGuard::new();
    assert!(
        !guard
            .is_pid_alive(pid)
            .expect("is_pid_alive should succeed via SYNCHRONIZE"),
        "process exited with code 259 (STILL_ACTIVE) must not be reported alive"
    );

    drop(child);
}

// ============================================================================
// 8. 媒体暂停（仅测序列组装与注入回调，绝不真发系统按键）
// ============================================================================

#[test]
fn media_pause_assembles_extended_down_then_up_without_sending_real_key() {
    let seq = build_media_pause_sequence();
    assert_eq!(
        seq,
        [
            MediaKeyEvent {
                vk: VK_MEDIA_PLAY_PAUSE,
                scan: 0,
                flags: KEYEVENTF_EXTENDEDKEY,
                extra_info: 0,
            },
            MediaKeyEvent {
                vk: VK_MEDIA_PLAY_PAUSE,
                scan: 0,
                flags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
                extra_info: 0,
            },
        ]
    );

    let mut recorded = Vec::new();
    let report = pause_browser_media_with(|ev| recorded.push(ev));
    assert!(matches!(report, MediaPauseReport::SentUnconfirmed { .. }));
    let log = report.format_log(false);
    assert!(log.contains("无法确认"), "unexpected log: {log}");
    assert!(!WindowsMediaPause::new().is_idempotent());
    assert_eq!(recorded, seq);
}

// ============================================================================
// 9. mpv IPC 命名管道客户端（probe / send_command / 事件流 / 超时保半行 / EOF）
// ============================================================================

fn create_test_pipe_server(pipe_name: &str) -> OwnedHandle {
    let wide = to_wide_null(pipe_name);
    // SAFETY: 测试创建唯一测试专用命名管道服务端。
    let raw = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            8192,
            8192,
            0,
            null(),
        )
    };
    OwnedHandle::from_raw(raw).expect("create fake mpv pipe server")
}

fn accept_test_pipe_client(pipe: &OwnedHandle) {
    // SAFETY: `pipe` 是有效测试服务端管道句柄。
    let ok = unsafe { ConnectNamedPipe(pipe.as_raw(), null_mut()) };
    if ok == 0 {
        let err = last_error_code();
        // 客户端可能在 ConnectNamedPipe 前已连上（535）或探测后立即关闭（232）
        assert!(
            err == ERROR_PIPE_CONNECTED || err == ERROR_NO_DATA,
            "ConnectNamedPipe failed with {err}"
        );
    }
}

fn read_line_from_test_pipe(pipe: &OwnedHandle, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let mut avail: DWORD = 0;
        // SAFETY: `pipe` 是已连接的测试服务端句柄。
        let ok = unsafe {
            PeekNamedPipe(
                pipe.as_raw(),
                null_mut(),
                0,
                null_mut(),
                &mut avail,
                null_mut(),
            )
        };
        if ok == 0 {
            break;
        }
        if avail > 0 {
            let to_read = (avail as usize).min(chunk.len()) as DWORD;
            let mut n: DWORD = 0;
            // SAFETY: `to_read <= chunk.len()` 且已确认可读。
            let r = unsafe {
                ReadFile(
                    pipe.as_raw(),
                    chunk.as_mut_ptr().cast::<c_void>(),
                    to_read,
                    &mut n,
                    null_mut(),
                )
            };
            if r == 0 || n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n as usize]);
            if buf.contains(&b'\n') {
                break;
            }
        } else if Instant::now() >= deadline {
            break;
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn mpv_ipc_probe_send_command_events_timeout_half_line_and_eof() {
    let pipe = unique_pipe_name("mpv_ipc");
    let ipc = WindowsMpvIpc::with_pipe(&pipe).with_event_read_timeout(Duration::from_millis(150));

    // 1) 管道不存在时：probe 返 Ok(false)，send/connect 返 Err
    assert!(!ipc.probe_endpoint(Duration::from_millis(100)).unwrap());
    assert!(ipc
        .send_command(&MpvCommand::quit(), Duration::from_millis(100))
        .is_err());
    assert!(ipc.connect_events(Duration::from_millis(100)).is_err());

    // 2) probe 存在 + send_command 服务端真正收到 JSON 行
    let pipe_srv_probe = create_test_pipe_server(&pipe);
    let pipe_name_c = pipe.clone();
    let server = thread::spawn(move || {
        // 连接 #1：probe_endpoint
        accept_test_pipe_client(&pipe_srv_probe);
        // 等待客户端探测关闭即可断开
        thread::sleep(Duration::from_millis(30));
        // SAFETY: 断开测试管道。
        unsafe {
            DisconnectNamedPipe(pipe_srv_probe.as_raw());
        }
        drop(pipe_srv_probe);

        // 连接 #2：send_command
        let srv_cmd = create_test_pipe_server(&pipe_name_c);
        accept_test_pipe_client(&srv_cmd);
        let received_cmd = read_line_from_test_pipe(&srv_cmd, Duration::from_secs(2));
        // SAFETY: 断开测试管道。
        unsafe {
            DisconnectNamedPipe(srv_cmd.as_raw());
        }
        drop(srv_cmd);

        // 连接 #3：connect_events 长连接（整行 → 静默触发超时 → 半行+停顿+后半行 → 关闭触发 EOF）
        let srv_ev = create_test_pipe_server(&pipe_name_c);
        accept_test_pipe_client(&srv_ev);
        let sub_cmd = read_line_from_test_pipe(&srv_ev, Duration::from_secs(2));

        write_all_handle(
            &srv_ev,
            b"{\"event\":\"property-change\",\"id\":2,\"data\":false}\n",
        )
        .unwrap();

        // 停顿 280ms（大于 150ms 读超时），确保客户端收到 Timeout
        thread::sleep(Duration::from_millis(280));

        // 发半行再停顿 260ms，触发客户端 Timeout 但不丢半行，再发后半行
        write_all_handle(&srv_ev, b"{\"event\":\"end-").unwrap();
        thread::sleep(Duration::from_millis(260));
        write_all_handle(&srv_ev, b"file\",\"reason\":\"eof\"}\n").unwrap();

        // 等待片刻确保对端读取完毕后关闭连接触发 EOF
        thread::sleep(Duration::from_millis(100));
        // SAFETY: 断开并关闭服务端管道以向客户端发送 EOF。
        unsafe {
            DisconnectNamedPipe(srv_ev.as_raw());
        }
        drop(srv_ev);

        (received_cmd, sub_cmd)
    });

    assert!(ipc.probe_endpoint(Duration::from_secs(1)).unwrap());

    // 连接 #2：短连接发送命令（重试等待服务端创建下一个管道实例）
    assert!(poll_until(Duration::from_secs(2), || {
        ipc.send_command(
            &MpvCommand::observe_property(2, "eof-reached"),
            Duration::from_millis(200),
        )
        .is_ok()
    }));

    // 连接 #3：事件长连接
    let mut stream = loop {
        match ipc.connect_events(Duration::from_millis(200)) {
            Ok(s) => break s,
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    };
    stream
        .send_command(&MpvCommand::observe_property(2, "eof-reached"))
        .unwrap();

    // 收到第一条完整事件
    let ev1 = stream.read_event().unwrap();
    match ev1 {
        MpvEventRead::Event(v) => {
            assert_eq!(v["event"], "property-change");
            assert_eq!(v["id"], 2);
        }
        other => panic!("expected Event, got {other:?}"),
    }

    // 静默期内应在 <= 500ms 返回 Timeout
    let t_to = Instant::now();
    let to = stream.read_event().unwrap();
    let to_elapsed = t_to.elapsed();
    assert_eq!(to, MpvEventRead::Timeout);
    assert!(
        to_elapsed <= Duration::from_millis(500),
        "read_event timeout exceeded 500ms contract: {to_elapsed:?}"
    );

    // 跨超时的半行必须拼完整，随后对端关闭返回 Eof
    let mut saw_timeout_during_half_line = false;
    let mut saw_eof_event = false;
    let mut saw_pipe_eof = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match stream.read_event().unwrap() {
            MpvEventRead::Timeout => {
                saw_timeout_during_half_line = true;
            }
            MpvEventRead::Event(v) => {
                assert_eq!(v["event"], "end-file");
                assert_eq!(v["reason"], "eof");
                saw_eof_event = true;
            }
            MpvEventRead::Eof => {
                saw_pipe_eof = true;
                break;
            }
        }
    }
    assert!(
        saw_timeout_during_half_line,
        "expected Timeout while half-line paused"
    );
    assert!(saw_eof_event, "half-line event must not be lost");
    assert!(saw_pipe_eof, "server disconnect must map to Eof");

    let (received_cmd, sub_cmd) = server.join().unwrap();
    assert_eq!(
        received_cmd.trim(),
        r#"{"command":["observe_property",2,"eof-reached"]}"#
    );
    assert_eq!(
        sub_cmd.trim(),
        r#"{"command":["observe_property",2,"eof-reached"]}"#
    );
}

// ============================================================================
// 10. 配置目录、凭据存储与依赖检查（便携布局优先级 + 不读 .env 内容 + 超时版本探测）
// ============================================================================

#[test]
fn config_dir_credential_store_and_dep_checker_portable_layout() {
    let dir = TempDirGuard::new("deps");
    let exe_dir = dir.path().join("app");
    let portable_dir = exe_dir.join("mpv-portable");
    let portable_cfg = portable_dir.join("portable_config");
    let path_bin = dir.path().join("path_bin");
    let appdata = dir.path().join("appdata");

    fs::create_dir_all(&portable_cfg).unwrap();
    fs::create_dir_all(&path_bin).unwrap();
    fs::create_dir_all(&appdata).unwrap();

    // 1) config_dir_with：APPDATA 优先，缺失回退 exe_dir
    assert_eq!(
        config_dir_with(Some(appdata.as_os_str()), Some(&exe_dir)),
        appdata.join("BiliYTPlayer")
    );
    assert_eq!(
        config_dir_with(None, Some(&exe_dir)),
        exe_dir.join("BiliYTPlayer")
    );
    assert_eq!(
        config_dir_with(Some(OsStr::new("")), Some(&exe_dir)),
        exe_dir.join("BiliYTPlayer")
    );

    // 2) credential_store_with：隔离写入并读取，且绝不触碰真实 APPDATA
    let store = credential_store_with(None, None, Some(appdata.as_os_str()), Some(&exe_dir));
    assert_eq!(store.path(), appdata.join("BiliYTPlayer").join(".env"));
    assert!(store.load_sessdata().unwrap().is_empty());
    store
        .save_sessdata(&Sessdata::new("SUPER_SECRET_SENTINEL_999"))
        .unwrap();
    assert_eq!(
        store.load_sessdata().unwrap().expose(),
        "SUPER_SECRET_SENTINEL_999"
    );

    // 3) 摆便携布局并测发现优先级（mpv-portable > exe 同级 > PATH；bili-ipc.lua exe 同级优先）
    let helper = test_helper_exe();
    let portable_mpv = portable_dir.join("mpv.exe");
    let sibling_mpv = exe_dir.join("mpv.exe");
    let path_mpv = path_bin.join("mpv.exe");
    fs::copy(helper, &portable_mpv).unwrap();
    fs::copy(helper, &sibling_mpv).unwrap();
    fs::copy(helper, &path_mpv).unwrap();

    let portable_ytdlp = portable_dir.join("yt-dlp.exe");
    let path_ytdlp = path_bin.join("yt-dlp.exe");
    fs::copy(helper, &portable_ytdlp).unwrap();
    fs::copy(helper, &path_ytdlp).unwrap();

    // JS 运行时：yt-dlp 同目录的 qjs.exe 应优先于 PATH 里的 deno.exe
    let ytdlp_qjs = portable_dir.join("qjs.exe");
    let path_deno = path_bin.join("deno.exe");
    fs::write(&ytdlp_qjs, b"").unwrap();
    fs::write(&path_deno, b"").unwrap();

    // mpv.conf + exe 同级 bili-ipc.lua（红线 5）
    fs::write(portable_cfg.join("mpv.conf"), b"# test\n").unwrap();
    let sibling_lua = exe_dir.join("bili-ipc.lua");
    let cfg_scripts = portable_cfg.join("scripts");
    fs::create_dir_all(&cfg_scripts).unwrap();
    fs::write(&sibling_lua, b"-- sibling\n").unwrap();
    fs::write(cfg_scripts.join("bili-ipc.lua"), b"-- cfg\n").unwrap();

    let checker = WindowsDepChecker::with_dirs(
        Some(exe_dir.clone()),
        Some(appdata.as_os_str().to_os_string()),
        Some(path_bin.as_os_str().to_os_string()),
    );
    let report = checker.check(&DepCheckRequest::default()).unwrap();
    assert!(report.all_required_ok());

    let find = |id: &str| {
        report
            .items
            .iter()
            .find(|i| i.id == id)
            .unwrap_or_else(|| panic!("missing dep item {id}"))
    };
    assert!(find("mpv")
        .detail
        .contains(&portable_mpv.display().to_string()));
    assert!(find("mpv").detail.contains("fake-tool 9.9.9-test"));
    assert!(find("yt-dlp")
        .detail
        .contains(&portable_ytdlp.display().to_string()));
    assert!(find("js-runtime")
        .detail
        .contains(&ytdlp_qjs.display().to_string()));
    assert!(find("bili-ipc-lua")
        .detail
        .contains(&sibling_lua.display().to_string()));
    assert!(find("env").ok);

    // 严禁读取/泄露 .env 凭据内容
    for item in &report.items {
        assert!(!item.detail.contains("SUPER_SECRET_SENTINEL_999"));
        if let Some(rem) = &item.remediation {
            assert!(!rem.contains("SUPER_SECRET_SENTINEL_999"));
        }
    }

    // 4) 删掉便携版 mpv 后回落到 exe 同级，再删回落到 PATH
    fs::remove_file(&portable_mpv).unwrap();
    let report2 = checker
        .clone()
        .with_version_probe(false)
        .check(&DepCheckRequest::default())
        .unwrap();
    assert!(report2
        .items
        .iter()
        .find(|i| i.id == "mpv")
        .unwrap()
        .detail
        .contains(&sibling_mpv.display().to_string()));

    fs::remove_file(&sibling_mpv).unwrap();
    let report3 = checker
        .clone()
        .with_version_probe(false)
        .check(&DepCheckRequest::default())
        .unwrap();
    assert!(report3
        .items
        .iter()
        .find(|i| i.id == "mpv")
        .unwrap()
        .detail
        .contains(&path_mpv.display().to_string()));

    // 5) 全缺失时返回清晰的 ok=false 与 remediation 提示，且不报错
    let empty_dir = dir.path().join("empty_app");
    fs::create_dir_all(&empty_dir).unwrap();
    let empty_checker = WindowsDepChecker::with_dirs(Some(empty_dir), None, None);
    let empty_report = empty_checker.check(&DepCheckRequest::default()).unwrap();
    assert!(!empty_report.all_required_ok());
    assert_eq!(empty_report.missing_required().len(), 4);
    for missing in empty_report.missing_required() {
        assert!(missing.remediation.is_some());
    }

    // 6) 版本探测遇损坏/不可执行文件或挂死子进程时，超时/失败不得把已找到的依赖判失败
    let fake_bad_exe = dir.path().join("not-a-real-pe.exe");
    fs::write(&fake_bad_exe, b"not an executable").unwrap();
    let ver_note = probe_version_with_timeout(&fake_bad_exe, Duration::from_millis(200));
    assert!(
        ver_note.contains("跳过") || ver_note.contains("超时"),
        "unexpected probe note: {ver_note}"
    );
    let slow_tool = dir.path().join("slow_tool.exe");
    fs::copy(helper, &slow_tool).unwrap();
    let t_slow = Instant::now();
    let slow_note = probe_version_with_timeout(&slow_tool, Duration::from_millis(150));
    assert!(
        t_slow.elapsed() < Duration::from_secs(2),
        "slow version probe blocked too long: {:?}",
        t_slow.elapsed()
    );
    assert!(
        slow_note.contains("超时"),
        "expected timeout note for slow_tool, got: {slow_note}"
    );
    let report_bad_ver = empty_checker
        .with_version_timeout(Duration::from_millis(150))
        .check(&DepCheckRequest {
            mpv_path: Some(slow_tool),
            ..DepCheckRequest::default()
        })
        .unwrap();
    let mpv_item = report_bad_ver.items.iter().find(|i| i.id == "mpv").unwrap();
    assert!(
        mpv_item.ok,
        "version probe timeout must never mark an existing executable as missing"
    );
}
