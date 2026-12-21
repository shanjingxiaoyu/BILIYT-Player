//! 契约对象安全、.env 凭据存储、通用代理归并、路径安全绳、IPC 骨架与热唤起编解码测试。

use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biliyt_core::link::ProtocolLaunch;
use biliyt_core::proxy::ProxyKind;
use biliyt_platform::{
    acquire_or_forward_activation, decode_activation_message, decode_mpv_event_line,
    encode_activation_message, encode_mpv_command, filter_owned_mpv_pids, normalize_exe_path,
    parse_sessdata_from_dotenv, paths_match_executable, read_activation_message, resolve_env_path,
    resolve_ipc_path, resolve_proxy_with, temp_env_path, ActivationMessage, ClipboardCapability,
    ClipboardWatch, ClipboardWatcher, CredentialStore, DepCheckItem, DepCheckRequest, DepChecker,
    DepsReport, DotEnvCredentialStore, HardwareProbe, HardwareProbeReport, MediaPause,
    MediaPauseReport, MpvCommand, MpvEventRead, MpvEventStream, MpvIpc, MpvJsonLineConn,
    PlatformError, PlatformResult, ProcessGuard, ProcessInfo, ProtocolRegistrar,
    ProtocolRegistrationStatus, ProxySource, Sessdata, SingleInstance, SingleInstanceOutcome,
    StartupAction, SystemProxy, WorkerHandle, ACTIVATION_MAX_BYTES, MPV_IPC_MAX_LINE_BYTES,
};
use serde_json::{json, Value};

fn unique_temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "biliyt_platform_{tag}_{}_{}_{}",
        std::process::id(),
        nanos,
        seq
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

// ============================================================================
// 测试 14：十个 trait 均可装入 Box<dyn ...> 与 Arc<dyn ...> 的编译期证明
// ============================================================================

struct DummyBackend;

impl ClipboardWatcher for DummyBackend {
    fn capability(&self) -> ClipboardCapability {
        ClipboardCapability::UnsupportedBackground {
            reason: "dummy".to_string(),
        }
    }
    fn read_text(&self) -> PlatformResult<String> {
        Ok(String::new())
    }
    fn start_watch(&self, _poll_interval: Duration) -> PlatformResult<ClipboardWatch> {
        Err(PlatformError::Unsupported("dummy".to_string()))
    }
}

impl SystemProxy for DummyBackend {
    fn raw_system_proxy(&self) -> PlatformResult<Option<String>> {
        Ok(None)
    }
}

impl HardwareProbe for DummyBackend {
    fn probe(&self, _force_fallback: bool) -> PlatformResult<HardwareProbeReport> {
        Ok(HardwareProbeReport::fallback("dummy"))
    }
}

impl ProtocolRegistrar for DummyBackend {
    fn ensure_registered(
        &self,
        _exe_path: &Path,
        _force: bool,
    ) -> PlatformResult<ProtocolRegistrationStatus> {
        Ok(ProtocolRegistrationStatus::AlreadyCurrent)
    }
    fn unregister(&self) -> PlatformResult<bool> {
        Ok(false)
    }
}

impl SingleInstance for DummyBackend {
    fn acquire(&self) -> PlatformResult<SingleInstanceOutcome> {
        Ok(SingleInstanceOutcome::AlreadyRunning)
    }
    fn forward_activation(&self, _msg: &ActivationMessage) -> PlatformResult<()> {
        Ok(())
    }
}

impl ProcessGuard for DummyBackend {
    fn path_case_sensitive(&self) -> bool {
        true
    }
    fn list_candidate_processes(&self) -> PlatformResult<Vec<ProcessInfo>> {
        Ok(Vec::new())
    }
    fn terminate_pid(&self, _pid: u32) -> PlatformResult<()> {
        Ok(())
    }
    fn force_kill_pid(&self, _pid: u32) -> PlatformResult<()> {
        Ok(())
    }
    fn is_pid_alive(&self, _pid: u32) -> PlatformResult<bool> {
        Ok(false)
    }
}

impl MediaPause for DummyBackend {
    fn pause_browser_media(&self) -> MediaPauseReport {
        MediaPauseReport::NoBrowserSession
    }
}

