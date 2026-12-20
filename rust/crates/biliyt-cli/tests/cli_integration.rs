use biliyt_cli::cli::{parse_args, Command, VERSION};
use biliyt_cli::env_store::{load_sessdata, parse_sessdata_from_dotenv};
use biliyt_cli::login::execute_qr_login;
use biliyt_cli::probe::{
    format_probe_report, parse_drm_modes, parse_lspci_output, parse_xrandr_output, probe_device,
};
use biliyt_core::qr::QrTransport;
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
            "biliyt-cli-test-{label}-{}-{nanos}-{seq}",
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

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_biliyt-cli")
}

fn rust_config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("config")
}

#[derive(Clone)]
struct MockResponse {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.into(),
        }
    }
}

struct LoopbackServer {
    base_url: String,
    handle: Option<thread::JoinHandle<()>>,
    captured: Arc<std::sync::Mutex<Vec<String>>>,
}

impl LoopbackServer {
    fn spawn(handler: impl Fn(&str, &str) -> MockResponse + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let raw = read_http_head(&mut stream);
                if raw.is_empty() {
                    continue;
                }
                let first_line = raw.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let _method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("/");
                if path == "/__stop__" {
                    let _ = write_response(
                        &mut stream,
                        MockResponse::json("{}"),
                    );
                    break;
                }
                cap_clone.lock().unwrap().push(raw.clone());
                let resp = handler(path, &raw);
                let _ = write_response(&mut stream, resp);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            handle: Some(handle),
            captured,
        }
    }

    fn captured_requests(&self) -> Vec<String> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        let host_port = self.base_url.trim_start_matches("http://");
        if let Ok(mut s) = TcpStream::connect(host_port) {
            let _ = write!(s, "GET /__stop__ HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_head(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                if buf.len() > 16384 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn write_response(stream: &mut TcpStream, resp: MockResponse) -> std::io::Result<()> {
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.reason,
        resp.body.len()
    );
    for (k, v) in resp.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    stream.write_all(out.as_bytes())?;
    stream.write_all(resp.body.as_bytes())?;
    stream.flush()
}

