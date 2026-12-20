#[cfg(unix)]
mod unix_subproc_tests {
    use biliyt_core::mpv::{MpvLaunch, MpvMode, MPV_OUTPUT_TAIL_MAX};
    use biliyt_net::{
        discover_ytdlp_executable, discover_ytdlp_in, MpvProcess, MpvSpawnError, YtdlpConfig,
        YtdlpError, YtdlpRunner,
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
        assert_eq!(discover_ytdlp_executable(Some(&script)).as_deref(), Some(script.as_path()));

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
        assert!(recorded_dev.lines().any(|l| l == "--log-file=/tmp/dev-mpv.log"));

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
        for f in [&explicit_ok, &env_ok, &portable, &sibling, &home_yt, &path_yt] {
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
            discover_ytdlp_in(Some(&explicit_ok), Some(&env_ok), Some(&exe_dir), Some(&home_dir), Some(path_var)),
            Some(explicit_ok)
        );
        assert_eq!(
            discover_ytdlp_in(None, Some(&env_ok), Some(&exe_dir), Some(&home_dir), Some(path_var)),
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
}