impl CredentialStore for DummyBackend {
    fn load_sessdata(&self) -> PlatformResult<Sessdata> {
        Ok(Sessdata::empty())
    }
    fn save_sessdata(&self, _sessdata: &Sessdata) -> PlatformResult<()> {
        Ok(())
    }
}

impl MpvIpc for DummyBackend {
    fn endpoint(&self) -> &str {
        "dummy-ipc"
    }
    fn probe_endpoint(&self, _timeout: Duration) -> PlatformResult<bool> {
        Ok(false)
    }
    fn send_command(&self, _cmd: &MpvCommand, _timeout: Duration) -> PlatformResult<()> {
        Ok(())
    }
    fn connect_events(&self, _timeout: Duration) -> PlatformResult<Box<dyn MpvEventStream>> {
        Err(PlatformError::Unsupported("dummy".to_string()))
    }
}

impl DepChecker for DummyBackend {
    fn check(&self, _req: &DepCheckRequest) -> PlatformResult<DepsReport> {
        Ok(DepsReport {
            items: vec![DepCheckItem {
                id: "mpv".to_string(),
                label: "mpv".to_string(),
                ok: true,
                detail: "ok".to_string(),
                required: true,
                remediation: None,
            }],
        })
    }
}

#[test]
fn all_ten_traits_are_object_safe_send_and_sync() {
    fn assert_send_sync<T: Send + Sync + ?Sized>() {}

    let _t1: Box<dyn ClipboardWatcher> = Box::new(DummyBackend);
    let _t2: Box<dyn SystemProxy> = Box::new(DummyBackend);
    let _t3: Box<dyn HardwareProbe> = Box::new(DummyBackend);
    let _t4: Box<dyn ProtocolRegistrar> = Box::new(DummyBackend);
    let _t5: Box<dyn SingleInstance> = Box::new(DummyBackend);
    let _t6: Box<dyn ProcessGuard> = Box::new(DummyBackend);
    let _t7: Box<dyn MediaPause> = Box::new(DummyBackend);
    let _t8: Box<dyn CredentialStore> = Box::new(DummyBackend);
    let _t9: Box<dyn MpvIpc> = Box::new(DummyBackend);
    let _t10: Box<dyn DepChecker> = Box::new(DummyBackend);

    let _a1: Arc<dyn ClipboardWatcher> = Arc::new(DummyBackend);
    let _a2: Arc<dyn SystemProxy> = Arc::new(DummyBackend);
    let _a3: Arc<dyn HardwareProbe> = Arc::new(DummyBackend);
    let _a4: Arc<dyn ProtocolRegistrar> = Arc::new(DummyBackend);
    let _a5: Arc<dyn SingleInstance> = Arc::new(DummyBackend);
    let _a6: Arc<dyn ProcessGuard> = Arc::new(DummyBackend);
    let _a7: Arc<dyn MediaPause> = Arc::new(DummyBackend);
    let _a8: Arc<dyn CredentialStore> = Arc::new(DummyBackend);
    let _a9: Arc<dyn MpvIpc> = Arc::new(DummyBackend);
    let _a10: Arc<dyn DepChecker> = Arc::new(DummyBackend);

    assert_send_sync::<dyn ClipboardWatcher>();
    assert_send_sync::<dyn SystemProxy>();
    assert_send_sync::<dyn HardwareProbe>();
    assert_send_sync::<dyn ProtocolRegistrar>();
    assert_send_sync::<dyn SingleInstance>();
    assert_send_sync::<dyn ProcessGuard>();
    assert_send_sync::<dyn MediaPause>();
    assert_send_sync::<dyn CredentialStore>();
    assert_send_sync::<dyn MpvIpc>();
    assert_send_sync::<dyn DepChecker>();

    assert!(_t10
        .check(&DepCheckRequest::default())
        .unwrap()
        .all_required_ok());
    assert!(_t3.probe(true).unwrap().display_is_fallback);
}

// ============================================================================
// 测试 10：热唤起消息编解码与转发不碰剪贴板
// ============================================================================