#[test]
fn cli_arg_parsing_and_error_cases() {
    assert_eq!(parse_args(&["--help"]), Ok(Command::Help));
    assert_eq!(parse_args(&["-h"]), Ok(Command::Help));
    assert_eq!(parse_args(&["--version"]), Ok(Command::Version));
    assert_eq!(parse_args(&["-V"]), Ok(Command::Version));

    assert!(parse_args(&[] as &[&str]).is_err());
    assert!(parse_args(&["unknown-cmd"]).is_err());
    assert!(parse_args(&["play"]).is_err());
    assert!(parse_args(&["play", "--bogus", "https://youtu.be/dQw4w9WgXcQ"]).is_err());
    assert!(parse_args(&["play", "--mpv"]).is_err());
    assert!(parse_args(&["play", "--mpv=", "https://youtu.be/dQw4w9WgXcQ"]).is_err());
    assert!(parse_args(&["login", "--timeout", "0"]).is_err());
    assert!(parse_args(&["login", "--timeout", "abc"]).is_err());
    assert!(parse_args(&["login", "--poll-interval-ms", "-1"]).is_err());
    assert!(parse_args(&["probe-device", "--nope"]).is_err());
    assert!(parse_args(&["check-deps", "--nope"]).is_err());

    let parsed = parse_args(&[
        "play",
        "--mpv=/tmp/mpv",
        "--no-proxy",
        "--",
        "https://www.bilibili.com/video/BV1xx411c7mD?p=2",
    ])
    .unwrap();
    match parsed {
        Command::Play(p) => {
            assert_eq!(p.mpv, Some(PathBuf::from("/tmp/mpv")));
            assert!(p.no_proxy);
            assert_eq!(p.url, "https://www.bilibili.com/video/BV1xx411c7mD?p=2");
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // 真跑二进制验证 --help / --version / 未知参数非零退出
    let help = ProcCommand::new(bin_path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let h_out = String::from_utf8_lossy(&help.stdout);
    assert!(h_out.contains("play <url>") && h_out.contains("check-deps"));

    let ver = ProcCommand::new(bin_path()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains(VERSION));

    let bad = ProcCommand::new(bin_path()).arg("no-such-cmd").output().unwrap();
    assert!(!bad.status.success());
    assert!(!String::from_utf8_lossy(&bad.stderr).is_empty());
}

#[test]
fn probe_device_fallback_and_parsers() {
    let rep = probe_device(true);
    assert_eq!(rep.profile.width, 1920);
    assert_eq!(rep.profile.height, 1080);
    assert_eq!(rep.profile.refresh_hz, 60);
    assert!(rep.profile.gpus.is_empty());
    let txt = format_probe_report(&rep);
    assert!(txt.contains("1920x1080@60Hz"));

    let xrandr = "\
Screen 0: minimum 16 x 16, current 2880 x 1800, maximum 32767 x 32767
HDMI-1 disconnected (normal left inverted right x axis y axis)
eDP-1 connected primary 2880x1800+0+0 (normal left inverted right x axis y axis) 300mm x 190mm
   2880x1800     89.98*+
   1920x1080     60.00
";
    assert_eq!(parse_xrandr_output(xrandr), Some((2880, 1800, 90)));
    assert_eq!(parse_xrandr_output("Screen 0: nothing here\n"), None);
    assert_eq!(parse_drm_modes("\n2560x1440\n1920x1080\n"), Some((2560, 1440)));
    assert_eq!(parse_drm_modes("bad\n"), None);

    let lspci = "\
00:00.0 Host bridge: Intel Corporation Device 4601
00:02.0 VGA compatible controller: Intel Corporation Alder Lake-UP3 GT2 [Iris Xe Graphics] (rev 0c)
02:00.0 3D controller: NVIDIA Corporation GA107M [GeForce RTX 2050] (rev a1)
";
    let gpus = parse_lspci_output(lspci);
    assert_eq!(gpus.len(), 2);
    assert!(gpus[0].contains("Iris Xe Graphics"));
    assert!(gpus[1].contains("GeForce RTX 2050"));

    // 真跑二进制验证 --fallback
    let out = ProcCommand::new(bin_path())
        .args(["probe-device", "--fallback"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("1920x1080@60Hz"));
}

#[test]
fn dotenv_parser_handles_comments_and_quotes() {
    let raw = "\
# comment
FOO=bar
export SESSDATA=\"fake%2Ctoken%2C123\"
";
    assert_eq!(parse_sessdata_from_dotenv(raw), "fake%2Ctoken%2C123");
    assert_eq!(parse_sessdata_from_dotenv("# only comment\n"), "");
}

struct MockQrTransport {
    gen: Result<(String, String), String>,
    polls: VecDeque<Result<(String, String), String>>,
}

impl QrTransport for MockQrTransport {
    fn generate(&mut self) -> Result<(String, String), String> {
        self.gen.clone()
    }
    fn poll(&mut self, _qrcode_key: &str, _cookie: &str) -> Result<(String, String), String> {
        self.polls
            .pop_front()
            .unwrap_or_else(|| Err("unexpected extra poll".into()))
    }
}

#[test]
fn login_state_machine_success_and_expired_without_echo() {
    let tmp = TempDir::new("login-sm");
    let env_file = tmp.path().join(".env");
    let fake_token = "SECRET_UNIT_TOKEN_987654";

    let t_ok = MockQrTransport {
        gen: Ok((
            "Set-Cookie: buvid3=B123; Path=/".into(),
            r#"{"code":0,"data":{"url":"https://qr.example/u","qrcode_key":"KEY1"}}"#.into(),
        )),
        polls: VecDeque::from([
            Ok((String::new(), r#"{"data":{"code":86101}}"#.into())),
            Ok((String::new(), r#"{"data":{"code":86090}}"#.into())),
            Ok((
                format!("Set-Cookie: SESSDATA={fake_token}; Path=/"),
                r#"{"data":{"code":0}}"#.into(),
            )),
        ]),
    };

    let mut buf = Vec::new();
    execute_qr_login(
        t_ok,
        &env_file,
        Duration::from_secs(5),
        Duration::from_millis(1),
        &mut buf,
    )
    .unwrap();
    let out_str = String::from_utf8_lossy(&buf);
    assert!(out_str.contains("https://qr.example/u"));
    assert!(out_str.contains("已扫码"));
    assert!(out_str.contains("登录成功"));
    assert!(!out_str.contains(fake_token), "输出不得回显 SESSDATA！");
    assert_eq!(load_sessdata(&env_file).unwrap(), fake_token);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&env_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 过期分支（86038）
    let env_expired = tmp.path().join("expired.env");
    let t_exp = MockQrTransport {
        gen: Ok((
            String::new(),
            r#"{"code":0,"data":{"url":"https://qr.example/exp","qrcode_key":"KEY2"}}"#.into(),
        )),
        polls: VecDeque::from([Ok((String::new(), r#"{"data":{"code":86038}}"#.into()))]),
    };
    let mut buf2 = Vec::new();
    let err = execute_qr_login(
        t_exp,
        &env_expired,
        Duration::from_secs(5),
        Duration::from_millis(1),
        &mut buf2,
    )
    .unwrap_err();
    assert!(err.contains("失效"));
    assert!(!env_expired.exists());
}

#[test]
fn login_cli_loopback_success_and_expired() {
    let tmp = TempDir::new("login-loopback");
    let env_file = tmp.path().join(".env");
    let fake_token = "LOOPBACK_FAKE_SESS_ABC123";
    let step = Arc::new(AtomicUsize::new(0));
    let step_c = Arc::clone(&step);

    let srv = LoopbackServer::spawn(move |path, _raw| {
        if path.starts_with("/x/passport-login/web/qrcode/generate") {
            MockResponse {
                status: 200,
                reason: "OK",
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Set-Cookie".into(), "buvid3=BUV; Path=/".into()),
                ],
                body: r#"{"code":0,"data":{"url":"https://qr.local/login","qrcode_key":"K99"}}"#
                    .into(),
            }
        } else {
            let n = step_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                MockResponse::json(r#"{"data":{"code":86101}}"#)
            } else {
                MockResponse {
                    status: 200,
                    reason: "OK",
                    headers: vec![
                        ("Content-Type".into(), "application/json".into()),
                        (
                            "Set-Cookie".into(),
                            format!("SESSDATA={fake_token}; Path=/; HttpOnly"),
                        ),
                    ],
                    body: r#"{"data":{"code":0}}"#.into(),
                }
            }
        }
    });

    let out = ProcCommand::new(bin_path())
        .args([
            "login",
            "--passport-base",
            &srv.base_url,
            "--env",
            env_file.to_str().unwrap(),
            "--poll-interval-ms",
            "10",
            "--timeout",
            "5",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("https://qr.local/login"));
    assert!(!stdout.contains(fake_token) && !stderr.contains(fake_token));
    assert_eq!(load_sessdata(&env_file).unwrap(), fake_token);

    // 确认 poll 带上了 buvid3
    let reqs = srv.captured_requests();
    assert!(reqs.iter().any(|r| r.contains("qrcode/poll") && r.to_lowercase().contains("buvid3=buv")));

    // 过期场景
    let exp_env = tmp.path().join("exp.env");
    let srv_exp = LoopbackServer::spawn(|path, _| {
        if path.starts_with("/x/passport-login/web/qrcode/generate") {
            MockResponse::json(
                r#"{"code":0,"data":{"url":"https://qr.local/exp","qrcode_key":"KEXP"}}"#,
            )
        } else {
            MockResponse::json(r#"{"data":{"code":86038}}"#)
        }
    });
    let out_exp = ProcCommand::new(bin_path())
        .args([
            "login",
            "--passport-base",
            &srv_exp.base_url,
            "--env",
            exp_env.to_str().unwrap(),
            "--poll-interval-ms",
            "10",
            "--timeout",
            "5",
        ])
        .output()
        .unwrap();
    assert!(!out_exp.status.success());
    assert!(String::from_utf8_lossy(&out_exp.stderr).contains("失效"));
    assert!(!exp_env.exists());
}

#[cfg(unix)]
fn write_executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, script).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[cfg(unix)]
fn write_fake_mpv(dir: &Path, argv_log: &Path, exit_code: i32, stdout_msg: &str) -> PathBuf {
    let script_path = dir.join("fake-mpv.sh");
    let body = format!(
        "#!/bin/sh\n\
         : > '{log}'\n\
         for arg in \"$@\"; do\n\
           printf '%s\\n' \"$arg\" >> '{log}'\n\
         done\n\
         {msg}\
         exit {code}\n",
        log = argv_log.display(),
        msg = if stdout_msg.is_empty() {
            String::new()
        } else {
            format!("printf '%s\\n' '{stdout_msg}'\n")
        },
        code = exit_code,
    );
    write_executable(&script_path, &body);
    script_path
}

#[cfg(unix)]
fn assert_argv_redlines(argv: &[String]) {
    for a in argv {
        assert!(
            a != "--log-file" && !a.starts_with("--log-file="),
            "红线违规：出现 --log-file: {a}"
        );
        assert!(
            !a.contains("cookies-file") && !a.contains("--cookies="),
            "红线违规：出现 cookies 文件参数: {a}"
        );
    }
}

#[cfg(unix)]
#[test]
fn check_deps_found_and_missing() {
    let tmp = TempDir::new("deps");
    let fake_mpv = tmp.path().join("mpv");
    let fake_ytdlp = tmp.path().join("yt-dlp");
    write_executable(&fake_mpv, "#!/bin/sh\necho 'mpv v9.9.9-fake'\n");
    write_executable(&fake_ytdlp, "#!/bin/sh\necho '2026.99.99'\n");
    let env_file = tmp.path().join(".env");
    fs::write(&env_file, "SESSDATA=DUMMY_DO_NOT_READ\n").unwrap();

    // 全找到
    let ok = ProcCommand::new(bin_path())
        .args([
            "check-deps",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--ytdlp",
            fake_ytdlp.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--env",
            env_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(ok.status.success(), "stderr={}", String::from_utf8_lossy(&ok.stderr));
    let out_s = String::from_utf8_lossy(&ok.stdout);
    assert!(out_s.contains("mpv v9.9.9-fake"));
    assert!(out_s.contains("2026.99.99"));
    assert!(!out_s.contains("DUMMY_DO_NOT_READ"));

    // 缺依赖
    let empty_cfg = tmp.path().join("empty-cfg");
    fs::create_dir_all(&empty_cfg).unwrap();
    let miss = ProcCommand::new(bin_path())
        .args([
            "check-deps",
            "--mpv",
            tmp.path().join("missing-mpv").to_str().unwrap(),
            "--ytdlp",
            tmp.path().join("missing-ytdlp").to_str().unwrap(),
            "--config-dir",
            empty_cfg.to_str().unwrap(),
            "--env",
            tmp.path().join("no.env").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!miss.status.success());
    let err_s = String::from_utf8_lossy(&miss.stderr);
    assert!(err_s.contains("mpv") && err_s.contains("yt-dlp") && err_s.contains("mpv-common.conf"));
}

#[cfg(unix)]
fn assert_merged_config_dir(argv: &[String], source_cfg: &Path) {
    let cfg_arg = argv
        .iter()
        .find_map(|a| a.strip_prefix("--config-dir="))
        .expect("argv 必须包含 --config-dir=");
    let cfg_dir = Path::new(cfg_arg);
    assert_ne!(
        cfg_dir, source_cfg,
        "源目录无 mpv.conf 时，--config-dir 不得直接指向未合并的源目录"
    );
    assert!(
        !source_cfg.join("mpv.conf").exists(),
        "运行时合并不得写回源配置目录"
    );
    let mpv_conf_path = cfg_dir.join("mpv.conf");
    assert!(mpv_conf_path.is_file(), "运行时 --config-dir 缺少 mpv.conf");
    let mpv_conf = fs::read_to_string(&mpv_conf_path).unwrap();
    assert!(
        biliyt_cli::config_check::check_mpv_conf_profile_ordering(&mpv_conf).is_empty(),
        "生成的 mpv.conf 违反红线 10:\n{mpv_conf}"
    );
    for needle in ["vo=gpu-next", "keep-open=yes", "[HDR10]", "[HLG]"] {
        assert!(mpv_conf.contains(needle), "mpv.conf 缺少 common 项 {needle}");
    }
    if cfg!(windows) {
        assert!(mpv_conf.contains("gpu-api=d3d11") && mpv_conf.contains("ao=wasapi"));
    } else {
        assert!(mpv_conf.contains("gpu-api=auto") && mpv_conf.contains("ao=pipewire,pulse,alsa"));
    }
    let input_conf_path = cfg_dir.join("input.conf");
    assert!(input_conf_path.is_file(), "运行时 --config-dir 缺少 input.conf");
    let input_conf = fs::read_to_string(&input_conf_path).unwrap();
    assert!(biliyt_cli::config_check::check_input_conf_forbidden_bindings(&input_conf).is_empty());
    assert!(cfg_dir.join("scripts/click-handler.lua").is_file());
    assert!(cfg_dir.join("scripts/bili-ipc.lua").is_file());
}

#[cfg(unix)]
#[test]
fn play_bili_bv_and_pgc_via_loopback_and_fake_mpv() {
    let tmp = TempDir::new("play-bili");
    let runtime_cfg = tmp.path().join("runtime-cfg");
    let argv_log = tmp.path().join("mpv_argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");
    let env_file = tmp.path().join(".env");
    let fake_sess = "FAKE%2CSESS%2C0001";
    fs::write(&env_file, format!("SESSDATA={fake_sess}\n")).unwrap();

    let srv = LoopbackServer::spawn(|path, _| {
        if path.starts_with("/x/web-interface/nav") {
            MockResponse::json(
                r#"{"code":0,"data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#,
            )
        } else if path.starts_with("/x/web-interface/view") {
            MockResponse::json(
                r#"{"code":0,"data":{"title":"测试视频","pages":[{"page":1,"cid":101,"part":"P1"},{"page":2,"cid":202,"part":"第二P"}]}}"#,
            )
        } else if path.starts_with("/x/player/wbi/playurl") {
            MockResponse::json(
                r#"{"code":0,"data":{"dash":{"video":[{"id":80,"bandwidth":5000000,"codecid":7,"codecs":"avc1","baseUrl":"https://cdn.local/v1080.m4s"}],"audio":[{"id":30280,"bandwidth":192000,"codecs":"mp4a.40.2","baseUrl":"https://cdn.local/a192.m4s"}]}}}"#,
            )
        } else if path.starts_with("/pgc/view/web/season") {
            MockResponse::json(
                r#"{"code":0,"result":{"season_title":"测试番剧","episodes":[{"id":123456,"bvid":"BV1xx411c7mD","cid":303,"title":"1","long_title":"第一话"}]}}"#,
            )
        } else if path.starts_with("/pgc/player/web/playurl") {
            MockResponse::json(
                r#"{"code":0,"result":{"dash":{"video":[{"id":112,"bandwidth":6000000,"codecid":12,"codecs":"hev1","baseUrl":"https://cdn.local/pgc_v.m4s"}],"audio":[{"id":30280,"bandwidth":192000,"codecs":"mp4a.40.2","baseUrl":"https://cdn.local/pgc_a.m4s"}]}}}"#,
            )
        } else {
            MockResponse {
                status: 404,
                reason: "Not Found",
                headers: vec![],
                body: "{}".into(),
            }
        }
    });

    // 1) BV ?p=2
    let out = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", &runtime_cfg)
        .args([
            "play",
            "https://www.bilibili.com/video/BV1xx411c7mD?p=2",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--env",
            env_file.to_str().unwrap(),
            "--bili-api-base",
            &srv.base_url,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains(fake_sess) && !stderr.contains(fake_sess));
    assert!(stdout.contains("测试视频 - P2 第二P"));

    let argv: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_argv_redlines(&argv);
    assert_merged_config_dir(&argv, &rust_config_dir());
    assert_eq!(argv[0], "https://cdn.local/v1080.m4s");
    assert!(argv.contains(&"--audio-file=https://cdn.local/a192.m4s".to_string()));
    assert!(argv.iter().any(|a| a.starts_with(
        &format!("--http-header-fields=Referer: https://www.bilibili.com,Cookie: SESSDATA={fake_sess}")
    )));
    assert!(argv.iter().any(|a| a.starts_with("--script=") && a.ends_with("bili-ipc.lua")));

    // 2) EP (PGC)
    let out_ep = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", &runtime_cfg)
        .args([
            "play",
            "https://www.bilibili.com/bangumi/play/ep123456",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--env",
            env_file.to_str().unwrap(),
            "--bili-api-base",
            &srv.base_url,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out_ep.status.success(), "stderr={}", String::from_utf8_lossy(&out_ep.stderr));
    let argv_ep: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_argv_redlines(&argv_ep);
    assert_merged_config_dir(&argv_ep, &rust_config_dir());
    assert_eq!(argv_ep[0], "https://cdn.local/pgc_v.m4s");
    assert!(argv_ep.contains(&"--audio-file=https://cdn.local/pgc_a.m4s".to_string()));
}

#[cfg(unix)]
#[test]
fn play_youtube_direct_throttled_and_botcheck_fallback() {
    let tmp = TempDir::new("play-yt");
    let runtime_cfg = tmp.path().join("runtime-cfg");
    let argv_log = tmp.path().join("yt_mpv_argv.txt");
    let ytdlp_count = tmp.path().join("ytdlp_count.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");

    // loopback CDN：/ok 返回 206，/throttled 返回 403
    let cdn = LoopbackServer::spawn(|path, _| {
        if path.starts_with("/ok") {
            MockResponse {
                status: 206,
                reason: "Partial Content",
                headers: vec![("Content-Range".into(), "bytes 0-0/10485760".into())],
                body: "x".into(),
            }
        } else {
            MockResponse {
                status: 403,
                reason: "Forbidden",
                headers: vec![],
                body: "blocked".into(),
            }
        }
    });

    // 1) 直链 206 不限流
    let fake_ytdlp_ok = tmp.path().join("yt-dlp-ok.sh");
    let ok_json = format!(
        r#"{{"title":"YT Mock Direct","http_headers":{{"User-Agent":"MockUA/1.0 (Foo, Bar)","Accept":"*/*","Accept-Language":"en-US,en;q=0.9","Host":"evil"}},"formats":[{{"format_id":"299","url":"{base}/ok/video.mp4","protocol":"https","vcodec":"avc1.640028","acodec":"none","width":1920,"height":1080,"fps":60,"tbr":5000,"filesize":10485760}},{{"format_id":"251","url":"{base}/ok/audio.webm","protocol":"https","vcodec":"none","acodec":"opus","abr":160}}],"subtitles":{{"zh-Hans":[{{"ext":"vtt","url":"{base}/ok/zh.vtt"}}]}}}}"#,
        base = cdn.base_url
    );
    write_executable(
        &fake_ytdlp_ok,
        &format!("#!/bin/sh\nprintf '%s\\n' '{ok_json}'\n"),
    );

    let out_ok = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", &runtime_cfg)
        .args([
            "play",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--ytdlp",
            fake_ytdlp_ok.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out_ok.status.success(), "stderr={}", String::from_utf8_lossy(&out_ok.stderr));
    let argv_ok: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_argv_redlines(&argv_ok);
    assert_merged_config_dir(&argv_ok, &rust_config_dir());
    assert_eq!(argv_ok[0], format!("{}/ok/video.mp4", cdn.base_url));
    assert!(argv_ok.contains(&format!("--audio-file={}/ok/audio.webm", cdn.base_url)));
    assert!(argv_ok.contains(&format!("--sub-file={}/ok/zh.vtt", cdn.base_url)));
    assert!(argv_ok.contains(&"--user-agent=MockUA/1.0 (Foo, Bar)".to_string()));
    assert!(argv_ok.contains(&"--http-header-fields=Accept: */*".to_string()));
    assert!(!argv_ok.iter().any(|a| a.contains("Host:") || a.contains("Accept-Language:")));

    // 2) 探测 403 → 第二次带 android client 重拉
    let fake_ytdlp_403 = tmp.path().join("yt-dlp-403.sh");
    let first_json = format!(
        r#"{{"title":"YT Throttled","formats":[{{"format_id":"299","url":"{base}/throttled/v.mp4","protocol":"https","vcodec":"avc1","acodec":"none","width":1920,"height":1080,"fps":30,"tbr":4000,"filesize":10485760}},{{"format_id":"140","url":"{base}/throttled/a.m4a","protocol":"https","vcodec":"none","acodec":"mp4a.40.2","abr":128}}]}}"#,
        base = cdn.base_url
    );
    let second_json = format!(
        r#"{{"title":"YT Android","formats":[{{"format_id":"18","url":"{base}/ok/android360.mp4","protocol":"https","vcodec":"avc1","acodec":"mp4a.40.2","width":640,"height":360,"fps":30,"tbr":600}}]}}"#,
        base = cdn.base_url
    );
    write_executable(
        &fake_ytdlp_403,
        &format!(
            "#!/bin/sh\n\
             echo \"$*\" >> '{cnt}'\n\
             case \"$*\" in\n\
               *player_client=android*) printf '%s\\n' '{second}' ;;\n\
               *) printf '%s\\n' '{first}' ;;\n\
             esac\n",
            cnt = ytdlp_count.display(),
            first = first_json,
            second = second_json,
        ),
    );
    let out_403 = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", &runtime_cfg)
        .args([
            "play",
            "https://youtu.be/dQw4w9WgXcQ",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--ytdlp",
            fake_ytdlp_403.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out_403.status.success());
    let calls = fs::read_to_string(&ytdlp_count).unwrap();
    assert_eq!(calls.lines().count(), 2, "403 后应重调一次 android client");
    assert!(calls.contains("player_client=android"));
    let argv_403: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_argv_redlines(&argv_403);
    assert_merged_config_dir(&argv_403, &rust_config_dir());
    assert_eq!(argv_403[0], format!("{}/ok/android360.mp4", cdn.base_url));

    // 3) BotCheck 回退 ytdl_hook 模式
    let fake_ytdlp_bot = tmp.path().join("yt-dlp-bot.sh");
    write_executable(
        &fake_ytdlp_bot,
        "#!/bin/sh\necho \"ERROR: Sign in to confirm you're not a bot\" >&2\nexit 1\n",
    );
    let out_bot = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", &runtime_cfg)
        .args([
            "play",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--ytdlp",
            fake_ytdlp_bot.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out_bot.status.success());
    let argv_bot: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_argv_redlines(&argv_bot);
    assert_merged_config_dir(&argv_bot, &rust_config_dir());
    assert_eq!(argv_bot[0], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert!(argv_bot.iter().any(|a| a.starts_with("--ytdl-format=")));
    assert!(argv_bot.contains(&"--ytdl-raw-options=socket-timeout=8".to_string()));
    assert!(String::from_utf8_lossy(&out_bot.stderr).contains("人机验证"));
}

#[cfg(unix)]
#[test]
fn play_unknown_url_and_mpv_early_exit_error() {
    let bad_url = ProcCommand::new(bin_path())
        .args(["play", "https://example.com/not-supported"])
        .output()
        .unwrap();
    assert_eq!(bad_url.status.code(), Some(2));

    let tmp = TempDir::new("play-early-exit");
    let argv_log = tmp.path().join("argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 2, "ERROR: Failed to open stream");
    let fake_ytdlp = tmp.path().join("yt-dlp-fail.sh");
    write_executable(
        &fake_ytdlp,
        "#!/bin/sh\necho 'ERROR: boom' >&2\nexit 1\n",
    );

    let out = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", tmp.path().join("runtime-cfg"))
        .args([
            "play",
            "https://youtu.be/dQw4w9WgXcQ",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--ytdlp",
            fake_ytdlp.to_str().unwrap(),
            "--config-dir",
            rust_config_dir().to_str().unwrap(),
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("mpv 早期退出"));
}

#[cfg(unix)]
#[test]
fn play_respects_existing_mpv_conf_in_config_dir() {
    let tmp = TempDir::new("play-existing-cfg");
    let user_cfg = tmp.path().join("user-cfg");
    let unused_runtime = tmp.path().join("unused-runtime");
    fs::create_dir_all(&user_cfg).unwrap();
    let custom_conf = "# user custom\nvo=null\n";
    fs::write(user_cfg.join("mpv.conf"), custom_conf).unwrap();

    let argv_log = tmp.path().join("argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");
    let fake_ytdlp = tmp.path().join("yt-dlp-fail.sh");
    write_executable(&fake_ytdlp, "#!/bin/sh\necho 'ERROR: boom' >&2\nexit 1\n");

    let out = ProcCommand::new(bin_path())
        .env("BILIYT_RUNTIME_CONFIG_DIR", &unused_runtime)
        .args([
            "play",
            "https://youtu.be/dQw4w9WgXcQ",
            "--mpv",
            fake_mpv.to_str().unwrap(),
            "--ytdlp",
            fake_ytdlp.to_str().unwrap(),
            "--config-dir",
            user_cfg.to_str().unwrap(),
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let argv: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_argv_redlines(&argv);
    assert!(argv.contains(&format!("--config-dir={}", user_cfg.display())));
    assert_eq!(fs::read_to_string(user_cfg.join("mpv.conf")).unwrap(), custom_conf);
    assert!(!unused_runtime.exists(), "已有 mpv.conf 时不应创建运行时合并目录");
}
