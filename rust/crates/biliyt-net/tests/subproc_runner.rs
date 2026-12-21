#[cfg(unix)]
mod unix_subproc_tests {
    use biliyt_core::mpv::{MpvLaunch, MpvMode, MPV_OUTPUT_TAIL_MAX};
    use biliyt_net::{
        discover_ytdlp_executable, discover_ytdlp_in, CancelToken, MpvProcess, MpvSpawnError,
        YtdlpConfig, YtdlpError, YtdlpRunner,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    static COUNTER: AtomicUsize = AtomicUsize::new(1);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "biliyt_net_test_{}_{}_{}",
                prefix,
                std::process::id(),
                id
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

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, body).expect("write fake script");
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    }

    #[test]
    fn ytdlp_runner_success_large_json_and_args() {
        let dir = TempDirGuard::new("ytdlp_ok");
        let args_log = dir.path().join("args.txt");
        let script = write_script(
            dir.path(),
            "fake-ytdlp",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
# Emit > 128 KiB JSON to verify pipe draining never deadlocks
python3 -c 'import json; print(json.dumps({{"id": "dQw4w9WgXcQ", "title": "Test", "pad": "x" * 150000}}))' 2>/dev/null || \
awk 'BEGIN {{ printf "{{\"id\":\"dQw4w9WgXcQ\",\"pad\":\""; for(i=0;i<150000;i++) printf "x"; print "\"}}" }}'
"#,
                args_log.display()
            ),
        );

        let runner = YtdlpRunner::new(&script);
        assert_eq!(
            discover_ytdlp_executable(Some(&script)).as_deref(),
            Some(script.as_path())
        );

        let json = runner
            .fetch_json(
                "https://youtu.be/dQw4w9WgXcQ",
                Some("socks5://127.0.0.1:1080"),
                &["--extractor-args", "youtube:player_client=android"],
            )
            .expect("ytdlp json should succeed");
        assert_eq!(json["id"], "dQw4w9WgXcQ");

        let recorded = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(
            lines,
            vec![
                "--no-warnings",
                "-J",
                "--no-playlist",
                "--socket-timeout",
                "8",
                "--proxy=socks5://127.0.0.1:1080",
                "--extractor-args",
                "youtube:player_client=android",
                "--",
                "https://youtu.be/dQw4w9WgXcQ",
            ]
        );
    }

    #[test]
    fn ytdlp_runner_bot_check_error_timeout_and_missing() {
        let dir = TempDirGuard::new("ytdlp_err");

        let bot_script = write_script(
            dir.path(),
            "fake-ytdlp-bot",
            r#"#!/bin/sh
echo "WARNING: something" >&2
echo "ERROR: [youtube] xyz: Sign in to confirm you're not a bot." >&2
exit 1
"#,
        );
        let err = YtdlpRunner::new(&bot_script)
            .fetch_json("https://youtu.be/xyz", None, &[])
            .unwrap_err();
        assert!(err.is_bot_check());
        assert!(matches!(err, YtdlpError::BotCheck { message } if message.contains("not a bot")));

        let fail_script = write_script(
            dir.path(),
            "fake-ytdlp-fail",
            r#"#!/bin/sh
echo "first warn" >&2
echo "  ERROR: HTTP Error 404: Not Found  " >&2
exit 2
"#,
        );
        let err2 = YtdlpRunner::new(&fail_script)
            .fetch_json("https://youtu.be/404", None, &[])
            .unwrap_err();
        assert!(!err2.is_bot_check());
        assert_eq!(
            err2,
            YtdlpError::ProcessFailed {
                code: 2,
                message: "ERROR: HTTP Error 404: Not Found".to_string()
            }
        );

        let slow_script = write_script(
            dir.path(),
            "fake-ytdlp-slow",
            r#"#!/bin/sh
sleep 3
echo '{"id":"late"}'
"#,
        );
        let mut cfg = YtdlpConfig::new(&slow_script);
        cfg.timeout = Duration::from_millis(120);
        let err3 = YtdlpRunner::with_config(cfg)
            .fetch_json("https://youtu.be/slow", None, &[])
            .unwrap_err();
        assert!(matches!(err3, YtdlpError::Timeout(_)));

        let missing = dir.path().join("no-such-ytdlp");
        let err4 = YtdlpRunner::new(&missing)
            .fetch_json("https://youtu.be/none", None, &[])
            .unwrap_err();
        assert!(matches!(err4, YtdlpError::NotFound(_)));
    }

    #[test]
    fn mpv_merged_pipe_drain_no_deadlock_and_early_exit() {
        let dir = TempDirGuard::new("mpv_drain");

        // 1) Flood both stdout & stderr (>128 KiB) + \r progress lines, exit 0
        let flood_script = write_script(
            dir.path(),
            "fake-mpv-flood",
            r#"#!/bin/sh
awk 'BEGIN {
    for (i = 1; i <= 120; i++) {
        printf "AV: 00:00:%02d / 00:05:00\r", i
        printf "info line %03d %01000d\n", i, i
        printf "stderr line %03d %01000d\n", i, i > "/dev/stderr"
    }
}'
exit 0
"#,
        );
        let proc = MpvProcess::spawn_raw_cmd(&[flood_script.to_string_lossy().into_owned()])
            .expect("spawn flood mpv");
        let exit = proc.wait().expect("wait flood mpv");
        assert_eq!(exit.exit_code, 0);
        assert!(exit.early_exit.is_none());
        assert_eq!(exit.tail.len(), MPV_OUTPUT_TAIL_MAX);
        assert!(!exit.tail.iter().any(|l| l.starts_with("AV:")));

        // 2) Early error exit across stdout + stderr -> EarlyExitReport
        let err_script = write_script(
            dir.path(),
            "fake-mpv-err",
            r#"#!/bin/sh
echo "Playing: https://youtu.be/abc"
echo "[ytdl_hook] ERROR: Sign in to confirm you're not a bot"
echo "Failed to recognize file format." >&2
exit 2
"#,
        );
        let exit_err = MpvProcess::spawn_raw_cmd(&[err_script.to_string_lossy().into_owned()])
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(exit_err.exit_code, 2);
        let rep = exit_err.early_exit.expect("early exit report expected");
        assert_eq!(rep.code_str, "2");
        assert_eq!(rep.err_lines.len(), 2);
        assert!(rep.summary.contains("ERROR: Sign in"));

        // 3) VO: initialized without error lines -> no false early exit error
        let vo_script = write_script(
            dir.path(),
            "fake-mpv-vo",
            r#"#!/bin/sh
echo "VO: [null] 64x64 yuv420p"
exit 1
"#,
        );
        let exit_vo = MpvProcess::spawn_raw_cmd(&[vo_script.to_string_lossy().into_owned()])
            .unwrap()
            .wait()
            .unwrap();
        assert!(exit_vo.early_exit.is_none());
    }

    #[test]
    fn mpv_log_file_respects_caller_and_raw_cmd_rejects() {
        let dir = TempDirGuard::new("mpv_log_file");
        let args_log = dir.path().join("mpv_args.txt");
        let script = write_script(
            dir.path(),
            "fake-mpv-args",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
exit 0
"#,
                args_log.display()
            ),
        );

        // log_file = None -> argv must NOT contain --log-file
        let launch_silent = MpvLaunch {
            player: script.to_string_lossy().into_owned(),
            url: "https://cdn.example/v.m4s".into(),
            title: "Test".into(),
            config_dir: "/tmp/conf".into(),
            ipc: "/tmp/mpv.sock".into(),
            log_file: None,
            lua_script: None,
            extra_scripts: Vec::new(),
            mode: MpvMode::BiliDirect {
                sessdata: "FAKE_SESSDATA_NO_LOG".into(),
                audio_url: None,
            },
        };
        let exit = MpvProcess::spawn(&launch_silent).unwrap().wait().unwrap();
        assert_eq!(exit.exit_code, 0);
        let recorded = fs::read_to_string(&args_log).unwrap();
        assert!(!recorded.contains("--log-file"));

        // log_file = Some(...) -> argv passes --log-file=... through (dev mode)
        let mut launch_dev = launch_silent;
        launch_dev.log_file = Some("/tmp/dev-mpv.log".into());
        let exit_dev = MpvProcess::spawn(&launch_dev).unwrap().wait().unwrap();
        assert_eq!(exit_dev.exit_code, 0);
        let recorded_dev = fs::read_to_string(&args_log).unwrap();
        assert!(recorded_dev
            .lines()
            .any(|l| l == "--log-file=/tmp/dev-mpv.log"));

        // Direct raw command containing --log-file must still be rejected
        let raw_err = MpvProcess::spawn_raw_cmd(&[
            script.to_string_lossy().into_owned(),
            "--log-file=/tmp/bad.log".into(),
        ])
        .unwrap_err();
        assert!(matches!(raw_err, MpvSpawnError(_)));
    }

    #[test]
    fn discover_ytdlp_portable_priority_and_strict_explicit() {
        let dir = TempDirGuard::new("ytdlp_discover");
        let exe_dir = dir.path().join("exe");
        let portable_dir = exe_dir.join("mpv-portable");
        let home_dir = dir.path().join("home");
        let home_bin = home_dir.join(".local/bin");
        let path_dir = dir.path().join("sysbin");
        fs::create_dir_all(&portable_dir).unwrap();
        fs::create_dir_all(&home_bin).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let explicit_ok = dir.path().join("explicit-yt-dlp");
        let env_ok = dir.path().join("env-yt-dlp");
        let portable = portable_dir.join("yt-dlp");
        let sibling = exe_dir.join("yt-dlp");
        let home_yt = home_bin.join("yt-dlp");
        let path_yt = path_dir.join("yt-dlp");
        for f in [
            &explicit_ok,
            &env_ok,
            &portable,
            &sibling,
            &home_yt,
            &path_yt,
        ] {
            fs::write(f, "#!/bin/sh\n").unwrap();
        }
        let path_var = path_dir.as_os_str();

        // 显式路径不存在：严格返回 None，不回退
        let missing = dir.path().join("no-such-ytdlp");
        assert_eq!(
            discover_ytdlp_in(
                Some(&missing),
                Some(&env_ok),
                Some(&exe_dir),
                Some(&home_dir),
                Some(path_var),
            ),
            None
        );
        // 环境变量路径不存在：严格返回 None，不回退
        assert_eq!(
            discover_ytdlp_in(
                None,
                Some(&missing),
                Some(&exe_dir),
                Some(&home_dir),
                Some(path_var),
            ),
            None
        );
        // 优先级：explicit > env > mpv-portable > sibling > ~/.local/bin > PATH
        assert_eq!(
            discover_ytdlp_in(
                Some(&explicit_ok),
                Some(&env_ok),
                Some(&exe_dir),
                Some(&home_dir),
                Some(path_var)
            ),
            Some(explicit_ok)
        );
        assert_eq!(
            discover_ytdlp_in(
                None,
                Some(&env_ok),
                Some(&exe_dir),
                Some(&home_dir),
                Some(path_var)
            ),
            Some(env_ok)
        );
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), Some(&home_dir), Some(path_var)),
            Some(portable.clone())
        );
        fs::remove_file(&portable).unwrap();
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), Some(&home_dir), Some(path_var)),
            Some(sibling.clone())
        );
        fs::remove_file(&sibling).unwrap();
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), Some(&home_dir), Some(path_var)),
            Some(home_yt.clone())
        );
        fs::remove_file(&home_yt).unwrap();
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), Some(&home_dir), Some(path_var)),
            Some(path_yt)
        );
    }

    #[test]
    fn grandchild_holding_pipes_does_not_hang_ytdlp_or_mpv() {
        let dir = TempDirGuard::new("grandchild_pipes");

        // 1) yt-dlp: grandchild sleeps holding stdout/stderr while parent exits after emitting JSON
        let ytdlp_bg_exit = write_script(
            dir.path(),
            "fake-ytdlp-grandchild-ok",
            r#"#!/bin/sh
sleep 5 &
echo '{"id":"fast_exit"}'
exit 0
"#,
        );
        let t0 = Instant::now();
        let val = YtdlpRunner::new(&ytdlp_bg_exit)
            .fetch_json("https://youtu.be/fast", None, &[])
            .expect("should preserve JSON already read before join timeout");
        let elapsed_ok = t0.elapsed();
        assert_eq!(val["id"], "fast_exit");
        assert!(
            elapsed_ok < Duration::from_secs(3),
            "ytdlp fetch_json blocked waiting for grandchild: {elapsed_ok:?}"
        );

        // 2) yt-dlp: timeout kills direct child while grandchild holds stdout/stderr for 5s
        let ytdlp_bg_timeout = write_script(
            dir.path(),
            "fake-ytdlp-grandchild-timeout",
            r#"#!/bin/sh
sleep 5 &
sleep 5
"#,
        );
        let mut cfg = YtdlpConfig::new(&ytdlp_bg_timeout);
        cfg.timeout = Duration::from_millis(120);
        let t1 = Instant::now();
        let err = YtdlpRunner::with_config(cfg)
            .fetch_json("https://youtu.be/slow", None, &[])
            .unwrap_err();
        let elapsed_to = t1.elapsed();
        assert!(matches!(err, YtdlpError::Timeout(_)));
        assert!(
            elapsed_to < Duration::from_secs(3),
            "ytdlp timeout blocked waiting for grandchild: {elapsed_to:?}"
        );

        // 3) mpv: grandchild holds merged stdout/stderr for 5s after parent exits
        let mpv_bg = write_script(
            dir.path(),
            "fake-mpv-grandchild",
            r#"#!/bin/sh
sleep 5 &
echo "Playing: quick.mp4"
exit 0
"#,
        );
        let t2 = Instant::now();
        let exit = MpvProcess::spawn_raw_cmd(&[mpv_bg.to_string_lossy().into_owned()])
            .unwrap()
            .wait()
            .unwrap();
        let elapsed_mpv = t2.elapsed();
        assert_eq!(exit.exit_code, 0);
        assert!(exit.tail.iter().any(|l| l.contains("Playing: quick.mp4")));
        assert!(
            elapsed_mpv < Duration::from_secs(3),
            "mpv wait blocked waiting for grandchild: {elapsed_mpv:?}"
        );
    }

    fn pid_is_alive_non_zombie(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signal 0 仅探测进程存在性，不发送真实信号。
        if unsafe { kill(pid, 0) } != 0 {
            return false;
        }
        let stat_path = format!("/proc/{pid}/stat");
        if let Ok(stat) = fs::read_to_string(stat_path) {
            if let Some(pos) = stat.rfind(')') {
                if let Some(state) = stat[pos + 1..].trim_start().chars().next() {
                    if state == 'Z' {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn wait_pid_file(path: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(s) = fs::read_to_string(path) {
                if let Ok(pid) = s.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pidfile {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_dead(pid: i32, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while pid_is_alive_non_zombie(pid) {
            assert!(
                Instant::now() < deadline,
                "{label} (pid={pid}) is still alive after kill"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn ytdlp_cancel_and_timeout_kill_process_tree_including_grandchild() {
        let dir = TempDirGuard::new("ytdlp_kill_tree");

        // 1) 取消路径：假脚本派孙进程 sleep 30，写下父/孙 pid，然后自己挂住
        let child_pid_file = dir.path().join("child.pid");
        let grand_pid_file = dir.path().join("grand.pid");
        let script = write_script(
            dir.path(),
            "fake-ytdlp-tree-cancel",
            &format!(
                r#"#!/bin/sh
echo $$ > '{child}'
sleep 30 &
echo $! > '{grand}'
sleep 30
"#,
                child = child_pid_file.display(),
                grand = grand_pid_file.display()
            ),
        );

        let token = CancelToken::new();
        let token_for_trigger = token.clone();
        let mut cfg = YtdlpConfig::new(&script);
        cfg.timeout = Duration::from_secs(20);
        cfg.cancel_token = Some(token);

        let handle = std::thread::spawn(move || {
            YtdlpRunner::with_config(cfg).fetch_json("https://youtu.be/cancel", None, &[])
        });

        let child_pid = wait_pid_file(&child_pid_file);
        let grand_pid = wait_pid_file(&grand_pid_file);
        assert!(pid_is_alive_non_zombie(child_pid));
        assert!(pid_is_alive_non_zombie(grand_pid));

        let t0 = Instant::now();
        token_for_trigger.cancel();
        let err = handle.join().unwrap().unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(err, YtdlpError::Cancelled);
        assert!(
            elapsed < Duration::from_secs(2),
            "cancel took too long: {elapsed:?}"
        );
        wait_dead(child_pid, "yt-dlp child");
        wait_dead(grand_pid, "yt-dlp grandchild");

        // 2) 带令牌的超时路径：同样按进程组清退子进程与孙进程
        let child_pid_file2 = dir.path().join("child_to.pid");
        let grand_pid_file2 = dir.path().join("grand_to.pid");
        let script_to = write_script(
            dir.path(),
            "fake-ytdlp-tree-timeout",
            &format!(
                r#"#!/bin/sh
echo $$ > '{child}'
sleep 30 &
echo $! > '{grand}'
sleep 30
"#,
                child = child_pid_file2.display(),
                grand = grand_pid_file2.display()
            ),
        );

        let mut cfg2 = YtdlpConfig::new(&script_to);
        cfg2.timeout = Duration::from_millis(200);
        cfg2.cancel_token = Some(CancelToken::new());
        let t1 = Instant::now();
        let err2 = YtdlpRunner::with_config(cfg2)
            .fetch_json("https://youtu.be/timeout", None, &[])
            .unwrap_err();
        assert!(matches!(err2, YtdlpError::Timeout(_)));
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "timeout kill tree took too long: {:?}",
            t1.elapsed()
        );
        let child_pid2 = wait_pid_file(&child_pid_file2);
        let grand_pid2 = wait_pid_file(&grand_pid_file2);
        wait_dead(child_pid2, "yt-dlp timeout child");
        wait_dead(grand_pid2, "yt-dlp timeout grandchild");
    }
}

#[cfg(windows)]
mod windows_subproc_tests {
    use biliyt_core::mpv::{MpvLaunch, MpvMode, MPV_OUTPUT_TAIL_MAX};
    use biliyt_net::{
        discover_ytdlp_executable, discover_ytdlp_in, CancelToken, MpvProcess, MpvSpawnError,
        YtdlpConfig, YtdlpError, YtdlpRunner,
    };
    use std::env;
    use std::ffi::c_void;
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use std::thread;
    use std::time::{Duration, Instant};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x0000_1000;
    const PROCESS_TERMINATE: u32 = 0x0000_0001;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut c_void;
        fn GetExitCodeProcess(hProcess: *mut c_void, lpExitCode: *mut u32) -> i32;
        fn TerminateProcess(hProcess: *mut c_void, uExitCode: u32) -> i32;
        fn CloseHandle(hObject: *mut c_void) -> i32;
    }

    static COUNTER: AtomicUsize = AtomicUsize::new(1);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = env::temp_dir().join(format!(
                "biliyt_net_win_test_{}_{}_{}",
                prefix,
                std::process::id(),
                id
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

    fn is_pid_alive(pid: u32) -> bool {
        // SAFETY: 仅查询指定测试自拉子进程的存活状态，并立即关闭句柄。
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok != 0 && code == STILL_ACTIVE
        }
    }

    fn kill_test_pid(pid: u32) {
        // SAFETY: 仅终止本测试显式记录并启动的测试孙进程。
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }

    fn read_pid_file(path: &Path, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(s) = fs::read_to_string(path) {
                if let Ok(pid) = s.trim().parse::<u32>() {
                    return Some(pid);
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    /// 现编一次原生 Rust 测试助手 exe（规避 `.cmd` 参数转义与进程树问题），行为完全由命令行参数切换，
    /// 不改进程级环境变量，确保并行测试互不干扰。
    fn win_helper_exe() -> &'static Path {
        static HELPER: OnceLock<PathBuf> = OnceLock::new();
        HELPER
            .get_or_init(|| {
                let dir = env::temp_dir().join(format!(
                    "biliyt_net_win_helper_{}",
                    std::process::id()
                ));
                fs::create_dir_all(&dir).expect("create win helper build dir");
                let src_path = dir.join("win_subproc_helper.rs");
                let exe_path = dir.join("win_subproc_helper.exe");

                let src = r##"
use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::{self, Write};
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::Duration;

#[link(name = "kernel32")]
extern "system" {
    fn GetConsoleWindow() -> *mut c_void;
}

fn find_opt(args: &[String], prefix: &str) -> Option<String> {
    args.iter()
        .find_map(|a| a.strip_prefix(prefix).map(ToString::to_string))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    if let Some(log_path) = find_opt(&args, "--log-args=") {
        let _ = fs::write(log_path, args.join("\n"));
    }
    if let Some(pid_path) = find_opt(&args, "--pid-file=") {
        let _ = fs::write(pid_path, process::id().to_string());
    }

    let mode = find_opt(&args, "--mode=")
        .or_else(|| args.first().cloned())
        .unwrap_or_default();

    match mode.as_str() {
        "ytdlp-large-json" => {
            let pad = "x".repeat(150_000);
            println!(r#"{{"id":"dQw4w9WgXcQ","title":"Test","pad":"{pad}"}}"#);
        }
        "ytdlp-bot" => {
            eprintln!("WARNING: something");
            eprintln!("ERROR: [youtube] xyz: Sign in to confirm you're not a bot.");
            process::exit(1);
        }
        "ytdlp-fail" => {
            eprintln!("first warn");
            eprintln!("  ERROR: HTTP Error 404: Not Found  ");
            process::exit(2);
        }
        "ytdlp-slow" => {
            thread::sleep(Duration::from_secs(10));
            println!(r#"{{"id":"late"}}"#);
        }
        "ytdlp-grandchild-ok" => {
            // Windows 上 Stdio::inherit() 会把父进程匿名管道写端以可继承句柄传给孙进程，
            // 从而真实复现「直接子进程已退出但孙进程继续握住 stdout/stderr 管道」的场景。
            let exe = env::current_exe().unwrap();
            let child = Command::new(exe)
                .arg("--mode=grandchild-sleep")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn grandchild");
            if let Some(gc_path) = find_opt(&args, "--gc-pid-file=") {
                let _ = fs::write(gc_path, child.id().to_string());
            }
            println!(r#"{{"id":"fast_exit"}}"#);
            let _ = io::stdout().flush();
        }
        "ytdlp-grandchild-timeout" => {
            let exe = env::current_exe().unwrap();
            let child = Command::new(exe)
                .arg("--mode=grandchild-sleep")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn grandchild");
            if let Some(gc_path) = find_opt(&args, "--gc-pid-file=") {
                let _ = fs::write(gc_path, child.id().to_string());
            }
            thread::sleep(Duration::from_secs(10));
        }
        "mpv-flood" => {
            let pad = "0".repeat(1000);
            let mut out = io::stdout();
            let mut err = io::stderr();
            for i in 1..=120 {
                let _ = write!(out, "AV: 00:00:{i:02} / 00:05:00\r");
                let _ = writeln!(out, "info line {i:03} {pad}");
                let _ = writeln!(err, "stderr line {i:03} {pad}");
            }
            let _ = out.flush();
            let _ = err.flush();
        }
        "mpv-early-err" => {
            println!("Playing: https://youtu.be/abc");
            println!("[ytdl_hook] ERROR: Sign in to confirm you're not a bot");
            eprintln!("Failed to recognize file format.");
            process::exit(2);
        }
        "mpv-vo-ok" => {
            println!("VO: [null] 64x64 yuv420p");
            process::exit(1);
        }
        "mpv-log-args" => {
            // 参数已在开头写入 --log-args= 指定文件
        }
        "mpv-grandchild" => {
            let exe = env::current_exe().unwrap();
            let child = Command::new(exe)
                .arg("--mode=grandchild-sleep")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn mpv grandchild");
            if let Some(gc_path) = find_opt(&args, "--gc-pid-file=") {
                let _ = fs::write(gc_path, child.id().to_string());
            }
            println!("Playing: quick.mp4");
            let _ = io::stdout().flush();
        }
        "grandchild-sleep" => {
            thread::sleep(Duration::from_secs(5));
        }
        "console-check-json" => {
            // SAFETY: GetConsoleWindow() 无前提条件，返回当前进程关联控制台窗口句柄（无窗口时为 NULL）。
            let hwnd = unsafe { GetConsoleWindow() };
            let has_console = if hwnd.is_null() { 0 } else { 1 };
            println!(r#"{{"has_console":{has_console}}}"#);
        }
        "console-check-mpv" => {
            // SAFETY: GetConsoleWindow() 无前提条件。
            let hwnd = unsafe { GetConsoleWindow() };
            let has_console = if hwnd.is_null() { 0 } else { 1 };
            println!("has_console={has_console}");
        }
        _ => {}
    }
}
"##;
                fs::write(&src_path, src).expect("write win_subproc_helper.rs");
                let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
                let out = Command::new(rustc)
                    .arg("--edition=2021")
                    .arg(&src_path)
                    .arg("-o")
                    .arg(&exe_path)
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                    .expect("run rustc to compile win_subproc_helper");
                assert!(
                    out.status.success(),
                    "rustc failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                exe_path
            })
            .as_path()
    }

    #[test]
    fn ytdlp_runner_success_large_json_and_args() {
        let dir = TempDirGuard::new("ytdlp_ok");
        let args_log = dir.path().join("args.txt");
        let helper = win_helper_exe();

        let runner = YtdlpRunner::new(helper);
        assert_eq!(
            discover_ytdlp_executable(Some(helper)).as_deref(),
            Some(helper)
        );

        let log_arg = format!("--log-args={}", args_log.display());
        let json = runner
            .fetch_json(
                "https://youtu.be/dQw4w9WgXcQ",
                Some("socks5://127.0.0.1:1080"),
                &[
                    "--mode=ytdlp-large-json",
                    &log_arg,
                    "--extractor-args",
                    "youtube:player_client=android",
                ],
            )
            .expect("ytdlp large json should succeed");
        assert_eq!(json["id"], "dQw4w9WgXcQ");
        assert_eq!(json["pad"].as_str().unwrap().len(), 150_000);

        let recorded = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(
            lines,
            vec![
                "--no-warnings",
                "-J",
                "--no-playlist",
                "--socket-timeout",
                "8",
                "--proxy=socks5://127.0.0.1:1080",
                "--mode=ytdlp-large-json",
                log_arg.as_str(),
                "--extractor-args",
                "youtube:player_client=android",
                "--",
                "https://youtu.be/dQw4w9WgXcQ",
            ]
        );
    }

    #[test]
    fn ytdlp_runner_bot_check_error_timeout_kill_and_missing() {
        let dir = TempDirGuard::new("ytdlp_err");
        let helper = win_helper_exe();

        // 1) bot-check stderr
        let err = YtdlpRunner::new(helper)
            .fetch_json("https://youtu.be/xyz", None, &["--mode=ytdlp-bot"])
            .unwrap_err();
        assert!(err.is_bot_check());
        assert!(matches!(err, YtdlpError::BotCheck { message } if message.contains("not a bot")));

        // 2) 非零退出错误行提取
        let err2 = YtdlpRunner::new(helper)
            .fetch_json("https://youtu.be/404", None, &["--mode=ytdlp-fail"])
            .unwrap_err();
        assert!(!err2.is_bot_check());
        assert_eq!(
            err2,
            YtdlpError::ProcessFailed {
                code: 2,
                message: "ERROR: HTTP Error 404: Not Found".to_string()
            }
        );

        // 3) 超时强杀：runner 在时限+兜底内返回，且确认子进程真的死亡
        let pid_file = dir.path().join("slow.pid");
        let pid_arg = format!("--pid-file={}", pid_file.display());
        let mut cfg = YtdlpConfig::new(helper);
        cfg.timeout = Duration::from_millis(200);
        let t0 = Instant::now();
        let err3 = YtdlpRunner::with_config(cfg)
            .fetch_json(
                "https://youtu.be/slow",
                None,
                &["--mode=ytdlp-slow", &pid_arg],
            )
            .unwrap_err();
        let elapsed = t0.elapsed();
        assert!(matches!(err3, YtdlpError::Timeout(_)));
        assert!(
            elapsed < Duration::from_secs(3),
            "ytdlp timeout exceeded budget: {elapsed:?}"
        );
        if let Some(pid) = read_pid_file(&pid_file, Duration::from_millis(100)) {
            assert!(
                !is_pid_alive(pid),
                "timed-out ytdlp child (pid={pid}) must be dead after runner returns"
            );
        }

        // 4) 缺失可执行文件
        let missing = dir.path().join("no-such-ytdlp.exe");
        let err4 = YtdlpRunner::new(&missing)
            .fetch_json("https://youtu.be/none", None, &[])
            .unwrap_err();
        assert!(matches!(err4, YtdlpError::NotFound(_)));
    }

    #[test]
    fn mpv_merged_pipe_drain_no_deadlock_and_early_exit() {
        let helper = win_helper_exe().to_string_lossy().into_owned();

        // 1) stdout + stderr 狂写 (>240 KiB) + \r 进度行，不死锁、过滤 AV: 且 tail 封顶
        let proc = MpvProcess::spawn_raw_cmd(&[helper.clone(), "--mode=mpv-flood".into()])
            .expect("spawn flood mpv");
        let exit = proc.wait().expect("wait flood mpv");
        assert_eq!(exit.exit_code, 0);
        assert!(exit.early_exit.is_none());
        assert_eq!(exit.tail.len(), MPV_OUTPUT_TAIL_MAX);
        assert!(!exit.tail.iter().any(|l| l.starts_with("AV:")));

        // 2) stdout + stderr 早期报错退出
        let exit_err = MpvProcess::spawn_raw_cmd(&[helper.clone(), "--mode=mpv-early-err".into()])
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(exit_err.exit_code, 2);
        let rep = exit_err.early_exit.expect("early exit report expected");
        assert_eq!(rep.code_str, "2");
        assert_eq!(rep.err_lines.len(), 2);
        assert!(rep.summary.contains("ERROR: Sign in"));

        // 3) 已出现 VO: 且无错误行不误报
        let exit_vo = MpvProcess::spawn_raw_cmd(&[helper, "--mode=mpv-vo-ok".into()])
            .unwrap()
            .wait()
            .unwrap();
        assert!(exit_vo.early_exit.is_none());
    }

    #[test]
    fn mpv_log_file_respects_caller_and_raw_cmd_rejects() {
        let dir = TempDirGuard::new("mpv_log_file");
        let args_log = dir.path().join("mpv_args.txt");
        let helper = win_helper_exe().to_string_lossy().into_owned();

        // log_file = None -> 不含 --log-file
        let launch_silent = MpvLaunch {
            player: helper.clone(),
            url: format!("--log-args={}", args_log.display()),
            title: "Test".into(),
            config_dir: r"C:\tmp\conf".into(),
            ipc: r"\\.\pipe\bili-mpv-ipc-test".into(),
            log_file: None,
            lua_script: None,
            extra_scripts: Vec::new(),
            mode: MpvMode::BiliDirect {
                sessdata: "FAKE_SESSDATA_NO_LOG".into(),
                audio_url: None,
            },
        };
        let exit = MpvProcess::spawn(&launch_silent).unwrap().wait().unwrap();
        assert_eq!(exit.exit_code, 0);
        let recorded = fs::read_to_string(&args_log).unwrap();
        assert!(!recorded.contains("--log-file"));

        // log_file = Some(...) -> 开发态透传 --log-file=...
        let mut launch_dev = launch_silent;
        launch_dev.log_file = Some(r"C:\tmp\dev-mpv.log".into());
        let exit_dev = MpvProcess::spawn(&launch_dev).unwrap().wait().unwrap();
        assert_eq!(exit_dev.exit_code, 0);
        let recorded_dev = fs::read_to_string(&args_log).unwrap();
        assert!(recorded_dev
            .lines()
            .any(|l| l == r"--log-file=C:\tmp\dev-mpv.log"));

        // spawn_raw_cmd 仍强制拦截 --log-file
        let raw_err =
            MpvProcess::spawn_raw_cmd(&[helper, r"--log-file=C:\tmp\bad.log".into()]).unwrap_err();
        assert!(matches!(raw_err, MpvSpawnError(_)));
    }

    #[test]
    fn discover_ytdlp_portable_priority_and_strict_explicit() {
        let dir = TempDirGuard::new("ytdlp_discover");
        let exe_dir = dir.path().join("exe");
        let portable_dir = exe_dir.join("mpv-portable");
        let path_dir = dir.path().join("sysbin");
        fs::create_dir_all(&portable_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let explicit_ok = dir.path().join("explicit-yt-dlp.exe");
        let env_ok = dir.path().join("env-yt-dlp.exe");
        let portable = portable_dir.join("yt-dlp.exe");
        let sibling = exe_dir.join("yt-dlp.exe");
        let path_yt = path_dir.join("yt-dlp.exe");
        for f in [&explicit_ok, &env_ok, &portable, &sibling, &path_yt] {
            fs::write(f, b"").unwrap();
        }
        let path_var = path_dir.as_os_str();

        // 显式路径 / 环境变量路径不存在：严格返 None，不回退
        let missing = dir.path().join("no-such-ytdlp.exe");
        assert_eq!(
            discover_ytdlp_in(
                Some(&missing),
                Some(&env_ok),
                Some(&exe_dir),
                None,
                Some(path_var)
            ),
            None
        );
        assert_eq!(
            discover_ytdlp_in(None, Some(&missing), Some(&exe_dir), None, Some(path_var)),
            None
        );
        // 优先级：explicit > env > mpv-portable > sibling > PATH
        assert_eq!(
            discover_ytdlp_in(
                Some(&explicit_ok),
                Some(&env_ok),
                Some(&exe_dir),
                None,
                Some(path_var)
            ),
            Some(explicit_ok)
        );
        assert_eq!(
            discover_ytdlp_in(None, Some(&env_ok), Some(&exe_dir), None, Some(path_var)),
            Some(env_ok)
        );
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), None, Some(path_var)),
            Some(portable.clone())
        );
        fs::remove_file(&portable).unwrap();
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), None, Some(path_var)),
            Some(sibling.clone())
        );
        fs::remove_file(&sibling).unwrap();
        assert_eq!(
            discover_ytdlp_in(None, None, Some(&exe_dir), None, Some(path_var)),
            Some(path_yt)
        );
    }

    #[test]
    fn grandchild_holding_pipes_does_not_hang_ytdlp_or_mpv() {
        let dir = TempDirGuard::new("grandchild_pipes");
        let helper = win_helper_exe();

        // 1) yt-dlp 正常退出但孙进程通过 Stdio::inherit() 继承并握住 stdout/stderr 管道 5 秒
        let gc1_file = dir.path().join("gc1.pid");
        let gc1_arg = format!("--gc-pid-file={}", gc1_file.display());
        let t0 = Instant::now();
        let val = YtdlpRunner::new(helper)
            .fetch_json(
                "https://youtu.be/fast",
                None,
                &["--mode=ytdlp-grandchild-ok", &gc1_arg],
            )
            .expect("should preserve JSON already read before pipe join timeout");
        let elapsed_ok = t0.elapsed();
        let gc1_pid = read_pid_file(&gc1_file, Duration::from_millis(100));
        if let Some(pid) = gc1_pid {
            kill_test_pid(pid);
        }
        assert_eq!(val["id"], "fast_exit");
        assert!(
            elapsed_ok < Duration::from_secs(3),
            "ytdlp fetch_json blocked waiting for grandchild: {elapsed_ok:?}"
        );

        // 2) yt-dlp 超时强杀直接子进程，孙进程仍握管 5 秒
        let gc2_file = dir.path().join("gc2.pid");
        let gc2_arg = format!("--gc-pid-file={}", gc2_file.display());
        let mut cfg = YtdlpConfig::new(helper);
        cfg.timeout = Duration::from_millis(180);
        let t1 = Instant::now();
        let err = YtdlpRunner::with_config(cfg)
            .fetch_json(
                "https://youtu.be/slow",
                None,
                &["--mode=ytdlp-grandchild-timeout", &gc2_arg],
            )
            .unwrap_err();
        let elapsed_to = t1.elapsed();
        if let Some(pid) = read_pid_file(&gc2_file, Duration::from_millis(100)) {
            kill_test_pid(pid);
        }
        assert!(matches!(err, YtdlpError::Timeout(_)));
        assert!(
            elapsed_to < Duration::from_secs(3),
            "ytdlp timeout blocked waiting for grandchild: {elapsed_to:?}"
        );

        // 3) mpv 退出但孙进程继承合并管道写端 5 秒
        let gc3_file = dir.path().join("gc3.pid");
        let gc3_arg = format!("--gc-pid-file={}", gc3_file.display());
        let t2 = Instant::now();
        let exit = MpvProcess::spawn_raw_cmd(&[
            helper.to_string_lossy().into_owned(),
            "--mode=mpv-grandchild".into(),
            gc3_arg,
        ])
        .unwrap()
        .wait()
        .unwrap();
        let elapsed_mpv = t2.elapsed();
        if let Some(pid) = read_pid_file(&gc3_file, Duration::from_millis(100)) {
            kill_test_pid(pid);
        }
        assert_eq!(exit.exit_code, 0);
        assert!(exit.tail.iter().any(|l| l.contains("Playing: quick.mp4")));
        assert!(
            elapsed_mpv < Duration::from_secs(3),
            "mpv wait blocked waiting for grandchild: {elapsed_mpv:?}"
        );
    }

    #[test]
    fn create_no_window_suppresses_console_window() {
        // 说明：在交互式终端会话下运行，CREATE_NO_WINDOW 阻止子进程继承/创建控制台窗口，
        // 故 GetConsoleWindow() 必为 NULL；若审查者在无头 SSH / Session 0 中复跑，父进程本来就无控制台窗口，
        // GetConsoleWindow() 同样返回 NULL（该测试两边均可通过，但无头会话下无法单独区分「无窗口继承」与「CREATE_NO_WINDOW 生效」）。
        let helper = win_helper_exe();

        let json = YtdlpRunner::new(helper)
            .fetch_json(
                "https://youtu.be/noconsole",
                None,
                &["--mode=console-check-json"],
            )
            .expect("ytdlp console check should succeed");
        assert_eq!(
            json["has_console"], 0,
            "yt-dlp child must not have a console window (CREATE_NO_WINDOW)"
        );

        let exit = MpvProcess::spawn_raw_cmd(&[
            helper.to_string_lossy().into_owned(),
            "--mode=console-check-mpv".into(),
        ])
        .unwrap()
        .wait()
        .unwrap();
        assert_eq!(exit.exit_code, 0);
        assert!(
            exit.tail.iter().any(|l| l == "has_console=0"),
            "mpv child must not have a console window (CREATE_NO_WINDOW), tail={:?}",
            exit.tail
        );
    }

    struct PidCleanupGuard {
        token: CancelToken,
        pids: [Option<u32>; 2],
    }

    impl Drop for PidCleanupGuard {
        fn drop(&mut self) {
            self.token.cancel();
            for pid in self.pids.into_iter().flatten() {
                if is_pid_alive(pid) {
                    kill_test_pid(pid);
                }
            }
        }
    }

    fn wait_pid_dead(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while is_pid_alive(pid) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn ytdlp_cancel_kills_process_tree_including_grandchild() {
        let dir = TempDirGuard::new("ytdlp_cancel_tree");
        let helper = win_helper_exe();
        let pid_file = dir.path().join("child.pid");
        let gc_file = dir.path().join("gc.pid");
        let pid_arg = format!("--pid-file={}", pid_file.display());
        let gc_arg = format!("--gc-pid-file={}", gc_file.display());

        let token = CancelToken::new();
        let mut guard = PidCleanupGuard {
            token: token.clone(),
            pids: [None, None],
        };

        let mut cfg = YtdlpConfig::new(helper);
        cfg.timeout = Duration::from_secs(20);
        cfg.cancel_token = Some(token.clone());

        let handle = thread::spawn(move || {
            YtdlpRunner::with_config(cfg).fetch_json(
                "https://youtu.be/cancel",
                None,
                &["--mode=ytdlp-grandchild-timeout", &pid_arg, &gc_arg],
            )
        });

        let child_pid =
            read_pid_file(&pid_file, Duration::from_secs(3)).expect("child pidfile not written");
        guard.pids[0] = Some(child_pid);
        let grand_pid = read_pid_file(&gc_file, Duration::from_secs(3))
            .expect("grandchild pidfile not written");
        guard.pids[1] = Some(grand_pid);

        assert!(
            is_pid_alive(child_pid),
            "child pid={child_pid} should be alive"
        );
        assert!(
            is_pid_alive(grand_pid),
            "grandchild pid={grand_pid} should be alive"
        );

        let t0 = Instant::now();
        token.cancel();
        let err = handle.join().unwrap().unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(err, YtdlpError::Cancelled);
        assert!(
            elapsed < Duration::from_secs(3),
            "cancel took too long: {elapsed:?}"
        );
        assert!(
            wait_pid_dead(child_pid, Duration::from_secs(3)),
            "yt-dlp child (pid={child_pid}) still alive after cancel"
        );
        assert!(
            wait_pid_dead(grand_pid, Duration::from_secs(3)),
            "yt-dlp grandchild (pid={grand_pid}) still alive after cancel"
        );
    }
}