#[test]
fn activation_codec_roundtrip_and_strict_validation() {
    // 1) 无标志：编码不含 page_paused 键，与旧格式逐字一致
    let open = ActivationMessage::OpenUrl {
        url: "https://www.bilibili.com/video/BV1xx411c7mD?p=2".to_string(),
        page_paused: false,
    };
    let encoded_open = encode_activation_message(&open).expect("encode open_url");
    assert!(encoded_open.ends_with('\n'));
    assert!(!encoded_open.contains("page_paused"));
    assert_eq!(decode_activation_message(&encoded_open).unwrap(), open);

    // 2) 带标志：编码含 "page_paused":true，往返保留
    let open_paused = ActivationMessage::OpenUrl {
        url: "https://www.bilibili.com/video/BV1xx411c7mD?p=2".to_string(),
        page_paused: true,
    };
    let encoded_paused = encode_activation_message(&open_paused).expect("encode open_url paused");
    assert!(encoded_paused.contains(r#""page_paused":true"#));
    assert_eq!(
        decode_activation_message(&encoded_paused).unwrap(),
        open_paused
    );

    // 3) 旧格式原文兼容（缺字段 -> false）
    let legacy_wire =
        r#"{"v":1,"type":"open_url","url":"https://www.bilibili.com/video/BV1xx411c7mD?p=2"}"#;
    assert_eq!(decode_activation_message(legacy_wire).unwrap(), open);

    // 4) page_paused 乱写或显式 false -> 链接照收、标志按 false 处理
    for bad_flag in [r#"false"#, r#""true""#, r#"1"#, r#"null"#] {
        let raw = format!(
            r#"{{"v":1,"type":"open_url","url":"https://www.bilibili.com/video/BV1xx411c7mD?p=2","page_paused":{bad_flag}}}"#
        );
        assert_eq!(
            decode_activation_message(&raw).unwrap(),
            open,
            "bad page_paused={bad_flag} must fall back to false without rejecting link"
        );
    }

    let show = ActivationMessage::ShowWindow;
    let encoded_show = encode_activation_message(&show).expect("encode show_window");
    assert_eq!(decode_activation_message(&encoded_show).unwrap(), show);
    assert_eq!(
        decode_activation_message(r#"{"v":1,"type":"show_window","page_paused":true}"#).unwrap(),
        show
    );

    // 解码侧严格拒绝 file://、javascript:、biliyt://、空主机段（含 ?/#）、空白字符、内嵌换行
    for bad_url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "biliyt://open?url=https://example.com",
        "ftp://example.com/a.mp4",
        "http://",
        "http://?x=1",
        "https://#frag",
        "https:///no-host",
        "https://example.com/a b",
        "https://example.com/\tfoo",
        "https://example.com/a\nb",
    ] {
        let raw = json!({"v": 1, "type": "open_url", "url": bad_url}).to_string();
        assert!(
            matches!(
                decode_activation_message(&raw),
                Err(PlatformError::InvalidData(_))
            ),
            "should reject {bad_url}"
        );
    }

    // 拒绝错误版本、未知类型、畸形 JSON、超大帧
    assert!(decode_activation_message(r#"{"v":2,"type":"show_window"}"#).is_err());
    assert!(decode_activation_message(r#"{"v":"1","type":"show_window"}"#).is_err());
    assert!(decode_activation_message(r#"{"v":1,"type":"exec","cmd":"id"}"#).is_err());
    assert!(decode_activation_message("not-json").is_err());

    let huge_url = format!("https://example.com/{}", "a".repeat(ACTIVATION_MAX_BYTES));
    let huge_raw = format!(r#"{{"v":1,"type":"open_url","url":"{huge_url}"}}"#);
    assert!(decode_activation_message(&huge_raw).is_err());

    // 流式读取带上限防御：超长无换行负载直接报 InvalidData
    let mut oversized_stream = Cursor::new(vec![b'x'; ACTIVATION_MAX_BYTES + 128]);
    assert!(matches!(
        read_activation_message(&mut oversized_stream),
        Err(PlatformError::InvalidData(_))
    ));
}

struct PanickingClipboard;

impl ClipboardWatcher for PanickingClipboard {
    fn capability(&self) -> ClipboardCapability {
        panic!("热唤起路径严禁触碰剪贴板 capability");
    }
    fn read_text(&self) -> PlatformResult<String> {
        panic!("热唤起路径严禁触碰剪贴板 read_text");
    }
    fn start_watch(&self, _poll_interval: Duration) -> PlatformResult<ClipboardWatch> {
        panic!("热唤起路径严禁触碰剪贴板 start_watch");
    }
}

struct RecordingSingleInstance {
    already_running: bool,
    forwarded: Mutex<Vec<ActivationMessage>>,
}

impl SingleInstance for RecordingSingleInstance {
    fn acquire(&self) -> PlatformResult<SingleInstanceOutcome> {
        if self.already_running {
            Ok(SingleInstanceOutcome::AlreadyRunning)
        } else {
            let (_tx, rx) = mpsc::channel();
            Ok(SingleInstanceOutcome::Primary(
                biliyt_platform::SingleInstanceListener {
                    receiver: rx,
                    handle: WorkerHandle::inert(),
                },
            ))
        }
    }

    fn forward_activation(&self, msg: &ActivationMessage) -> PlatformResult<()> {
        // 模拟真实 IPC 往返编解码，确认载荷合法
        let wire = encode_activation_message(msg)?;
        let decoded = decode_activation_message(&wire)?;
        self.forwarded.lock().unwrap().push(decoded);
        Ok(())
    }
}

#[test]
fn hot_activation_forwards_via_single_instance_and_never_touches_clipboard() {
    // 构造一个一旦被触碰就 panic 的剪贴板实现，证明转发函数根本不接收/不接触剪贴板
    let _forbidden_clipboard: Box<dyn ClipboardWatcher> = Box::new(PanickingClipboard);
    let instance = RecordingSingleInstance {
        already_running: true,
        forwarded: Mutex::new(Vec::new()),
    };

    let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    let launch_paused = ProtocolLaunch {
        url: url.to_string(),
        page_paused: true,
    };
    let action = acquire_or_forward_activation(&instance, Some(&launch_paused)).unwrap();
    assert!(matches!(
        action,
        StartupAction::Forwarded(ActivationMessage::OpenUrl {
            url: ref u,
            page_paused: true
        }) if u == url
    ));

    let show_action = acquire_or_forward_activation(&instance, None).unwrap();
    assert!(matches!(
        show_action,
        StartupAction::Forwarded(ActivationMessage::ShowWindow)
    ));

    let forwarded = instance.forwarded.lock().unwrap();
    assert_eq!(
        forwarded.as_slice(),
        &[
            ActivationMessage::OpenUrl {
                url: url.to_string(),
                page_paused: true,
            },
            ActivationMessage::ShowWindow,
        ]
    );

    // 非法 URL 在转发前即被拒绝，且不会发往主实例
    let bad_launch = ProtocolLaunch {
        url: "file:///tmp/x".to_string(),
        page_paused: true,
    };
    assert!(acquire_or_forward_activation(&instance, Some(&bad_launch)).is_err());
    assert_eq!(forwarded.len(), 2);

    // 成为主实例时，initial_url 同样原样保留 page_paused 标志
    let primary_instance = RecordingSingleInstance {
        already_running: false,
        forwarded: Mutex::new(Vec::new()),
    };
    match acquire_or_forward_activation(&primary_instance, Some(&launch_paused)).unwrap() {
        StartupAction::Primary {
            listener,
            initial_url,
        } => {
            assert_eq!(initial_url, Some(launch_paused));
            listener.stop();
        }
        other => panic!("expected Primary, got {other:?}"),
    }
}

// ============================================================================
// 测试 11：.env 凭据存储、0600 权限收紧、原子写与 Sessdata 遮蔽
// ============================================================================

#[test]
fn sessdata_debug_and_display_redact_secret() {
    let secret = Sessdata::new("  FAKE_SESSDATA_VALUE_001  ");
    assert_eq!(secret.expose(), "FAKE_SESSDATA_VALUE_001");
    assert_eq!(format!("{secret:?}"), "Sessdata(<redacted>)");
    assert_eq!(format!("{secret}"), "<redacted>");
    assert!(!format!("{secret:?}").contains("FAKE_SESSDATA"));
    assert!(!format!("{secret}").contains("FAKE_SESSDATA"));

    let empty = Sessdata::empty();
    assert!(empty.is_empty());
    assert_eq!(format!("{empty:?}"), "Sessdata(<empty>)");
    assert_eq!(format!("{empty}"), "<empty>");
}

#[test]
fn dotenv_parsing_missing_file_atomic_write_and_path_resolution() {
    // BOM、注释、空行、export、成对引号
    let sample = "\u{feff}\n# 注释\n\n  export SESSDATA = \"FAKE_QUOTED_TOKEN\"  \n";
    assert_eq!(
        parse_sessdata_from_dotenv(sample).expose(),
        "FAKE_QUOTED_TOKEN"
    );

    let single_quoted = "OTHER=1\nSESSDATA='FAKE_SINGLE_TOKEN'\n";
    assert_eq!(
        parse_sessdata_from_dotenv(single_quoted).expose(),
        "FAKE_SINGLE_TOKEN"
    );

    // 路径解析优先级：显式 > BILIYT_ENV_PATH > 平台配置目录 > .env
    let cfg_dir = Path::new("/tmp/biliyt-cfg");
    assert_eq!(
        resolve_env_path(
            Some(Path::new("/explicit/.env")),
            Some(std::ffi::OsStr::new("/from-env/.env")),
            Some(cfg_dir)
        ),
        PathBuf::from("/explicit/.env")
    );
    assert_eq!(
        resolve_env_path(
            None,
            Some(std::ffi::OsStr::new("/from-env/.env")),
            Some(cfg_dir)
        ),
        PathBuf::from("/from-env/.env")
    );
    assert_eq!(
        resolve_env_path(None, None, Some(cfg_dir)),
        PathBuf::from("/tmp/biliyt-cfg/.env")
    );
    assert_eq!(resolve_env_path(None, None, None), PathBuf::from(".env"));

    assert_eq!(
        resolve_ipc_path(Some(" /explicit.sock "), Some("/env.sock"), "/default.sock"),
        "/explicit.sock"
    );
    assert_eq!(
        resolve_ipc_path(None, Some(" /env.sock "), "/default.sock"),
        "/env.sock"
    );
    assert_eq!(
        resolve_ipc_path(None, Some("   "), "/default.sock"),
        "/default.sock"
    );

    // 缺失文件返回空凭据而非报错
    let dir = unique_temp_dir("dotenv");
    let env_file = dir.join("nested").join(".env");
    let store = DotEnvCredentialStore::new(env_file.clone());
    assert!(store.load_sessdata().unwrap().is_empty());

    // 新建写入原子落盘且不残留临时文件
    let token = Sessdata::new("FAKE_TOKEN_ALPHA");
    store.save_sessdata(&token).unwrap();
    assert_eq!(store.load_sessdata().unwrap().expose(), "FAKE_TOKEN_ALPHA");
    assert!(!temp_env_path(&env_file).exists());

    // 含换行、回车或控制字符的 SESSDATA 必须返回 InvalidData 且不得改写已有 .env
    for bad in [
        "FAKE_TOKEN\nINJECT=1",
        "FAKE_TOKEN\rINJECT=1",
        "FAKE_TOKEN\n",
        "FAKE_TOKEN\0NUL",
    ] {
        let bad_token = Sessdata::new(bad);
        assert!(
            matches!(
                store.save_sessdata(&bad_token),
                Err(PlatformError::InvalidData(_))
            ),
            "must reject control-char sessdata: {bad:?}"
        );
    }
    assert_eq!(
        store.load_sessdata().unwrap().expose(),
        "FAKE_TOKEN_ALPHA",
        "rejected writes must not corrupt existing .env"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(&env_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "new .env file must have mode 0600");

        // 临时文件预先存在且权限宽松 (0644)：写入时必须显式收紧为 0600
        let tmp = temp_env_path(&env_file);
        fs::write(&tmp, "STALE").unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&tmp).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let token2 = Sessdata::new("FAKE_TOKEN_BETA");
        store.save_sessdata(&token2).unwrap();
        assert!(!tmp.exists(), "temp file must be renamed away");
        assert_eq!(store.load_sessdata().unwrap().expose(), "FAKE_TOKEN_BETA");
        let mode2 = fs::metadata(&env_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode2, 0o600,
            "pre-existing permissive temp file must be tightened to 0600"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 测试 12：代理通用逻辑（环境变量优先、PAC 告警、SOCKS 探测 HTTP 端口）
// ============================================================================

struct FixedSystemProxy(Option<String>);

impl SystemProxy for FixedSystemProxy {
    fn raw_system_proxy(&self) -> PlatformResult<Option<String>> {
        Ok(self.0.clone())
    }
}

#[test]
fn generic_proxy_env_overrides_system_pac_warns_and_socks_probes_http() {
    // 1. 环境变量压过系统代理
    let sys = FixedSystemProxy(Some("127.0.0.1:9999".to_string()));
    let env_map: HashMap<&str, &str> = [("HTTPS_PROXY", "http://127.0.0.1:7890")].into();
    let resolved = resolve_proxy_with(
        &sys,
        |k| env_map.get(k).map(|v| (*v).to_string()),
        |_h, _p| panic!("HTTP proxy must not probe ports"),
    );
    assert_eq!(resolved.source, ProxySource::Env);
    assert_eq!(resolved.kind, Some(ProxyKind::Http));
    assert_eq!(resolved.mpv_proxy.as_deref(), Some("http://127.0.0.1:7890"));
    assert_eq!(
        resolved.ytdlp_proxy.as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert!(resolved.warnings.is_empty());

    // 2. 系统代理无 scheme 自动补 http://
    let sys_bare = FixedSystemProxy(Some("127.0.0.1:52459".to_string()));
    let resolved_bare = resolve_proxy_with(&sys_bare, |_| None, |_, _| false);
    assert_eq!(resolved_bare.source, ProxySource::System);
    assert_eq!(
        resolved_bare.mpv_proxy.as_deref(),
        Some("http://127.0.0.1:52459")
    );
    assert_eq!(
        resolved_bare.ytdlp_proxy.as_deref(),
        Some("http://127.0.0.1:52459")
    );

    // 3. PAC 必须给明确警告，不静默装直连
    let sys_pac = FixedSystemProxy(Some("http://127.0.0.1:8080/proxy.pac".to_string()));
    let resolved_pac = resolve_proxy_with(&sys_pac, |_| None, |_, _| false);
    assert_eq!(resolved_pac.source, ProxySource::System);
    assert_eq!(resolved_pac.kind, Some(ProxyKind::Pac));
    assert_eq!(resolved_pac.mpv_proxy, None);
    assert_eq!(resolved_pac.ytdlp_proxy, None);
    assert!(
        resolved_pac.warnings.iter().any(|w| w.contains("PAC")),
        "PAC proxy must produce a warning for GUI"
    );

    // 4. SOCKS 探到同机 HTTP 端口时 mpv 走 HTTP，yt-dlp 保留 SOCKS
    let sys_socks = FixedSystemProxy(Some("socks5://127.0.0.1:10808".to_string()));
    let mut probed_ports = Vec::new();
    let resolved_socks = resolve_proxy_with(
        &sys_socks,
        |_| None,
        |host, port| {
            assert_eq!(host, "127.0.0.1");
            probed_ports.push(port);
            port == 10809
        },
    );
    assert_eq!(resolved_socks.source, ProxySource::System);
    assert_eq!(resolved_socks.kind, Some(ProxyKind::Socks));
    assert_eq!(
        resolved_socks.mpv_proxy.as_deref(),
        Some("http://127.0.0.1:10809/")
    );
    assert_eq!(
        resolved_socks.ytdlp_proxy.as_deref(),
        Some("socks5://127.0.0.1:10808")
    );
    assert_eq!(probed_ports, vec![7890, 10809]);
    assert!(resolved_socks.warnings.is_empty());

    // 5. SOCKS 未探到 HTTP 端口时给告警
    let resolved_socks_no_http = resolve_proxy_with(&sys_socks, |_| None, |_, _| false);
    assert_eq!(resolved_socks_no_http.mpv_proxy, None);
    assert_eq!(
        resolved_socks_no_http.ytdlp_proxy.as_deref(),
        Some("socks5://127.0.0.1:10808")
    );
    assert!(
        resolved_socks_no_http
            .warnings
            .iter()
            .any(|w| w.contains("SOCKS")),
        "SOCKS without HTTP fallback must warn GUI"
    );
}

// ============================================================================
// 测试 13：IPC 骨架（分片到达、一行多条、坏行跳过、observe_property 整数 id）
// ============================================================================

struct FragmentedStream {
    incoming: Vec<u8>,
    pos: usize,
    chunk_size: usize,
    written: Vec<u8>,
}

impl FragmentedStream {
    fn new(data: &[u8], chunk_size: usize) -> Self {
        Self {
            incoming: data.to_vec(),
            pos: 0,
            chunk_size,
            written: Vec::new(),
        }
    }
}

impl Read for FragmentedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.incoming.len() {
            return Ok(0);
        }
        let end = (self.pos + self.chunk_size.min(buf.len())).min(self.incoming.len());
        let n = end - self.pos;
        buf[..n].copy_from_slice(&self.incoming[self.pos..end]);
        self.pos = end;
        Ok(n)
    }
}

impl Write for FragmentedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn mpv_ipc_skeleton_handles_fragmentation_multi_object_corrupt_lines_and_integer_id() {
    // 1. observe_property 的 id 必须编码为整数 2 而非字符串 "2"
    let obs = MpvCommand::observe_property(2, "eof-reached");
    let encoded = encode_mpv_command(&obs);
    assert!(encoded.ends_with('\n'));
    let parsed: Value = serde_json::from_str(encoded.trim()).unwrap();
    assert_eq!(parsed["command"][0], json!("observe_property"));
    assert_eq!(parsed["command"][1], json!(2));
    assert!(parsed["command"][1].is_i64(), "id must be JSON integer");
    assert_eq!(parsed["command"][2], json!("eof-reached"));

    // 2. 分片到达（每次仅 3 字节）+ 空行 + 坏 JSON 行 + 一行多条 JSON + 对端 EOF
    let wire = concat!(
        "\n",
        "   \r\n",
        "{broken-json-line\n",
        "12345\n",
        "{\"event\":\"property-change\",\"id\":2,\"data\":true}\n",
        "{\"event\":\"client-message\",\"args\":[\"bili-nav\",\"prev\"]}{\"event\":\"end-file\",\"reason\":\"eof\"}\n",
        "{\"event\":\"playback-restart\"}"
    );
    let stream = FragmentedStream::new(wire.as_bytes(), 3);
    let mut conn = MpvJsonLineConn::new(stream);

    conn.send_command(&obs).unwrap();

    let MpvEventRead::Event(ev1) = conn.read_event().unwrap() else {
        panic!("expected ev1");
    };
    assert_eq!(ev1["event"], json!("property-change"));
    assert_eq!(ev1["id"], json!(2));
    assert_eq!(ev1["data"], json!(true));

    let MpvEventRead::Event(ev2) = conn.read_event().unwrap() else {
        panic!("expected ev2");
    };
    assert_eq!(ev2["event"], json!("client-message"));
    assert_eq!(ev2["args"], json!(["bili-nav", "prev"]));

    let MpvEventRead::Event(ev3) = conn.read_event().unwrap() else {
        panic!("expected ev3");
    };
    assert_eq!(ev3["event"], json!("end-file"));
    assert_eq!(ev3["reason"], json!("eof"));

    let MpvEventRead::Event(ev4) = conn.read_event().unwrap() else {
        panic!("expected ev4");
    };
    assert_eq!(ev4["event"], json!("playback-restart"));

    // 对端关闭干净返回 Eof
    assert_eq!(conn.read_event().unwrap(), MpvEventRead::Eof);

    let inner = conn.into_inner();
    assert_eq!(String::from_utf8(inner.written).unwrap(), encoded);

    assert!(decode_mpv_event_line("   ").is_empty());
    assert!(decode_mpv_event_line("not json").is_empty());
}

// ============================================================================
// P1-1 & P2-3：半行跨超时拼包 + 1 MiB 单行上限防御
// ============================================================================

struct ScriptedReadStream {
    steps: std::collections::VecDeque<io::Result<Vec<u8>>>,
}

impl Read for ScriptedReadStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.steps.pop_front() {
            None => Ok(0),
            Some(Err(e)) => Err(e),
            Some(Ok(bytes)) => {
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                if n < bytes.len() {
                    self.steps.push_front(Ok(bytes[n..].to_vec()));
                }
                Ok(n)
            }
        }
    }
}

impl Write for ScriptedReadStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn mpv_ipc_partial_line_preserved_across_timeout_and_enforces_1mib_cap() {
    // 1. 先吐半行 → TimedOut → WouldBlock → 再吐剩下半行，必须完整拼出事件
    let stream = ScriptedReadStream {
        steps: std::collections::VecDeque::from([
            Ok(b"{\"event\":\"client-message\",".to_vec()),
            Err(io::Error::new(io::ErrorKind::TimedOut, "read timeout")),
            Err(io::Error::new(io::ErrorKind::WouldBlock, "would block")),
            Ok(b"\"args\":[\"bili-nav\",\"next\"]}\n".to_vec()),
        ]),
    };
    let mut conn = MpvJsonLineConn::new(stream);

    assert_eq!(conn.read_event().unwrap(), MpvEventRead::Timeout);
    assert_eq!(conn.read_event().unwrap(), MpvEventRead::Timeout);
    let ev = conn.read_event().unwrap();
    assert_eq!(
        ev,
        MpvEventRead::Event(json!({
            "event": "client-message",
            "args": ["bili-nav", "next"]
        }))
    );
    assert_eq!(conn.read_event().unwrap(), MpvEventRead::Eof);

    // 2. 不发换行符的超长行（> 1 MiB）直接报 InvalidData，防止吃光内存
    let oversized = vec![b'a'; MPV_IPC_MAX_LINE_BYTES + 64];
    let mut conn_big = MpvJsonLineConn::new(Cursor::new(oversized));
    assert!(matches!(
        conn_big.read_event(),
        Err(PlatformError::InvalidData(_))
    ));
}

// ============================================================================
// 路径安全绳纯函数细粒度测试（分隔符、尾随斜杠、./..、大小写参数、空路径）
// ============================================================================

#[test]
fn path_safety_rope_normalizes_separators_dots_and_case_sensitivity() {
    let win_expected = Path::new(r"C:\Apps\BiliYT\mpv-portable\mpv.exe");
    let win_messy = Path::new(r"\\?\c:/apps/BiliYT/sub/../mpv-portable/./mpv.exe/");
    assert_eq!(
        normalize_exe_path(win_expected, false),
        "c:/apps/biliyt/mpv-portable/mpv.exe"
    );
    assert!(paths_match_executable(win_messy, win_expected, false));
    assert!(!paths_match_executable(win_messy, win_expected, true));

    let linux_expected = Path::new("/opt/BiliYT/mpv-portable/mpv");
    let linux_messy = Path::new("/opt/BiliYT/./sub/../mpv-portable//mpv/");
    let linux_wrong_case = Path::new("/opt/biliyt/mpv-portable/mpv");
    assert!(paths_match_executable(linux_messy, linux_expected, true));
    assert!(!paths_match_executable(
        linux_wrong_case,
        linux_expected,
        true
    ));

    let candidates = vec![
        ProcessInfo {
            pid: 10,
            exe_path: Some(linux_messy.to_path_buf()),
        },
        ProcessInfo {
            pid: 20,
            exe_path: Some(PathBuf::from("/usr/bin/mpv")),
        },
        ProcessInfo {
            pid: 30,
            exe_path: None,
        },
        ProcessInfo {
            pid: 40,
            exe_path: Some(linux_wrong_case.to_path_buf()),
        },
    ];
    assert_eq!(
        filter_owned_mpv_pids(&candidates, linux_expected, true),
        vec![10]
    );
    assert_eq!(
        filter_owned_mpv_pids(&candidates, linux_expected, false),
        vec![10, 40]
    );
}
