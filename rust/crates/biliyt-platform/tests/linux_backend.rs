#![cfg(target_os = "linux")]

//! T13-1 Linux 原生后端集成测试（不依赖 tempfile，全部使用隔离临时目录与真实 Unix socket / 文件系统）。
//!
//! 约束：
//! - 不连真 Wayland 剪贴板；
//! - 不对真 D-Bus 会话发 Pause（全部走假 runner）；
//! - 不读真实用户 gsettings 会话断言（全部走假 runner）；
//! - 不写真实 `~/.local/share/applications`（协议测试走隔离 XDG 临时目录真跑 `xdg-mime`）。

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use biliyt_platform::linux::{
    is_browser_mpris_name, is_proc_stat_zombie, parse_lspci_output, parse_xrandr_output,
    scan_pci_display_ids, select_drm_display, CmdError, CmdOutput, CommandRunner, LinuxDepChecker,
    LinuxHardwareProbe, LinuxMediaPause, LinuxMpvIpc, LinuxPaths, LinuxPlatform, LinuxProcessGuard,
    LinuxProtocolRegistrar, LinuxSingleInstance, LinuxSystemProxy, ProcessCommandRunner,
};
use biliyt_platform::{
    resolve_proxy_with, ActivationMessage, CredentialStore, DepCheckRequest, DepChecker,
    HardwareProbe, MediaPause, MediaPauseReport, MpvCommand, MpvEventRead, MpvIpc, ProcessGuard,
    ProtocolRegistrar, ProtocolRegistrationStatus, ProxySource, Sessdata, SingleInstance,
    SingleInstanceOutcome, SystemProxy,
};
use serde_json::json;

// ============================================================================
// 测试辅助：RAII 临时目录 & 假 CommandRunner
// ============================================================================

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("biliyt-t13-1-{label}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn isolated_paths(root: &Path) -> LinuxPaths {
    let config_home = root.join("config");
    let data_home = root.join("data");
    let runtime_dir = root.join("run");
    let home = root.join("home");
    fs::create_dir_all(&config_home).unwrap();
    fs::create_dir_all(&data_home).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let mut env_map: HashMap<String, OsString> = HashMap::new();
    env_map.insert("XDG_CONFIG_HOME".into(), config_home.into_os_string());
    env_map.insert("XDG_DATA_HOME".into(), data_home.into_os_string());
    env_map.insert("XDG_RUNTIME_DIR".into(), runtime_dir.into_os_string());
    env_map.insert("HOME".into(), home.into_os_string());

    LinuxPaths::with_env(move |k| env_map.get(k).cloned())
}

type RunnerHandler = Box<
    dyn Fn(&str, &[&str], &[(&str, &str)], Duration) -> Result<CmdOutput, CmdError> + Send + Sync,
>;

struct ScriptedRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    handler: RunnerHandler,
}

impl ScriptedRunner {
    fn new(
        handler: impl Fn(&str, &[&str], &[(&str, &str)], Duration) -> Result<CmdOutput, CmdError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(handler),
        }
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        env_overrides: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<CmdOutput, CmdError> {
        self.calls.lock().unwrap().push((
            program.to_string(),
            args.iter().map(|s| (*s).to_string()).collect(),
        ));
        (self.handler)(program, args, env_overrides, timeout)
    }
}

