#[cfg(unix)]
mod unix_subproc_tests {
    use biliyt_core::mpv::{MpvLaunch, MpvMode, MPV_OUTPUT_TAIL_MAX};
    use biliyt_net::{
        discover_ytdlp_executable, MpvProcess, MpvSpawnError, YtdlpConfig, YtdlpError, YtdlpRunner,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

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
    fn mpv_never_passes_log_file_redline() {
        let dir = TempDirGuard::new("mpv_redline");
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

        let launch = MpvLaunch {
            player: script.to_string_lossy().into_owned(),
            url: "https://cdn.example/v.m4s".into(),
            title: "Test".into(),
            config_dir: "/tmp/conf".into(),
            ipc: "/tmp/mpv.sock".into(),
            log_file: Some("/tmp/MUST_NEVER_BE_PASSED.log".into()),
            lua_script: None,
            mode: MpvMode::BiliDirect {
                sessdata: "FAKE_SESSDATA_NO_LOG".into(),
                audio_url: None,
            },
        };

        let exit = MpvProcess::spawn(&launch).unwrap().wait().unwrap();
        assert_eq!(exit.exit_code, 0);
        let recorded = fs::read_to_string(&args_log).unwrap();
        assert!(!recorded.contains("--log-file"));
        assert!(!recorded.contains("MUST_NEVER_BE_PASSED"));

        // Direct raw command containing --log-file must be rejected
        let raw_err = MpvProcess::spawn_raw_cmd(&[
            script.to_string_lossy().into_owned(),
            "--log-file=/tmp/bad.log".into(),
        ])
        .unwrap_err();
        assert!(matches!(raw_err, MpvSpawnError(_)));
    }
}
