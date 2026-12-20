#![cfg(target_os = "linux")]

//! T13-3 真 mpv 集成测试（无头静音：`--vo=null --ao=null`）。
//!
//! 依赖外部 `mpv` 与 `ffmpeg`：任一不在 `PATH` 中则打印 `[SKIP]` 原因并提前返回，绝不假绿。
//! 验证：
//! 1. `set_episodes` 后 `switch_episode` 真发 `loadfile` 切过去（IPC 查询 `path` 证明）；
//! 2. `rust/config/scripts/bili-ipc.lua` 定义的 `client-message`（`bili-nav`）能被监听线程收到并触发切集
//!    （同时覆盖 IPC `script-message` 与真实 Lua 快捷键 `keypress Ctrl+Right`）；
//! 3. 短文件播完触发 `eof-reached` 自动连播下一集；
//! 4. 发送 `quit` 后 mpv 进程真正退出，监听线程及时停止且 IPC 端点释放。

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use biliyt_core::episode::Episode;
use biliyt_platform::linux::LinuxMpvIpc;
use biliyt_platform::{
    CoordinatorTimeouts, EpisodeController, MpvCommand, MpvIpc, ResolvedEpisodeStream,
    SwitchOutcome, SystemClock,
};
use serde_json::{json, Value};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "biliyt-mpv-real-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct MpvGuard {
    child: Child,
}

impl MpvGuard {
    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            thread::sleep(Duration::from_millis(25));
        }
        None
    }
}

impl Drop for MpvGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn tool_available(bin: &str, flag: &str) -> bool {
    Command::new(bin)
        .arg(flag)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn make_silent_wav(path: &Path, duration_secs: &str) {
    let status = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=8000:cl=mono",
            "-t",
            duration_secs,
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path)
        .status()
        .expect("failed to invoke ffmpeg");
    assert!(
        status.success(),
        "ffmpeg failed generating {}",
        path.display()
    );
}

fn query_mpv_path(sock: &Path) -> Option<String> {
    let mut stream = UnixStream::connect(sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let req_id = 9001u64;
    let payload = format!(
        "{}\n",
        json!({ "command": ["get_property", "path"], "request_id": req_id })
    );
    stream.write_all(payload.as_bytes()).ok()?;
    stream.flush().ok()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => {
                if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                    if val.get("request_id").and_then(Value::as_u64) == Some(req_id) {
                        return val.get("data").and_then(Value::as_str).map(String::from);
                    }
                }
            }
            Err(_) => return None,
        }
    }
    None
}