fn write_executable_script(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

// ============================================================================
// 0. LinuxPaths 基础契约
// ============================================================================

#[test]
fn paths_ignore_relative_xdg_and_use_fixed_mpv_socket_name() {
    let mut env_map: HashMap<String, OsString> = HashMap::new();
    env_map.insert("HOME".into(), OsString::from("/home/tester"));
    env_map.insert("XDG_CONFIG_HOME".into(), OsString::from("relative/cfg"));
    env_map.insert("XDG_DATA_HOME".into(), OsString::from("relative/data"));
    env_map.insert("XDG_RUNTIME_DIR".into(), OsString::from("relative/run"));

    let paths = LinuxPaths::with_env(move |k| env_map.get(k).cloned());
    assert_eq!(paths.xdg_config_home, PathBuf::from("/home/tester/.config"));
    assert_eq!(
        paths.config_dir,
        PathBuf::from("/home/tester/.config/BiliYTPlayer")
    );
    assert_eq!(paths.data_home, PathBuf::from("/home/tester/.local/share"));
    let uid = unsafe { libc::getuid() };
    assert_eq!(
        paths.runtime_dir,
        PathBuf::from(format!("/tmp/biliytplayer-{uid}"))
    );
    assert!(paths.runtime_dir_is_fallback);
    assert_eq!(
        paths.mpv_ipc_socket().file_name().unwrap(),
        "bili-mpv-ipc.sock"
    );
    assert_eq!(
        paths.instance_socket().file_name().unwrap(),
        "biliytplayer.sock"
    );
    assert_eq!(
        paths.instance_lock().file_name().unwrap(),
        "biliytplayer.lock"
    );
}

// ============================================================================
// 1. SingleInstance（真 Unix socket + 真文件锁）
// ============================================================================

#[test]
fn single_instance_lock_forwarding_bad_message_stale_socket_and_shutdown() {
    let tmp = TempDir::new("single-inst");
    let paths = isolated_paths(tmp.path());

    // 先放一个残留 socket 文件，确认不阻挡启动
    let stale_sock = paths.instance_socket();
    fs::write(&stale_sock, b"stale").unwrap();
    assert!(stale_sock.exists());

    let inst = LinuxSingleInstance::new(paths.clone());
    let listener = match inst.acquire().expect("first acquire") {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => panic!("first instance should be Primary"),
    };

    // socket 权限必须为 0600
    let mode = fs::metadata(&stale_sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // 第二个实例必须返回 AlreadyRunning
    let inst2 = LinuxSingleInstance::new(paths.clone());
    assert!(matches!(
        inst2.acquire().expect("second acquire"),
        SingleInstanceOutcome::AlreadyRunning
    ));

    // 发送一条恶意 file:// 坏消息（绕过编码器直接写 socket）
    {
        let mut s = UnixStream::connect(&stale_sock).expect("connect raw bad");
        s.write_all(br#"{"v":1,"type":"open_url","url":"file:///etc/passwd"}"#)
            .unwrap();
        s.write_all(b"\n").unwrap();
        s.flush().unwrap();
    }
    // 再发一条畸形 JSON
    {
        let mut s = UnixStream::connect(&stale_sock).expect("connect raw corrupt");
        s.write_all(b"{not valid json\n").unwrap();
        s.flush().unwrap();
    }

    // 随后转发合法 http URL，监听线程必须依然存活并正常接收
    let expected = ActivationMessage::OpenUrl {
        url: "https://www.bilibili.com/video/BV1xx411c7mD".to_string(),
        page_paused: false,
    };
    inst2
        .forward_activation(&expected)
        .expect("forward valid url");
    let received = listener
        .receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("primary receives valid activation");
    assert_eq!(received, expected);

    // 坏消息不应出现在通道里
    assert!(listener
        .receiver
        .recv_timeout(Duration::from_millis(120))
        .is_err());

    // 空闲停机 1 秒内返回，并清理 socket
    let start = Instant::now();
    listener.stop();
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "shutdown took {:?}",
        start.elapsed()
    );
    assert!(!stale_sock.exists(), "socket should be removed on stop");

    // 停机后应能重新抢到主实例
    let listener2 = match inst2.acquire().expect("re-acquire after stop") {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => panic!("should re-acquire after stop"),
    };
    listener2.stop();
}

#[test]
fn single_instance_slow_drip_times_out_and_normal_activation_succeeds() {
    let tmp = TempDir::new("single-inst-drip");
    let paths = isolated_paths(tmp.path());
    let sock_path = paths.instance_socket();

    let inst =
        LinuxSingleInstance::new(paths.clone()).with_conn_total_timeout(Duration::from_millis(200));
    let listener = match inst.acquire().expect("primary acquire") {
        SingleInstanceOutcome::Primary(l) => l,
        SingleInstanceOutcome::AlreadyRunning => panic!("should be primary"),
    };

    // 慢速滴灌：每 40ms 发 1 字节（远低于单次 500ms 读超时），持续约 1s，
    // 没有总期限时会霸占监听线程直到发完或断开。
    let drip_done = Arc::new(AtomicBool::new(false));
    let drip_done_t = Arc::clone(&drip_done);
    let drip_sock = sock_path.clone();
    let drip_handle = thread::spawn(move || {
        if let Ok(mut s) = UnixStream::connect(&drip_sock) {
            for _ in 0..30 {
                if drip_done_t.load(Ordering::Acquire) {
                    break;
                }
                if s.write_all(b"{").is_err() {
                    break;
                }
                let _ = s.flush();
                thread::sleep(Duration::from_millis(40));
            }
        }
    });

    // 等滴灌线程连上后再投递正常激活消息
    thread::sleep(Duration::from_millis(20));
    let expected = ActivationMessage::OpenUrl {
        url: "https://www.bilibili.com/video/BV1drip411test".to_string(),
        page_paused: false,
    };
    let send_start = Instant::now();
    inst.forward_activation(&expected)
        .expect("forward valid url after slow-drip timeout");
    let received = listener
        .receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("normal activation must arrive after drip times out");
    assert_eq!(received, expected);
    assert!(
        send_start.elapsed() < Duration::from_millis(1200),
        "normal activation delayed too long: {:?}",
        send_start.elapsed()
    );

    drip_done.store(true, Ordering::Release);
    let _ = drip_handle.join();
    listener.stop();
}

// ============================================================================
// 2. MpvIpc（真 Unix socket）
// ============================================================================

#[test]
fn mpv_ipc_timeout_partial_line_send_command_and_stale_probe() {
    let tmp = TempDir::new("mpv-ipc");
    let sock_path = tmp.path().join("bili-mpv-ipc.sock");
    let client = LinuxMpvIpc::new(sock_path.to_string_lossy().into_owned());

    // 不存在时 probe 返回 Ok(false)
    assert!(!client.probe_endpoint(Duration::from_millis(200)).unwrap());

    // 残留 socket（已关闭监听端）probe 返回 Ok(false)
    {
        let _tmp_listener = UnixListener::bind(&sock_path).unwrap();
    }
    assert!(sock_path.exists());
    assert!(!client.probe_endpoint(Duration::from_millis(200)).unwrap());
    let _ = fs::remove_file(&sock_path);

    // 启动假服务端：接受长连接后先不发数据，再分两段发送半行 JSON
    let server = UnixListener::bind(&sock_path).unwrap();
    let server_handle = thread::spawn(move || {
        // 第一个连接：探活连接（立刻断开）
        let (_probe, _) = server.accept().unwrap();

        // 第二个连接：send_command 短连接
        let (cmd_stream, _) = server.accept().unwrap();
        let mut cmd_reader = BufReader::new(cmd_stream);
        let mut cmd_line = String::new();
        cmd_reader.read_line(&mut cmd_line).unwrap();

        // 第三个连接：长连接事件流
        let (mut ev_stream, _) = server.accept().unwrap();
        // 故意沉默 400ms，让客户端至少触发一次 Timeout
        thread::sleep(Duration::from_millis(400));
        // 先发半行 JSON
        ev_stream.write_all(br#"{"event":"end-"#).unwrap();
        ev_stream.flush().unwrap();
        // 再沉默 350ms 触发另一次 Timeout（半行必须保留）
        thread::sleep(Duration::from_millis(350));
        // 补完剩余半行
        ev_stream
            .write_all(b"file\",\"reason\":\"eof\"}\n")
            .unwrap();
        ev_stream.flush().unwrap();

        cmd_line
    });

    // 1) probe_endpoint 探活返回 true
    assert!(client.probe_endpoint(Duration::from_millis(200)).unwrap());

    // 2) send_command 写入正确 JSON 行
    client
        .send_command(
            &MpvCommand::observe_property(2, "eof-reached"),
            Duration::from_secs(1),
        )
        .expect("send_command");

    // 3) connect_events 周期性返回 Timeout 且 <= 500ms 量级，跨超时拼好半行 JSON
    let mut stream = client
        .connect_events(Duration::from_secs(1))
        .expect("connect_events");

    let t0 = Instant::now();
    let first = stream.read_event().expect("read timeout");
    let elapsed = t0.elapsed();
    assert_eq!(first, MpvEventRead::Timeout);
    assert!(
        elapsed <= Duration::from_millis(500),
        "read timeout took too long: {elapsed:?}"
    );

    let mut received_event = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match stream.read_event().expect("read event loop") {
            MpvEventRead::Timeout => continue,
            MpvEventRead::Event(ev) => {
                received_event = Some(ev);
                break;
            }
            MpvEventRead::Eof => panic!("unexpected EOF before partial line finished"),
        }
    }
    assert_eq!(
        received_event,
        Some(json!({"event": "end-file", "reason": "eof"}))
    );

    let received_cmd = server_handle.join().unwrap();
    let parsed_cmd: serde_json::Value = serde_json::from_str(received_cmd.trim()).unwrap();
    assert_eq!(
        parsed_cmd,
        json!({"command": ["observe_property", 2, "eof-reached"]})
    );
}

// ============================================================================
// 3. ProcessGuard（真 sleep 子进程 + 假 /proc）
// ============================================================================

#[test]
fn process_guard_enumerates_terminates_rejects_protected_and_handles_missing_exe() {
    let guard = LinuxProcessGuard::new();
    assert!(guard.path_case_sensitive());

    // pid 0 / 1 / 自身必须拒绝
    assert!(guard.terminate_pid(0).is_err());
    assert!(guard.force_kill_pid(0).is_err());
    assert!(guard.terminate_pid(1).is_err());
    assert!(guard.force_kill_pid(1).is_err());
    let self_pid = std::process::id();
    assert!(guard.terminate_pid(self_pid).is_err());
    assert!(guard.force_kill_pid(self_pid).is_err());
    assert!(guard.is_pid_alive(0).is_err());

    // 起真实 sleep 子进程
    let mut child = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let pid = child.id();

    assert!(guard.is_pid_alive(pid).unwrap());

    let procs = guard.list_candidate_processes().unwrap();
    let sleep_entry = procs
        .iter()
        .find(|p| p.pid == pid)
        .expect("child sleep should appear in /proc list");
    let exe_str = sleep_entry
        .exe_path
        .as_ref()
        .expect("sleep exe path readable")
        .to_string_lossy();
    assert!(
        exe_str.contains("sleep") || exe_str.contains("coreutils"),
        "unexpected sleep exe path: {exe_str}"
    );

    // SIGTERM 后不 wait 之前是僵尸态，is_pid_alive 也必须返回 false
    guard.terminate_pid(pid).expect("terminate sleep");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut alive = true;
    while Instant::now() < deadline {
        alive = guard.is_pid_alive(pid).unwrap();
        if !alive {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !alive,
        "terminated (or zombie) sleep should report not alive"
    );
    let _ = child.wait();
    assert!(!guard.is_pid_alive(pid).unwrap());

    // 僵尸态解析单元测试（含带空格和括号的进程名）
    assert!(is_proc_stat_zombie("1234 (weird (name)) Z 1 1234 1234"));
    assert!(!is_proc_stat_zombie("1234 (sleep) S 1 1234 1234"));

    // 假 /proc 覆盖读不到 exe_path 时报 None 而不报错
    let fake_proc = TempDir::new("fake-proc");
    fs::create_dir_all(fake_proc.path().join("4242")).unwrap();
    fs::create_dir_all(fake_proc.path().join("not-a-pid")).unwrap();
    let target = fake_proc.path().join("fake-bin");
    fs::write(&target, b"x").unwrap();
    fs::create_dir_all(fake_proc.path().join("5000")).unwrap();
    symlink(&target, fake_proc.path().join("5000").join("exe")).unwrap();

    let fake_guard = LinuxProcessGuard::with_proc_dir(fake_proc.path().to_path_buf());
    let list = fake_guard.list_candidate_processes().unwrap();
    assert_eq!(list.len(), 2);
    let p4242 = list.iter().find(|p| p.pid == 4242).unwrap();
    assert_eq!(p4242.exe_path, None);
    let p5000 = list.iter().find(|p| p.pid == 5000).unwrap();
    assert_eq!(p5000.exe_path, Some(fs::canonicalize(&target).unwrap()));
}

// ============================================================================
// 4. ProtocolRegistrar（隔离 XDG + 真跑 xdg-mime + desktop-file-validate）
// ============================================================================

#[test]
fn protocol_registrar_real_xdg_mime_validate_heal_spaces_dev_skip_and_unregister() {
    let tmp = TempDir::new("protocol");
    let paths = isolated_paths(tmp.path());
    let registrar = LinuxProtocolRegistrar::new(paths.clone());

    // 1) 开发态路径 force=false -> Skipped；force=true -> 写入
    let dev_exe = tmp.path().join("target").join("debug").join("biliyt-app");
    match registrar.ensure_registered(&dev_exe, false).unwrap() {
        ProtocolRegistrationStatus::Skipped { reason } => {
            assert!(reason.contains("开发态") || reason.contains("force"));
        }
        other => panic!("expected Skipped, got {other:?}"),
    }
    assert!(!paths.desktop_file().exists());

    let deps_exe = tmp
        .path()
        .join("target")
        .join("x86_64")
        .join("deps")
        .join("biliyt_test");
    assert!(matches!(
        registrar.ensure_registered(&deps_exe, false).unwrap(),
        ProtocolRegistrationStatus::Skipped { .. }
    ));

    // force=true 强制注册开发态路径
    assert!(matches!(
        registrar.ensure_registered(&dev_exe, true).unwrap(),
        ProtocolRegistrationStatus::Registered { .. }
    ));
    assert!(paths.desktop_file().exists());

    // 2) 带空格路径注册 + 校验 Exec 引用 + 跑 desktop-file-validate
    let spaced_exe = tmp.path().join("My Apps").join("BiliYT Player");
    assert!(matches!(
        registrar.ensure_registered(&spaced_exe, false).unwrap(),
        ProtocolRegistrationStatus::Registered { target_exe } if target_exe == spaced_exe
    ));

    let desktop_content = fs::read_to_string(paths.desktop_file()).unwrap();
    assert!(
        desktop_content.contains(&format!("Exec=\"{}\" %u", spaced_exe.display())),
        "unexpected desktop content:\n{desktop_content}"
    );

    // 验证 /usr/bin/desktop-file-validate 通过
    let validator = Path::new("/usr/bin/desktop-file-validate");
    if validator.is_file() {
        let runner = ProcessCommandRunner::new();
        let out = runner
            .run_simple(
                validator.to_str().unwrap(),
                &[paths.desktop_file().to_str().unwrap()],
                Duration::from_secs(5),
            )
            .expect("run desktop-file-validate");
        assert!(
            out.success(),
            "desktop-file-validate failed:\nstdout: {}\nstderr: {}",
            out.stdout_lossy(),
            out.stderr_lossy()
        );
    }

    // 验证特殊字符路径（空格 / 引号 / 反引号 / $ / \ / %）的 desktop 转义也能过 desktop-file-validate
    let special_exe = Path::new("/opt/My \"App\" `$1%\\bin/biliyt");
    let special_desktop = tmp.path().join("special-test.desktop");
    fs::write(
        &special_desktop,
        biliyt_platform::linux::render_desktop_entry(special_exe),
    )
    .unwrap();
    if validator.is_file() {
        let runner = ProcessCommandRunner::new();
        let out = runner
            .run_simple(
                validator.to_str().unwrap(),
                &[special_desktop.to_str().unwrap()],
                Duration::from_secs(5),
            )
            .expect("run desktop-file-validate on special path");
        assert!(
            out.success(),
            "desktop-file-validate failed on special path:\ncontent:\n{}\nstdout: {}\nstderr: {}",
            fs::read_to_string(&special_desktop).unwrap(),
            out.stdout_lossy(),
            out.stderr_lossy()
        );
    }

    // 隔离 XDG 下 query default 必须是 biliytplayer.desktop
    let runner = ProcessCommandRunner::new();
    let xdg_env = [
        ("XDG_DATA_HOME", paths.data_home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", paths.xdg_config_home.to_str().unwrap()),
        ("HOME", paths.home_dir.as_ref().unwrap().to_str().unwrap()),
    ];
    let q_out = runner
        .run(
            "xdg-mime",
            &["query", "default", "x-scheme-handler/biliyt"],
            &xdg_env,
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(q_out.success());
    assert_eq!(q_out.stdout_lossy().trim(), "biliytplayer.desktop");

    // 3) 二次注册返回 AlreadyCurrent
    assert_eq!(
        registrar.ensure_registered(&spaced_exe, false).unwrap(),
        ProtocolRegistrationStatus::AlreadyCurrent
    );

    // 4) 搬家自愈：把 desktop 改成旧路径后再注册，应覆盖并返回 Registered
    fs::write(
        paths.desktop_file(),
        "[Desktop Entry]\nType=Application\nName=BiliYTPlayer\nExec=\"/old/location/biliyt\" %u\nMimeType=x-scheme-handler/biliyt;\nTerminal=false\nCategories=AudioVideo;Player;\n",
    )
    .unwrap();
    assert!(matches!(
        registrar.ensure_registered(&spaced_exe, false).unwrap(),
        ProtocolRegistrationStatus::Registered { target_exe } if target_exe == spaced_exe
    ));
    let healed = fs::read_to_string(paths.desktop_file()).unwrap();
    assert!(healed.contains(&spaced_exe.display().to_string()));
    assert!(!healed.contains("/old/location/biliyt"));

    // 5) 在 mimeapps.list 混入其它条目，unregister 只摘除 biliytplayer.desktop 的 biliyt 行
    let mimeapps_path = paths.mimeapps_list();
    fs::write(
        &mimeapps_path,
        "[Default Applications]\n\
x-scheme-handler/http=firefox.desktop\n\
x-scheme-handler/biliyt=biliytplayer.desktop\n\
text/plain=org.gnome.TextEditor.desktop\n\
[Added Associations]\n\
x-scheme-handler/biliyt=other.desktop;biliytplayer.desktop;\n",
    )
    .unwrap();

    assert!(registrar.unregister().unwrap());
    assert!(!paths.desktop_file().exists());
    let cleaned = fs::read_to_string(&mimeapps_path).unwrap();
    assert!(!cleaned.contains("biliytplayer.desktop"));
    assert!(cleaned.contains("x-scheme-handler/http=firefox.desktop"));
    assert!(cleaned.contains("text/plain=org.gnome.TextEditor.desktop"));
    assert!(cleaned.contains("x-scheme-handler/biliyt=other.desktop;"));

    // 再次 unregister 返回 Ok(false)
    assert!(!registrar.unregister().unwrap());
}

// ============================================================================
// 5. SystemProxy（假 runner 覆盖 gsettings 五种场景 + kioslaverc + env 优先）
// ============================================================================

fn make_gsettings_runner(
    map: HashMap<(&'static str, &'static str), &'static str>,
) -> Arc<ScriptedRunner> {
    Arc::new(ScriptedRunner::new(move |prog, args, _env, _timeout| {
        if prog != "gsettings" {
            return Err(CmdError::NotFound(prog.to_string()));
        }
        assert_eq!(args[0], "get", "gsettings must ONLY be called with get");
        let key = (args[1], args[2]);
        match map.get(&key) {
            Some(val) => Ok(CmdOutput::ok(format!("{val}\n"))),
            None => Ok(CmdOutput {
                status: Some(1),
                stdout: Vec::new(),
                stderr: b"No such key".to_vec(),
            }),
        }
    }))
}

#[test]
fn system_proxy_gsettings_modes_kioslaverc_fallback_and_env_override() {
    let tmp = TempDir::new("proxy");
    let kioslaverc = tmp.path().join("kioslaverc");

    // 1) mode = none
    let r_none = make_gsettings_runner(HashMap::from([(
        ("org.gnome.system.proxy", "mode"),
        "'none'",
    )]));
    let p_none = LinuxSystemProxy::with_runner(r_none, kioslaverc.clone());
    assert_eq!(p_none.raw_system_proxy().unwrap(), None);

    // 2) manual https 优先于 http
    let r_https = make_gsettings_runner(HashMap::from([
        (("org.gnome.system.proxy", "mode"), "'manual'"),
        (("org.gnome.system.proxy.https", "host"), "'127.0.0.1'"),
        (("org.gnome.system.proxy.https", "port"), "7890"),
        (("org.gnome.system.proxy.http", "host"), "'127.0.0.1'"),
        (("org.gnome.system.proxy.http", "port"), "8080"),
        (
            ("org.gnome.system.proxy.http", "use-authentication"),
            "false",
        ),
    ]));
    let p_https = LinuxSystemProxy::with_runner(r_https, kioslaverc.clone());
    assert_eq!(
        p_https.raw_system_proxy().unwrap().as_deref(),
        Some("http://127.0.0.1:7890")
    );

    // 3) manual 仅 socks
    let r_socks = make_gsettings_runner(HashMap::from([
        (("org.gnome.system.proxy", "mode"), "'manual'"),
        (("org.gnome.system.proxy.https", "host"), "''"),
        (("org.gnome.system.proxy.https", "port"), "0"),
        (("org.gnome.system.proxy.http", "host"), "''"),
        (("org.gnome.system.proxy.http", "port"), "0"),
        (("org.gnome.system.proxy.socks", "host"), "'127.0.0.1'"),
        (("org.gnome.system.proxy.socks", "port"), "1080"),
    ]));
    let p_socks = LinuxSystemProxy::with_runner(r_socks, kioslaverc.clone());
    assert_eq!(
        p_socks.raw_system_proxy().unwrap().as_deref(),
        Some("socks5://127.0.0.1:1080")
    );

    // 4) auto PAC -> 原串传给通用层识别 PAC 并告警
    let r_pac = make_gsettings_runner(HashMap::from([
        (("org.gnome.system.proxy", "mode"), "'auto'"),
        (
            ("org.gnome.system.proxy", "autoconfig-url"),
            "'http://proxy.local/auto.pac'",
        ),
    ]));
    let p_pac = LinuxSystemProxy::with_runner(r_pac, kioslaverc.clone());
    assert_eq!(
        p_pac.raw_system_proxy().unwrap().as_deref(),
        Some("http://proxy.local/auto.pac")
    );
    let resolved_pac = resolve_proxy_with(&p_pac, |_| None, |_, _| false);
    assert_eq!(resolved_pac.mpv_proxy, None);
    assert_eq!(resolved_pac.ytdlp_proxy, None);
    assert!(!resolved_pac.warnings.is_empty());

    // 5) 带认证（含需百分号编码字符）
    let r_auth = make_gsettings_runner(HashMap::from([
        (("org.gnome.system.proxy", "mode"), "'manual'"),
        (("org.gnome.system.proxy.https", "host"), "''"),
        (("org.gnome.system.proxy.https", "port"), "0"),
        (("org.gnome.system.proxy.http", "host"), "'proxy.example'"),
        (("org.gnome.system.proxy.http", "port"), "3128"),
        (
            ("org.gnome.system.proxy.http", "use-authentication"),
            "true",
        ),
        (
            ("org.gnome.system.proxy.http", "authentication-user"),
            "'u s@1'",
        ),
        (
            ("org.gnome.system.proxy.http", "authentication-password"),
            "'p:w/d#'",
        ),
    ]));
    let p_auth = LinuxSystemProxy::with_runner(r_auth, kioslaverc.clone());
    assert_eq!(
        p_auth.raw_system_proxy().unwrap().as_deref(),
        Some("http://u%20s%401:p%3Aw%2Fd%23@proxy.example:3128")
    );

    // 6) gsettings 缺失 -> 兜底 kioslaverc
    fs::write(
        &kioslaverc,
        "[Proxy Settings]\n\
ProxyType=1\n\
httpProxy=http://127.0.0.1 10809\n",
    )
    .unwrap();
    let r_missing = Arc::new(ScriptedRunner::new(|prog, _args, _env, _timeout| {
        Err(CmdError::NotFound(prog.to_string()))
    }));
    let p_kde = LinuxSystemProxy::with_runner(r_missing, kioslaverc);
    assert_eq!(
        p_kde.raw_system_proxy().unwrap().as_deref(),
        Some("http://127.0.0.1:10809")
    );

    // 7) 组装级确认环境变量优先于系统代理
    let resolved_env = resolve_proxy_with(
        &p_https,
        |k| (k == "HTTPS_PROXY").then(|| "http://10.0.0.1:8888".to_string()),
        |_, _| false,
    );
    assert_eq!(resolved_env.source, ProxySource::Env);
    assert_eq!(
        resolved_env.mpv_proxy.as_deref(),
        Some("http://10.0.0.1:8888")
    );
}

// ============================================================================
// 6. HardwareProbe（假 DRM sysfs + xrandr 解析 + Wayland 跳过 xrandr + PCI 兜底）
// ============================================================================

fn write_drm_connector(root: &Path, name: &str, status: &str, enabled: &str, modes: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("status"), format!("{status}\n")).unwrap();
    fs::write(dir.join("enabled"), format!("{enabled}\n")).unwrap();
    fs::write(dir.join("modes"), modes).unwrap();
}

#[test]
fn hardware_drm_selection_rules_xrandr_wayland_and_pci_fallback() {
    // 1) enabled 优先 + 短边最大胜出（即使名称靠后）
    let drm1 = TempDir::new("drm-enabled");
    write_drm_connector(
        drm1.path(),
        "card1-DP-1",
        "connected",
        "disabled",
        "3840x2160\n",
    );
    write_drm_connector(
        drm1.path(),
        "card1-HDMI-A-1",
        "connected",
        "enabled",
        "1920x1080\n",
    );
    write_drm_connector(
        drm1.path(),
        "card1-eDP-1",
        "connected",
        "enabled",
        "2560x1440\n",
    );
    let picked = select_drm_display(drm1.path()).unwrap();
    assert_eq!(picked.connector, "card1-eDP-1");
    assert_eq!((picked.width, picked.height), (2560, 1440));
    assert!(picked.enabled);

    // 2) 全 disabled 时退回全部 connected，且选短边最大（不回退默认）
    let drm2 = TempDir::new("drm-all-disabled");
    write_drm_connector(
        drm2.path(),
        "card1-a-eDP-1",
        "connected",
        "disabled",
        "1920x1080\n",
    );
    write_drm_connector(
        drm2.path(),
        "card1-z-DP-2",
        "connected",
        "disabled",
        "2560x1440\n",
    );
    write_drm_connector(
        drm2.path(),
        "card1-m-DP-1",
        "disconnected",
        "disabled",
        "3840x2160\n",
    );
    let picked2 = select_drm_display(drm2.path()).unwrap();
    assert_eq!(picked2.connector, "card1-z-DP-2");
    assert_eq!((picked2.width, picked2.height), (2560, 1440));
    assert!(!picked2.enabled);

    // 3) 多屏顺序打乱（命名反转）结果保持一致（短边→面积→连接器名升序）
    let drm3a = TempDir::new("drm-order-a");
    let drm3b = TempDir::new("drm-order-b");
    for (dir, names) in [
        (drm3a.path(), ["card0-HDMI-1", "card0-DP-1"]),
        (drm3b.path(), ["card0-DP-1", "card0-HDMI-1"]),
    ] {
        for n in names {
            write_drm_connector(dir, n, "connected", "enabled", "2560x1440\n");
        }
    }
    let pa = select_drm_display(drm3a.path()).unwrap();
    let pb = select_drm_display(drm3b.path()).unwrap();
    assert_eq!(pa.connector, pb.connector);
    assert_eq!(pa.connector, "card0-DP-1");

    // 4) 无 connected -> 回退默认且 display_is_fallback=true
    let drm_empty = TempDir::new("drm-empty");
    write_drm_connector(
        drm_empty.path(),
        "card0-DP-1",
        "disconnected",
        "disabled",
        "1920x1080\n",
    );
    assert!(select_drm_display(drm_empty.path()).is_none());

    // 5) Wayland 环境绝不调用 xrandr，且 lspci 不在时走 PCI sysfs 兜底
    let pci_dir = TempDir::new("pci-fallback");
    let dev_gpu = pci_dir.path().join("0000:00:02.0");
    let dev_net = pci_dir.path().join("0000:00:14.3");
    fs::create_dir_all(&dev_gpu).unwrap();
    fs::create_dir_all(&dev_net).unwrap();
    fs::write(dev_gpu.join("class"), "0x030000\n").unwrap();
    fs::write(dev_gpu.join("vendor"), "0x8086\n").unwrap();
    fs::write(dev_gpu.join("device"), "0x46a6\n").unwrap();
    fs::write(dev_net.join("class"), "0x028000\n").unwrap();
    fs::write(dev_net.join("vendor"), "0x8086\n").unwrap();
    fs::write(dev_net.join("device"), "0x51f0\n").unwrap();

    assert_eq!(scan_pci_display_ids(pci_dir.path()), vec!["8086:46a6"]);

    let wayland_runner = Arc::new(ScriptedRunner::new(|prog, _args, _env, _timeout| {
        if prog == "xrandr" {
            panic!("xrandr must NOT be called under WAYLAND_DISPLAY");
        }
        Err(CmdError::NotFound(prog.to_string()))
    }));
    let probe = LinuxHardwareProbe::with_deps(
        Arc::clone(&wayland_runner) as Arc<dyn CommandRunner>,
        drm2.path().to_path_buf(),
        pci_dir.path().to_path_buf(),
        Some("wayland-0".to_string()),
    );
    let report = probe.probe(false).unwrap();
    assert!(!report.display_is_fallback);
    assert_eq!((report.profile.width, report.profile.height), (2560, 1440));
    assert_eq!(report.profile.refresh_hz, 60);
    assert_eq!(report.profile.gpus, vec!["8086:46a6"]);
    assert!(
        wayland_runner
            .calls()
            .iter()
            .all(|(prog, _)| prog != "xrandr"),
        "xrandr was unexpectedly invoked"
    );

    // 无 connected 且走 Wayland 时应显式标记 display_is_fallback=true
    let probe_empty = LinuxHardwareProbe::with_deps(
        wayland_runner,
        drm_empty.path().to_path_buf(),
        pci_dir.path().to_path_buf(),
        Some("wayland-0".to_string()),
    );
    let empty_report = probe_empty.probe(false).unwrap();
    assert!(empty_report.display_is_fallback);

    // 6) xrandr primary 解析 & lspci 完整名解析
    let xrandr_sample = "Screen 0: minimum 8 x 8, current 4480 x 1440, maximum 32767 x 32767\n\
HDMI-1 connected 1920x1080+0+0 (normal left inverted right x axis y axis)\n   1920x1080     60.00*+\n\
DP-1 connected primary 2560x1440+1920+0 (normal left inverted right x axis y axis)\n   2560x1440    144.00*+  60.00\n";
    assert_eq!(parse_xrandr_output(xrandr_sample), Some((2560, 1440, 144)));

    let lspci_sample = "\
00:02.0 VGA compatible controller: Intel Corporation Alder Lake-P Integrated Graphics Controller (rev 0c)\n\
01:00.0 3D controller: NVIDIA Corporation GA107M [GeForce RTX 2050] (rev a1)\n";
    assert_eq!(parse_lspci_output(lspci_sample).len(), 2);
}

// ============================================================================
// 7. MediaPause（全假 runner，不触碰真实 D-Bus 会话）
// ============================================================================

#[test]
fn mpris_pauses_browsers_unconditionally_and_reports_failures() {
    assert!(is_browser_mpris_name(
        "org.mpris.MediaPlayer2.firefox.instance_1_42"
    ));
    assert!(is_browser_mpris_name(
        "org.mpris.MediaPlayer2.chromium.instance123"
    ));
    assert!(is_browser_mpris_name(
        "org.mpris.MediaPlayer2.google-chrome"
    ));
    assert!(is_browser_mpris_name("org.mpris.MediaPlayer2.brave"));
    assert!(is_browser_mpris_name(
        "org.mpris.MediaPlayer2.microsoft-edge"
    ));
    assert!(is_browser_mpris_name("org.mpris.MediaPlayer2.opera"));
    assert!(is_browser_mpris_name("org.mpris.MediaPlayer2.vivaldi"));
    assert!(is_browser_mpris_name("org.mpris.MediaPlayer2.zen"));
    assert!(!is_browser_mpris_name("org.mpris.MediaPlayer2.mpv"));
    assert!(!is_browser_mpris_name(
        "org.mpris.MediaPlayer2.mpv.instance99"
    ));
    assert!(!is_browser_mpris_name("org.mpris.MediaPlayer2.vlc"));
    assert!(!is_browser_mpris_name("org.mpris.MediaPlayer2.spotify"));

    let paused_targets = Arc::new(Mutex::new(Vec::<String>::new()));
    let paused_ref = Arc::clone(&paused_targets);
    let runner = Arc::new(ScriptedRunner::new(move |prog, args, _env, _timeout| {
        assert_eq!(prog, "dbus-send");
        assert!(args.iter().any(|a| a.starts_with("--reply-timeout=")));
        assert!(
            !args.contains(&"org.freedesktop.DBus.Properties.Get"),
            "must not query PlaybackStatus before unconditional Pause: {args:?}"
        );
        if args.contains(&"org.freedesktop.DBus.ListNames") {
            return Ok(CmdOutput::ok(
                r#"method return time=1 sender=org.freedesktop.DBus
   array [
      string "org.mpris.MediaPlayer2.firefox.instance1"
      string "org.mpris.MediaPlayer2.chromium.instance2"
      string "org.mpris.MediaPlayer2.mpv"
      string "org.mpris.MediaPlayer2.spotify"
   ]
"#,
            ));
        }
        let dest = args
            .iter()
            .find_map(|a| a.strip_prefix("--dest="))
            .unwrap_or("");
        if args.contains(&"org.mpris.MediaPlayer2.Player.Pause") {
            paused_ref.lock().unwrap().push(dest.to_string());
            return Ok(CmdOutput::ok("method return\n"));
        }
        Ok(CmdOutput {
            status: Some(1),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }));

    let pause = LinuxMediaPause::with_deps(Arc::clone(&runner) as Arc<dyn CommandRunner>, || true);
    assert!(pause.is_idempotent());
    let report = pause.pause_browser_media();
    assert_eq!(
        report,
        MediaPauseReport::Paused {
            targets: vec![
                "firefox.instance1".to_string(),
                "chromium.instance2".to_string(),
            ],
            failures: Vec::new(),
        }
    );
    let log = report.format_log(false);
    assert!(log.contains("firefox.instance1") && log.contains("chromium.instance2"));
    assert!(log.contains("已发送 Pause"));
    let retry_log = report.format_log(true);
    assert!(retry_log.contains("补发暂停浏览器媒体"));
    assert_eq!(
        *paused_targets.lock().unwrap(),
        vec![
            "org.mpris.MediaPlayer2.firefox.instance1".to_string(),
            "org.mpris.MediaPlayer2.chromium.instance2".to_string(),
        ]
    );

    // 无总线时返回 Unavailable 且不调用 dbus-send
    let calls_before = runner.calls().len();
    let no_bus =
        LinuxMediaPause::with_deps(Arc::clone(&runner) as Arc<dyn CommandRunner>, || false);
    let no_bus_rep = no_bus.pause_browser_media();
    assert!(matches!(no_bus_rep, MediaPauseReport::Unavailable { .. }));
    assert!(no_bus_rep.format_log(false).contains("不可用"));
    assert_eq!(runner.calls().len(), calls_before);

    // 只有非浏览器播放器（mpv/spotify）：返回 NoBrowserSession，不发 Pause
    let no_browser_runner = Arc::new(ScriptedRunner::new(|_prog, args, _env, _timeout| {
        assert!(!args.contains(&"org.mpris.MediaPlayer2.Player.Pause"));
        Ok(CmdOutput::ok(
            r#"   array [
      string "org.mpris.MediaPlayer2.mpv"
      string "org.mpris.MediaPlayer2.spotify"
   ]
"#,
        ))
    }));
    let no_browser =
        LinuxMediaPause::with_deps(no_browser_runner as Arc<dyn CommandRunner>, || true);
    let nb_rep = no_browser.pause_browser_media();
    assert_eq!(nb_rep, MediaPauseReport::NoBrowserSession);
    assert!(nb_rep.format_log(false).contains("未发现浏览器媒体会话"));

    // ListNames 非零退出：返回 Unavailable 且带 stderr 摘要
    let list_fail_runner = Arc::new(ScriptedRunner::new(|_prog, _args, _env, _timeout| {
        Ok(CmdOutput {
            status: Some(1),
            stdout: Vec::new(),
            stderr: b"Error org.freedesktop.DBus.Error.NoReply: timed out\n".to_vec(),
        })
    }));
    let list_fail = LinuxMediaPause::with_deps(list_fail_runner as Arc<dyn CommandRunner>, || true);
    let lf_rep = list_fail.pause_browser_media();
    match &lf_rep {
        MediaPauseReport::Unavailable { reason } => {
            assert!(reason.contains("ListNames"));
            assert!(reason.contains("exit=1"));
            assert!(reason.contains("NoReply"));
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(lf_rep.format_log(false).contains("ListNames"));

    // 单个 Pause 失败、另一个成功：两者都记录在报告和日志里
    let partial_runner = Arc::new(ScriptedRunner::new(|_prog, args, _env, _timeout| {
        if args.contains(&"org.freedesktop.DBus.ListNames") {
            return Ok(CmdOutput::ok(
                r#"   array [
      string "org.mpris.MediaPlayer2.firefox.instance1"
      string "org.mpris.MediaPlayer2.chrome.instance9"
   ]
"#,
            ));
        }
        let dest = args
            .iter()
            .find_map(|a| a.strip_prefix("--dest="))
            .unwrap_or("");
        if dest.contains("firefox") {
            Ok(CmdOutput {
                status: Some(1),
                stdout: Vec::new(),
                stderr: b"service disconnected".to_vec(),
            })
        } else {
            Ok(CmdOutput::ok("method return\n"))
        }
    }));
    let partial = LinuxMediaPause::with_deps(partial_runner as Arc<dyn CommandRunner>, || true);
    let p_rep = partial.pause_browser_media();
    match &p_rep {
        MediaPauseReport::Paused { targets, failures } => {
            assert_eq!(targets, &vec!["chrome.instance9".to_string()]);
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].0, "firefox.instance1");
            assert!(failures[0].1.contains("service disconnected"));
        }
        other => panic!("expected Paused, got {other:?}"),
    }
    let p_log = p_rep.format_log(false);
    assert!(p_log.contains("chrome.instance9"));
    assert!(p_log.contains("firefox.instance1"));
    assert!(p_log.contains("service disconnected"));
}

// ============================================================================
// 8. DepChecker（临时假脚本覆盖正常/过旧/非零退出/超时/缺失/.env 存在性）
// ============================================================================

#[test]
fn dep_checker_scripts_versions_errors_timeout_missing_and_env_existence() {
    let tmp = TempDir::new("deps");
    let mpv_ok = tmp.path().join("mpv-ok");
    let mpv_old = tmp.path().join("mpv-old");
    let mpv_fail = tmp.path().join("mpv-fail");
    let mpv_hang = tmp.path().join("mpv-hang");
    let ytdlp_ok = tmp.path().join("yt-dlp-ok");
    let ytdlp_old = tmp.path().join("yt-dlp-old");
    let env_file = tmp.path().join(".env");

    write_executable_script(&mpv_ok, "#!/bin/sh\necho 'mpv v0.38.0 Copyright ...'\n");
    write_executable_script(&mpv_old, "#!/bin/sh\necho 'mpv 0.34.1 Copyright ...'\n");
    write_executable_script(&mpv_fail, "#!/bin/sh\necho 'boom' >&2\nexit 2\n");
    write_executable_script(&mpv_hang, "#!/bin/sh\nsleep 5\n");
    write_executable_script(&ytdlp_ok, "#!/bin/sh\necho '2025.01.15'\n");
    write_executable_script(&ytdlp_old, "#!/bin/sh\necho '2023.11.16'\n");
    fs::write(&env_file, "SESSDATA=should-never-be-read\n").unwrap();

    let checker = LinuxDepChecker::with_deps(
        Arc::new(ProcessCommandRunner::new()),
        |_| None,
        None,
        Duration::from_millis(250),
    );

    // 正常版 + .env 仅查存在性（detail 不含文件内容）
    let ok_rep = checker
        .check(&DepCheckRequest {
            mpv_path: Some(mpv_ok),
            ytdlp_path: Some(ytdlp_ok.clone()),
            env_path: Some(env_file),
            ..Default::default()
        })
        .unwrap();
    assert!(ok_rep.all_required_ok());
    let env_item = ok_rep.items.iter().find(|i| i.id == "env").unwrap();
    assert!(env_item.ok);
    assert!(!env_item.detail.contains("should-never-be-read"));

    // 过旧版本 -> ok=false 且有修复提示
    let old_rep = checker
        .check(&DepCheckRequest {
            mpv_path: Some(mpv_old),
            ytdlp_path: Some(ytdlp_old),
            ..Default::default()
        })
        .unwrap();
    assert!(!old_rep.all_required_ok());
    let mpv_item = old_rep.items.iter().find(|i| i.id == "mpv").unwrap();
    assert!(!mpv_item.ok && mpv_item.remediation.is_some());
    let yt_item = old_rep.items.iter().find(|i| i.id == "yt-dlp").unwrap();
    assert!(!yt_item.ok && yt_item.remediation.is_some());

    // 非零退出 -> ok=false
    let fail_rep = checker
        .check(&DepCheckRequest {
            mpv_path: Some(mpv_fail),
            ytdlp_path: Some(ytdlp_ok.clone()),
            ..Default::default()
        })
        .unwrap();
    assert!(!fail_rep.items.iter().find(|i| i.id == "mpv").unwrap().ok);

    // 挂死超时 -> ok=false 且在短时间内返回
    let t0 = Instant::now();
    let hang_rep = checker
        .check(&DepCheckRequest {
            mpv_path: Some(mpv_hang),
            ytdlp_path: Some(ytdlp_ok),
            ..Default::default()
        })
        .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    let hang_item = hang_rep.items.iter().find(|i| i.id == "mpv").unwrap();
    assert!(!hang_item.ok && hang_item.detail.contains("超时"));

    // 缺失 -> ok=false 且 remediation 有安装命令
    let miss_rep = checker
        .check(&DepCheckRequest {
            mpv_path: Some(tmp.path().join("missing-mpv")),
            ytdlp_path: Some(tmp.path().join("missing-ytdlp")),
            ..Default::default()
        })
        .unwrap();
    let miss_mpv = miss_rep.items.iter().find(|i| i.id == "mpv").unwrap();
    assert!(!miss_mpv.ok);
    assert!(miss_mpv
        .remediation
        .as_deref()
        .unwrap()
        .contains("apt install mpv"));
    let miss_yt = miss_rep.items.iter().find(|i| i.id == "yt-dlp").unwrap();
    assert!(!miss_yt.ok);
    assert!(miss_yt.remediation.as_deref().unwrap().contains("yt-dlp"));
}

// ============================================================================
// 9. LinuxPlatform 组装与凭据 0600 权限往返
// ============================================================================

#[test]
fn linux_platform_assembly_credential_roundtrip_and_0600_mode() {
    let tmp = TempDir::new("platform-cred");
    let paths = isolated_paths(tmp.path());
    let platform = LinuxPlatform::with_paths(paths.clone());

    assert_eq!(
        platform.mpv_ipc.endpoint(),
        paths.mpv_ipc_socket().to_string_lossy()
    );
    assert!(platform
        .credential_store
        .load_sessdata()
        .unwrap()
        .is_empty());

    let fake_token = Sessdata::new("fake_test_token_value");
    platform
        .credential_store
        .save_sessdata(&fake_token)
        .unwrap();

    let env_path = platform.credential_store.path();
    let mode = fs::metadata(env_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let loaded = platform.credential_store.load_sessdata().unwrap();
    assert_eq!(loaded.expose(), "fake_test_token_value");
}

// ============================================================================
// 10. T13-1 审查修复测试：KDE 代理优先读 kioslaverc + DepChecker mpv 发现顺序对齐 CLI
// ============================================================================

#[test]
fn kde_desktop_reads_kioslaverc_before_gsettings_none_and_falls_back_when_unset() {
    let tmp = TempDir::new("kde-proxy-order");
    let kioslaverc = tmp.path().join("kioslaverc");

    // 模拟 KDE 机器上同时装有 gsettings 且 GNOME schema 返回 mode='none'
    let gsettings_none: Arc<dyn CommandRunner> = make_gsettings_runner(HashMap::from([(
        ("org.gnome.system.proxy", "mode"),
        "'none'",
    )]));

    // 1) KDE 手动代理：即使 gsettings mode='none'，仍必须读到 kioslaverc
    fs::write(
        &kioslaverc,
        "[Proxy Settings]\nProxyType=1\nhttpsProxy=http://127.0.0.1:7897\n",
    )
    .unwrap();
    let p_kde_manual =
        LinuxSystemProxy::with_runner(Arc::clone(&gsettings_none), kioslaverc.clone())
            .with_desktop_env(Some("KDE".to_string()));
    assert_eq!(
        p_kde_manual.raw_system_proxy().unwrap().as_deref(),
        Some("http://127.0.0.1:7897")
    );

    // 2) KDE PAC 代理（冒号分隔 XDG_CURRENT_DESKTOP）
    fs::write(
        &kioslaverc,
        "[Proxy Settings]\nProxyType=2\nProxy Config Script=http://proxy.kde.local/auto.pac\n",
    )
    .unwrap();
    let p_kde_pac = LinuxSystemProxy::with_runner(Arc::clone(&gsettings_none), kioslaverc.clone())
        .with_desktop_env(Some("ubuntu:KDE".to_string()));
    assert_eq!(
        p_kde_pac.raw_system_proxy().unwrap().as_deref(),
        Some("http://proxy.kde.local/auto.pac")
    );

    // 3) KDE 下 kioslaverc 为 ProxyType=0（无结论）时，回退 gsettings
    fs::write(&kioslaverc, "[Proxy Settings]\nProxyType=0\n").unwrap();
    let gsettings_manual = make_gsettings_runner(HashMap::from([
        (("org.gnome.system.proxy", "mode"), "'manual'"),
        (("org.gnome.system.proxy.https", "host"), "'127.0.0.1'"),
        (("org.gnome.system.proxy.https", "port"), "8118"),
        (
            ("org.gnome.system.proxy.http", "use-authentication"),
            "false",
        ),
    ]));
    let p_kde_fallback = LinuxSystemProxy::with_runner(gsettings_manual, kioslaverc)
        .with_desktop_env(Some("KDE".to_string()));
    assert_eq!(
        p_kde_fallback.raw_system_proxy().unwrap().as_deref(),
        Some("http://127.0.0.1:8118")
    );

    // 4) 非 KDE 桌面仍以 gsettings mode='none' 为权威结论，不被旧 kioslaverc 干扰
    let kioslaverc2 = tmp.path().join("kioslaverc-gnome");
    fs::write(
        &kioslaverc2,
        "[Proxy Settings]\nProxyType=1\nhttpProxy=http://127.0.0.1:9999\n",
    )
    .unwrap();
    let p_gnome = LinuxSystemProxy::with_runner(gsettings_none, kioslaverc2)
        .with_desktop_env(Some("ubuntu:GNOME".to_string()));
    assert_eq!(p_gnome.raw_system_proxy().unwrap(), None);
}

#[test]
fn dep_checker_mpv_discovery_aligns_with_cli_and_ignores_local_bin() {
    let tmp = TempDir::new("dep-mpv-align");
    let fake_home = tmp.path().join("home");
    let local_bin = fake_home.join(".local").join("bin");
    let path_bin = tmp.path().join("path-bin");
    let exe_dir = tmp.path().join("app-bin");
    let portable_dir = exe_dir.join("mpv-portable");
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&path_bin).unwrap();
    fs::create_dir_all(&portable_dir).unwrap();

    // 在 ~/.local/bin 和 PATH 两处同时放置不同版本的 mpv 与 yt-dlp
    let local_mpv = local_bin.join("mpv");
    let path_mpv = path_bin.join("mpv");
    let local_ytdlp = local_bin.join("yt-dlp");
    let path_ytdlp = path_bin.join("yt-dlp");

    write_executable_script(&local_mpv, "#!/bin/sh\necho 'mpv 0.34.0-local'\n");
    write_executable_script(&path_mpv, "#!/bin/sh\necho 'mpv 0.38.0-path'\n");
    write_executable_script(&local_ytdlp, "#!/bin/sh\necho '2025.02.01'\n");
    write_executable_script(&path_ytdlp, "#!/bin/sh\necho '2023.01.01'\n");

    let path_env = OsString::from(path_bin.as_os_str());
    let path_env_clone = path_env.clone();
    let checker = LinuxDepChecker::with_deps(
        Arc::new(ProcessCommandRunner::new()),
        move |k| (k == "PATH").then(|| path_env_clone.clone()),
        Some(fake_home.clone()),
        Duration::from_secs(2),
    );

    let rep = checker.check(&DepCheckRequest::default()).unwrap();
    let mpv_item = rep.items.iter().find(|i| i.id == "mpv").unwrap();
    let ytdlp_item = rep.items.iter().find(|i| i.id == "yt-dlp").unwrap();

    // mpv 必须命中 PATH（0.38.0-path），绝不命中 ~/.local/bin/mpv（0.34.0-local）
    assert!(mpv_item.ok, "expected PATH mpv ok: {}", mpv_item.detail);
    assert!(
        mpv_item.detail.contains(&path_mpv.display().to_string()),
        "mpv should pick PATH binary, got: {}",
        mpv_item.detail
    );
    // yt-dlp 保持认 ~/.local/bin/yt-dlp（2025.02.01）
    assert!(
        ytdlp_item.ok,
        "expected ~/.local/bin yt-dlp ok: {}",
        ytdlp_item.detail
    );
    assert!(
        ytdlp_item
            .detail
            .contains(&local_ytdlp.display().to_string()),
        "yt-dlp should keep ~/.local/bin precedence, got: {}",
        ytdlp_item.detail
    );

    // 若 exe 同级存在 mpv-portable/mpv，则优先于 PATH（对齐 CLI discover_mpv_executable）
    let portable_mpv = portable_dir.join("mpv");
    write_executable_script(&portable_mpv, "#!/bin/sh\necho 'mpv 0.39.0-portable'\n");
    let checker_portable = LinuxDepChecker::with_deps(
        Arc::new(ProcessCommandRunner::new()),
        move |k| (k == "PATH").then(|| path_env.clone()),
        Some(fake_home),
        Duration::from_secs(2),
    )
    .with_exe_dir(Some(exe_dir));

    let rep2 = checker_portable.check(&DepCheckRequest::default()).unwrap();
    let mpv_item2 = rep2.items.iter().find(|i| i.id == "mpv").unwrap();
    assert!(mpv_item2.ok);
    assert!(
        mpv_item2
            .detail
            .contains(&portable_mpv.display().to_string()),
        "mpv should prefer exe_dir/mpv-portable/mpv over PATH, got: {}",
        mpv_item2.detail
    );
}