fn wait_mpv_path_eq(sock: &Path, expected: &Path, timeout: Duration) {
    let expected_str = expected.to_string_lossy();
    let deadline = Instant::now() + timeout;
    let mut last = None;
    while Instant::now() < deadline {
        if let Some(actual) = query_mpv_path(sock) {
            if actual == expected_str {
                return;
            }
            last = Some(actual);
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for mpv path to equal {expected_str}, last observed: {last:?}");
}

fn send_raw_ipc(sock: &Path, cmd: Value) {
    let mut stream = UnixStream::connect(sock).expect("connect mpv ipc socket");
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let payload = format!("{}\n", json!({ "command": cmd }));
    stream
        .write_all(payload.as_bytes())
        .expect("write mpv ipc cmd");
    stream.flush().expect("flush mpv ipc cmd");
}

fn make_episode(id: &str, title: &str) -> Episode {
    Episode {
        bvid: id.to_string(),
        cid: 0,
        title: title.to_string(),
    }
}

#[test]
fn real_mpv_switch_episode_lua_client_message_eof_autonext_and_quit() {
    if !tool_available("mpv", "--version") {
        eprintln!("[SKIP] mpv 不在 PATH，跳过真 mpv 集成测试（非假绿）");
        return;
    }
    if !tool_available("ffmpeg", "-version") {
        eprintln!("[SKIP] ffmpeg 不在 PATH，跳过真 mpv 集成测试（非假绿）");
        return;
    }

    let tmp = TempDir::new("e2e");
    let ep1 = tmp.path().join("ep1.wav");
    let ep2 = tmp.path().join("ep2.wav");
    let ep3 = tmp.path().join("ep3_short.wav");
    let ep4 = tmp.path().join("ep4.wav");
    let sock = tmp.path().join("bili-mpv-ipc.sock");
    let lua_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("config")
        .join("scripts")
        .join("bili-ipc.lua");
    assert!(
        lua_script.is_file(),
        "bili-ipc.lua not found: {}",
        lua_script.display()
    );

    // 生成纯静音 WAV：ep1/ep2/ep4 足够长防止误触发 EOF，ep3 为 0.5s 用于验证 EOF 连播
    make_silent_wav(&ep1, "30");
    make_silent_wav(&ep2, "30");
    make_silent_wav(&ep3, "0.5");
    make_silent_wav(&ep4, "30");

    let child = Command::new("mpv")
        .args([
            "--no-config",
            "--vo=null",
            "--ao=null",
            "--keep-open=yes",
            "--keep-open-pause=no",
            "--idle=yes",
        ])
        .arg(format!("--input-ipc-server={}", sock.display()))
        .arg(format!("--script={}", lua_script.display()))
        .arg(&ep1)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn real mpv");
    let mut mpv = MpvGuard { child };

    let ipc = Arc::new(LinuxMpvIpc::new(sock.to_string_lossy().into_owned()));
    let clock = Arc::new(SystemClock::new());
    let paths_map = [
        ("EP1".to_string(), ep1.clone()),
        ("EP2".to_string(), ep2.clone()),
        ("EP3".to_string(), ep3.clone()),
        ("EP4".to_string(), ep4.clone()),
    ];
    let resolver = Arc::new(move |ep: &Episode, _: Option<&()>| {
        let path = paths_map
            .iter()
            .find(|(id, _)| id == &ep.bvid)
            .map(|(_, p)| p.to_string_lossy().into_owned())
            .ok_or_else(|| format!("unknown episode {}", ep.bvid))?;
        Ok(ResolvedEpisodeStream {
            video_url: path,
            audio_url: None,
            video_desc: "silent-wav".to_string(),
            audio_desc: None,
        })
    });

    let timeouts = CoordinatorTimeouts {
        ipc_reconnect_interval: Duration::from_millis(100),
        ..CoordinatorTimeouts::default()
    };
    let controller = Arc::new(EpisodeController::new(
        ipc.clone(),
        clock,
        resolver,
        timeouts,
    ));
    controller.set_episodes(
        vec![
            make_episode("EP1", "第1集"),
            make_episode("EP2", "第2集"),
            make_episode("EP3", "第3集（短）"),
            make_episode("EP4", "第4集"),
        ],
        0,
        Some(()),
    );

    // 等待 mpv IPC socket 就绪并确认初始播放的是 ep1
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ready_deadline {
        if matches!(ipc.probe_endpoint(Duration::from_millis(200)), Ok(true)) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        matches!(ipc.probe_endpoint(Duration::from_millis(200)), Ok(true)),
        "mpv IPC socket did not become ready"
    );
    wait_mpv_path_eq(&sock, &ep1, Duration::from_secs(5));

    // 启动后台 IPC 事件监听线程，给足连接与 observe_property 生效余量
    let (ev_tx, ev_rx) = mpsc::channel::<SwitchOutcome>();
    let monitor = controller.start_ipc_monitor(move |outcome| {
        let _ = ev_tx.send(outcome);
    });
    thread::sleep(Duration::from_millis(350));

    // 1) switch_episode 真 loadfile 切到 ep2，IPC 查 path 证明
    match controller.switch_episode(1) {
        SwitchOutcome::Switched {
            target_index: 1,
            episode,
            ..
        } => assert_eq!(episode.bvid, "EP2"),
        other => panic!("expected Switched to index 1, got {other:?}"),
    }
    wait_mpv_path_eq(&sock, &ep2, Duration::from_secs(5));

    // 2a) IPC 发 script-message 触发 bili-nav prev，验证监听线程收到 client-message 并切回 ep1
    send_raw_ipc(&sock, json!(["script-message", "bili-nav", "prev"]));
    match ev_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(SwitchOutcome::Switched {
            target_index: 0,
            episode,
            ..
        }) => assert_eq!(episode.bvid, "EP1"),
        other => panic!("expected monitor Switched to index 0 via script-message, got {other:?}"),
    }
    wait_mpv_path_eq(&sock, &ep1, Duration::from_secs(5));

    // 2b) 触发 bili-ipc.lua 绑定的 Ctrl+Right 快捷键，验证 Lua 脚本本身发出 client-message 并切到 ep2
    send_raw_ipc(&sock, json!(["keypress", "Ctrl+Right"]));
    match ev_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(SwitchOutcome::Switched {
            target_index: 1,
            episode,
            ..
        }) => assert_eq!(episode.bvid, "EP2"),
        other => {
            panic!("expected monitor Switched to index 1 via Ctrl+Right lua binding, got {other:?}")
        }
    }
    wait_mpv_path_eq(&sock, &ep2, Duration::from_secs(5));

    // 3) 切到 0.5s 短文件 ep3，播完触发 eof-reached 自动连播到 ep4
    match controller.switch_episode(1) {
        SwitchOutcome::Switched {
            target_index: 2,
            episode,
            ..
        } => assert_eq!(episode.bvid, "EP3"),
        other => panic!("expected Switched to index 2 (short ep3), got {other:?}"),
    }
    match ev_rx.recv_timeout(Duration::from_secs(8)) {
        Ok(SwitchOutcome::Switched {
            target_index: 3,
            episode,
            ..
        }) => assert_eq!(episode.bvid, "EP4"),
        other => panic!("expected EOF auto-next Switched to index 3, got {other:?}"),
    }
    wait_mpv_path_eq(&sock, &ep4, Duration::from_secs(5));

    // 4) 发 quit 命令后 mpv 进程真退，监听线程 <= 1s 停机
    ipc.send_command(&MpvCommand::quit(), Duration::from_secs(2))
        .expect("send quit to mpv");
    let status = mpv
        .wait_exit(Duration::from_secs(5))
        .expect("mpv process did not exit after quit");
    assert!(
        status.success(),
        "mpv exited with non-zero status: {status}"
    );

    let t_stop = Instant::now();
    monitor.stop();
    let stop_elapsed = t_stop.elapsed();
    assert!(
        stop_elapsed < Duration::from_secs(1),
        "ipc monitor stop took too long after mpv quit: {stop_elapsed:?}"
    );
    assert!(
        matches!(ipc.probe_endpoint(Duration::from_millis(200)), Ok(false)),
        "mpv IPC endpoint should be gone after quit"
    );
}
