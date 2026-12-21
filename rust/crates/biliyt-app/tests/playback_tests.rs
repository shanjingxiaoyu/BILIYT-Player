//! `RealPlaybackEngine` 离线端到端集成测试。
//!
//! - Unix：全量 7 条用例（假 shell 脚本充当 mpv / yt-dlp）；
//! - Windows：移植 3 条核心接线用例（`bili_bv_full_flow_redlines_history_and_missing_backend_skip_once`、
//!   `early_exit_is_reported_to_gui_log`、`md_and_youtube_clear_episode_state_and_backends_are_invoked`），
//!   沿用 `biliyt-net/tests/subproc_runner.rs` 的 `win_helper_exe` 先例现编极小原生 Rust 助手 exe，
//!   通过同级 `<exe名>.fake.json` 配置行为（零环境变量，并行隔离）。
//!
//! 全程零外网、零真 mpv、零真扫码：通过 loopback HTTP 服务器、假可执行文件与假平台 trait 对象验证全链路。

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use biliyt_app::dev_log::DevLogger;
use biliyt_app::engine::{EngineEvent, PlaybackEngine};
use biliyt_app::platform_bundle::PlatformBundle;
use biliyt_app::playback::{PlaybackConfig, RealPlaybackEngine};
use biliyt_core::link::{LinkKind, MatchedLink};
use biliyt_core::yt::DeviceProfile;
#[cfg(unix)]
use biliyt_net::CancelToken;
#[cfg(unix)]
use biliyt_platform::SystemProxy;
use biliyt_platform::{
    Clock, CoordinatorTimeouts, HardwareProbeReport, MediaPause, MediaPauseReport, MpvCommand,
    MpvEventRead, MpvEventStream, MpvIpc, PlatformResult, ProcessGuard, ProcessInfo, Sessdata,
};
#[cfg(unix)]
use biliyt_runtime::playback::PagePausedFlag;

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
            "biliyt-app-playback-{label}-{}-{nanos}-{seq}",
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

fn rust_config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("config")
}

#[cfg(unix)]
fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[cfg(unix)]
fn write_fake_mpv(dir: &Path, argv_log: &Path, exit_code: i32, stderr_msg: &str) -> PathBuf {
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
        msg = if stderr_msg.is_empty() {
            String::new()
        } else {
            format!("printf '%s\\n' '{stderr_msg}' >&2\n")
        },
        code = exit_code,
    );
    write_executable(&script_path, &body);
    script_path
}

#[cfg(unix)]
fn write_fake_ytdlp(dir: &Path, stdout_json: &str) -> PathBuf {
    let script_path = dir.join("yt-dlp-ep.sh");
    let escaped = stdout_json.replace('\'', "'\\''");
    write_executable(
        &script_path,
        &format!("#!/bin/sh\nprintf '%s\\n' '{escaped}'\n"),
    );
    script_path
}

#[cfg(windows)]
mod win_helper {
    use std::env;
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// 纯 `std` 原生助手源码：启动时读取同级 `<exe名>.fake.json`，零外部 crate、零环境变量、零 FFI。
    ///
    /// JSON 字段（全部可选，缺省值为空/false/0）：
    /// - `argv_log`: string，参数日志文件路径（`std::env::args_os().skip(1)` 逐行写入 `\n` 分隔）
    /// - `record_argv`: bool，是否记录 argv
    /// - `exit_code`: i32，进程退出码
    /// - `stderr`: string，写入 stderr 的文本（自动补尾 `\n`）
    /// - `stdout`: string，写入 stdout 的文本（自动补尾 `\n`）
    /// - `stdout_file`: string，若非空则优先原样输出该文件内容到 stdout
    const HELPER_SRC: &str = r##"
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;

struct Config {
    argv_log: String,
    record_argv: bool,
    exit_code: i32,
    stderr: String,
    stdout: String,
    stdout_file: String,
}

impl Config {
    fn empty() -> Self {
        Self {
            argv_log: String::new(),
            record_argv: false,
            exit_code: 0,
            stderr: String::new(),
            stdout: String::new(),
            stdout_file: String::new(),
        }
    }
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            other => Err(format!(
                "expected byte {} at {}, got {:?}",
                expected as char, self.pos, other
            )),
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\u escape".to_string());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid utf8 in \\u escape".to_string())?;
        self.pos += 4;
        u16::from_str_radix(s, 16).map_err(|_| format!("invalid hex escape: {s}"))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("truncated escape sequence".to_string());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.parse_hex4()?;
                            let code = if (0xD800..=0xDBFF).contains(&hi) {
                                self.expect(b'\\')?;
                                self.expect(b'u')?;
                                let lo = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&lo) {
                                    return Err("invalid low surrogate".to_string());
                                }
                                0x10000 + (((hi as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00))
                            } else {
                                hi as u32
                            };
                            let ch = char::from_u32(code)
                                .ok_or_else(|| format!("invalid unicode scalar: {code:#x}"))?;
                            out.push(ch);
                        }
                        other => return Err(format!("unknown escape: \\{}", other as char)),
                    }
                }
                0x00..=0x7F => out.push(b as char),
                _ => {
                    let start = self.pos - 1;
                    let width = if b & 0b1110_0000 == 0b1100_0000 {
                        2
                    } else if b & 0b1111_0000 == 0b1110_0000 {
                        3
                    } else if b & 0b1111_1000 == 0b1111_0000 {
                        4
                    } else {
                        return Err(format!("invalid utf8 lead byte at {start}"));
                    };
                    let end = start + width;
                    if end > self.bytes.len() {
                        return Err("truncated utf8 sequence".to_string());
                    }
                    let s = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| format!("invalid utf8 sequence at {start}"))?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_bool(&mut self) -> Result<bool, String> {
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(true)
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err(format!("expected bool at {}", self.pos))
        }
    }

    fn parse_i32(&mut self) -> Result<i32, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digit_start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digit_start {
            return Err(format!("expected integer at {start}"));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid integer utf8".to_string())?;
        s.parse::<i32>().map_err(|e| format!("invalid i32 {s}: {e}"))
    }

    fn parse_config(mut self) -> Result<Config, String> {
        let mut cfg = Config::empty();
        self.skip_ws();
        self.expect(b'{')?;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(cfg);
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':')?;
            self.skip_ws();
            match key.as_str() {
                "argv_log" => cfg.argv_log = self.parse_string()?,
                "record_argv" => cfg.record_argv = self.parse_bool()?,
                "exit_code" => cfg.exit_code = self.parse_i32()?,
                "stderr" => cfg.stderr = self.parse_string()?,
                "stdout" => cfg.stdout = self.parse_string()?,
                "stdout_file" => cfg.stdout_file = self.parse_string()?,
                other => return Err(format!("unknown config key: {other}")),
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(cfg);
                }
                other => {
                    return Err(format!(
                        "expected ',' or '}}' at {}, got {:?}",
                        self.pos, other
                    ));
                }
            }
        }
    }
}

fn config_path_for(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().expect("exe has file name").to_os_string();
    name.push(".fake.json");
    exe.with_file_name(name)
}

fn main() {
    let exe = env::current_exe().expect("current_exe");
    let cfg_path = config_path_for(&exe);
    let raw = fs::read_to_string(&cfg_path)
        .unwrap_or_else(|e| panic!("read helper config {}: {e}", cfg_path.display()));
    let cfg = JsonCursor::new(&raw)
        .parse_config()
        .unwrap_or_else(|e| panic!("parse helper config {}: {e}", cfg_path.display()));

    if cfg.record_argv && !cfg.argv_log.is_empty() {
        let mut buf = String::new();
        for arg in env::args_os().skip(1) {
            buf.push_str(&arg.to_string_lossy());
            buf.push('\n');
        }
        if let Err(e) = fs::write(&cfg.argv_log, buf) {
            let _ = writeln!(io::stderr(), "helper failed to write argv_log: {e}");
            let _ = io::stderr().flush();
            process::exit(97);
        }
    }

    if !cfg.stdout_file.is_empty() {
        match fs::read(&cfg.stdout_file) {
            Ok(bytes) => {
                let mut out = io::stdout();
                let _ = out.write_all(&bytes);
                let _ = out.flush();
            }
            Err(e) => {
                let _ = writeln!(io::stderr(), "helper failed to read stdout_file: {e}");
                let _ = io::stderr().flush();
                process::exit(98);
            }
        }
    } else if !cfg.stdout.is_empty() {
        let mut out = io::stdout();
        let _ = out.write_all(cfg.stdout.as_bytes());
        if !cfg.stdout.ends_with('\n') {
            let _ = out.write_all(b"\n");
        }
        let _ = out.flush();
    }

    if !cfg.stderr.is_empty() {
        let mut err = io::stderr();
        let _ = err.write_all(cfg.stderr.as_bytes());
        if !cfg.stderr.ends_with('\n') {
            let _ = err.write_all(b"\n");
        }
        let _ = err.flush();
    }

    process::exit(cfg.exit_code);
}
"##;

    fn win_helper_exe() -> &'static Path {
        static HELPER: OnceLock<PathBuf> = OnceLock::new();
        HELPER
            .get_or_init(|| {
                let dir =
                    env::temp_dir().join(format!("biliyt_app_win_helper_{}", std::process::id()));
                fs::create_dir_all(&dir).expect("create win helper build dir");
                let src_path = dir.join("win_playback_helper.rs");
                let exe_path = dir.join("win_playback_helper.exe");

                fs::write(&src_path, HELPER_SRC).expect("write win_playback_helper.rs");
                let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
                let out = Command::new(rustc)
                    .arg("--edition=2021")
                    .arg(&src_path)
                    .arg("-o")
                    .arg(&exe_path)
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                    .expect("run rustc to compile win_playback_helper");
                assert!(
                    out.status.success(),
                    "rustc failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                exe_path
            })
            .as_path()
    }

    fn write_fake_exe_with_config(
        dir: &Path,
        exe_name: &str,
        argv_log: Option<&Path>,
        exit_code: i32,
        stderr_msg: &str,
        stdout_text: &str,
        stdout_file: Option<&Path>,
    ) -> PathBuf {
        let helper = win_helper_exe();
        let exe_path = dir.join(exe_name);
        fs::copy(helper, &exe_path).unwrap_or_else(|e| {
            panic!(
                "copy fake helper {} -> {}: {e}",
                helper.display(),
                exe_path.display()
            )
        });

        let mut cfg_name = exe_path
            .file_name()
            .expect("fake exe must have file name")
            .to_os_string();
        cfg_name.push(".fake.json");
        let cfg_path = exe_path.with_file_name(cfg_name);

        let cfg = serde_json::json!({
            "argv_log": argv_log
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            "record_argv": argv_log.is_some(),
            "exit_code": exit_code,
            "stderr": stderr_msg,
            "stdout": stdout_text,
            "stdout_file": stdout_file
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
        fs::write(&cfg_path, cfg.to_string()).expect("write fake helper config");
        exe_path
    }

    pub(super) fn write_fake_mpv(
        dir: &Path,
        argv_log: &Path,
        exit_code: i32,
        stderr_msg: &str,
    ) -> PathBuf {
        write_fake_exe_with_config(
            dir,
            "fake-mpv.exe",
            Some(argv_log),
            exit_code,
            stderr_msg,
            "",
            None,
        )
    }

    pub(super) fn write_fake_ytdlp(dir: &Path, stdout_json: &str) -> PathBuf {
        write_fake_exe_with_config(dir, "fake-ytdlp.exe", None, 0, "", stdout_json, None)
    }
}

#[cfg(windows)]
use win_helper::{write_fake_mpv, write_fake_ytdlp};

#[cfg(windows)]
const ARGV_READY_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(windows))]
const ARGV_READY_TIMEOUT: Duration = Duration::from_secs(3);

fn event_timeout(unix_default: Duration) -> Duration {
    if cfg!(windows) {
        unix_default.max(Duration::from_secs(10))
    } else {
        unix_default
    }
}

fn read_argv_when_ready(log: &Path) -> Vec<String> {
    let deadline = Instant::now() + ARGV_READY_TIMEOUT;
    loop {
        if let Ok(text) = fs::read_to_string(log) {
            let lines: Vec<String> = text.lines().map(String::from).collect();
            if !lines.is_empty() {
                return lines;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fake mpv argv log: {}",
            log.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn collect_events_until(
    rx: &Receiver<EngineEvent>,
    timeout: Duration,
    mut pred: impl FnMut(&[EngineEvent]) -> bool,
) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        if pred(&events) {
            return events;
        }
        thread::sleep(Duration::from_millis(10));
    }
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    events
}

fn assert_no_redline_args(argv: &[String], forbid_log_file: bool) {
    for arg in argv {
        assert!(
            !arg.contains("cookies-file") && !arg.contains("--cookies="),
            "红线违规：出现 cookies 参数: {arg}"
        );
        if forbid_log_file {
            assert!(
                arg != "--log-file" && !arg.starts_with("--log-file="),
                "红线违规：静默态出现 --log-file: {arg}"
            );
        }
    }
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
    paths: Arc<Mutex<Vec<String>>>,
}

impl LoopbackServer {
    fn spawn(handler: impl Fn(&str) -> MockResponse + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let paths_c = Arc::clone(&paths);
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
                let path = raw
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                if path == "/__stop__" {
                    let _ = write_response(&mut stream, MockResponse::json("{}"));
                    break;
                }
                paths_c.lock().unwrap().push(path.clone());
                let resp = handler(&path);
                let _ = write_response(&mut stream, resp);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            handle: Some(handle),
            paths,
        }
    }

    fn recorded_paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        let host_port = self.base_url.trim_start_matches("http://");
        if let Ok(mut s) = TcpStream::connect(host_port) {
            let _ = write!(
                s,
                "GET /__stop__ HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
            );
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
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16384 {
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

fn fixed_probe_report() -> HardwareProbeReport {
    HardwareProbeReport {
        profile: DeviceProfile::from_hardware(1920, 1080, 60, Vec::new()),
        display_source: "mock".to_string(),
        gpu_source: "mock".to_string(),
        display_is_fallback: false,
        notes: Vec::new(),
    }
}

// ============================================================================
// 假平台后端（MpvIpc / ProcessGuard / MediaPause / SystemProxy / Clock）
// ============================================================================

struct InstantClock {
    now_ms: AtomicUsize,
}

impl InstantClock {
    fn new() -> Self {
        Self {
            now_ms: AtomicUsize::new(0),
        }
    }
}

impl Clock for InstantClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_ms.load(Ordering::Relaxed) as u64)
    }

    fn sleep(&self, dur: Duration) {
        self.now_ms
            .fetch_add(dur.as_millis() as usize, Ordering::Relaxed);
    }
}

fn fast_timeouts() -> CoordinatorTimeouts {
    CoordinatorTimeouts {
        quit_wait_pipe_gone: Duration::from_millis(50),
        pipe_gone_poll_interval: Duration::from_millis(10),
        force_kill_wait_pipe_gone: Duration::from_millis(50),
        tracked_terminate_wait: Duration::from_millis(50),
        tracked_wait_pipe_gone: Duration::from_millis(50),
        pipe_ready_timeout: Duration::from_millis(50),
        pipe_ready_poll_interval: Duration::from_millis(10),
        audio_add_delay: Duration::from_millis(10),
        ipc_reconnect_interval: Duration::from_millis(20),
        ipc_probe_timeout: Duration::from_millis(20),
        ipc_send_timeout: Duration::from_millis(20),
        ipc_connect_timeout: Duration::from_millis(20),
    }
}

struct FakeEventStream;

impl MpvEventStream for FakeEventStream {
    fn send_command(&mut self, _cmd: &MpvCommand) -> PlatformResult<()> {
        Ok(())
    }

    fn read_event(&mut self) -> PlatformResult<MpvEventRead> {
        thread::sleep(Duration::from_millis(20));
        Ok(MpvEventRead::Timeout)
    }
}

struct FakeMpvIpc {
    endpoint: String,
    probe_result: AtomicBool,
    probe_calls: AtomicUsize,
    commands: Mutex<Vec<MpvCommand>>,
}

impl FakeMpvIpc {
    fn new(endpoint: &str, ready: bool) -> Self {
        Self {
            endpoint: endpoint.to_string(),
            probe_result: AtomicBool::new(ready),
            probe_calls: AtomicUsize::new(0),
            commands: Mutex::new(Vec::new()),
        }
    }
}

impl MpvIpc for FakeMpvIpc {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn probe_endpoint(&self, _timeout: Duration) -> PlatformResult<bool> {
        self.probe_calls.fetch_add(1, Ordering::Relaxed);
        Ok(self.probe_result.load(Ordering::Acquire))
    }

    fn send_command(&self, cmd: &MpvCommand, _timeout: Duration) -> PlatformResult<()> {
        self.commands.lock().unwrap().push(cmd.clone());
        Ok(())
    }

    fn connect_events(&self, _timeout: Duration) -> PlatformResult<Box<dyn MpvEventStream>> {
        Ok(Box::new(FakeEventStream))
    }
}

struct FakeProcessGuard {
    list_calls: AtomicUsize,
}

impl ProcessGuard for FakeProcessGuard {
    fn path_case_sensitive(&self) -> bool {
        cfg!(not(windows))
    }

    fn list_candidate_processes(&self) -> PlatformResult<Vec<ProcessInfo>> {
        self.list_calls.fetch_add(1, Ordering::Relaxed);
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

struct FakeMediaPause {
    calls: AtomicUsize,
    idempotent: bool,
}

impl FakeMediaPause {
    fn new(idempotent: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            idempotent,
        }
    }
}

impl MediaPause for FakeMediaPause {
    fn pause_browser_media(&self) -> MediaPauseReport {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if self.idempotent {
            MediaPauseReport::Paused {
                targets: vec!["firefox.instance1".to_string()],
                failures: Vec::new(),
            }
        } else {
            MediaPauseReport::SentUnconfirmed {
                note: "已发送系统媒体暂停键，Windows 不回告结果，无法确认页面是否停了".to_string(),
            }
        }
    }

    fn is_idempotent(&self) -> bool {
        self.idempotent
    }
}

#[cfg(unix)]
struct FakeSystemProxy(Option<String>);

#[cfg(unix)]
impl SystemProxy for FakeSystemProxy {
    fn raw_system_proxy(&self) -> PlatformResult<Option<String>> {
        Ok(self.0.clone())
    }
}

fn spawn_bili_mock_server() -> LoopbackServer {
    LoopbackServer::spawn(|path| {
        if path.starts_with("/x/web-interface/nav") {
            MockResponse::json(
                r#"{"code":0,"data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#,
            )
        } else if path.starts_with("/x/web-interface/view") {
            MockResponse::json(
                r#"{"code":0,"data":{"title":"测试合集","pages":[{"page":1,"cid":101,"part":"第一P"},{"page":2,"cid":202,"part":"第二P"}]}}"#,
            )
        } else if path.starts_with("/x/player/wbi/playurl") {
            MockResponse::json(
                r#"{"code":0,"data":{"dash":{"video":[{"id":80,"bandwidth":5000000,"codecid":7,"codecs":"avc1","baseUrl":"https://cdn.local/bv_v.m4s"}],"audio":[{"id":30280,"bandwidth":192000,"codecs":"mp4a.40.2","baseUrl":"https://cdn.local/bv_a.m4s"}]}}}"#,
            )
        } else if path.starts_with("/pgc/view/web/season") {
            MockResponse::json(
                r#"{"code":0,"result":{"season_title":"测试番剧","episodes":[{"id":123456,"bvid":"BV1xx411c7mD","cid":303,"title":"1","long_title":"第一话"}]}}"#,
            )
        } else if path.starts_with("/pgc/review/user") {
            MockResponse::json(
                r#"{"code":0,"result":{"media":{"title":"测试电影","new_ep":{"id":999}}}}"#,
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
    })
}

fn make_base_config(
    tmp: &TempDir,
    bundle: PlatformBundle,
    fake_mpv: &Path,
    logger: DevLogger,
) -> PlaybackConfig {
    let mut cfg = PlaybackConfig::production(bundle, logger);
    cfg.mpv_path = Some(fake_mpv.to_path_buf());
    cfg.source_config_dir = Some(rust_config_dir());
    cfg.runtime_config_dir_override = Some(tmp.path().join("runtime-cfg"));
    cfg.clock = Arc::new(InstantClock::new());
    cfg.timeouts = fast_timeouts();
    cfg.no_proxy = true;
    cfg.probe_override = Some(fixed_probe_report());
    cfg
}

#[test]
fn bili_bv_full_flow_redlines_history_and_missing_backend_skip_once() {
    let tmp = TempDir::new("bv");
    let argv_log = tmp.path().join("mpv_argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");
    let srv = spawn_bili_mock_server();
    let fake_sess = "FAKE%2CGUI%2CSESS%2C0001";

    let mut cfg = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg.bili_api_base = Some(srv.base_url.clone());
    cfg.initial_sessdata = Sessdata::new(fake_sess);

    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(2),
        },
        &tx,
    );

    let argv = read_argv_when_ready(&argv_log);
    assert_no_redline_args(&argv, true);
    assert_eq!(argv[0], "https://cdn.local/bv_v.m4s");
    assert!(argv.contains(&"--audio-file=https://cdn.local/bv_a.m4s".to_string()));
    assert!(argv.iter().any(|a| a.starts_with(&format!(
        "--http-header-fields=Referer: https://www.bilibili.com,Cookie: SESSDATA={fake_sess}"
    ))));

    let events = collect_events_until(&rx, event_timeout(Duration::from_secs(2)), |evs| {
        evs.iter().any(|e| matches!(e, EngineEvent::History(_)))
    });
    let hist = events
        .iter()
        .find_map(|e| match e {
            EngineEvent::History(h) => Some(h),
            _ => None,
        })
        .expect("missing history event");
    assert_eq!(hist.platform, "B站");
    assert_eq!(hist.vid, "BV1xx411c7mD_p2");
    assert_eq!(hist.title, "测试合集 - P2 第二P");
    // 日志不泄露 SESSDATA，且明确说明跳过清退
    let logs: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::Log(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(logs.iter().all(|l| !l.contains(fake_sess)));
    assert_eq!(
        logs.iter()
            .filter(|l| l.contains("已跳过旧 mpv 清退"))
            .count(),
        1
    );
    assert_eq!(
        logs.iter()
            .filter(|l| l.contains("跳过剧集列表拉取"))
            .count(),
        1
    );

    // 第二次播放不重复刷「已跳过旧 mpv 清退」且复用 WBI 缓存（/nav 仅一次）
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );
    let events2 = collect_events_until(&rx, event_timeout(Duration::from_secs(2)), |evs| {
        evs.iter().any(|e| matches!(e, EngineEvent::History(_)))
    });
    let skip_count2 = events2
        .iter()
        .filter(|e| matches!(e, EngineEvent::Log(s) if s.contains("已跳过旧 mpv 清退")))
        .count();
    assert_eq!(skip_count2, 0);
    let nav_count = srv
        .recorded_paths()
        .iter()
        .filter(|p| p.starts_with("/x/web-interface/nav"))
        .count();
    assert_eq!(nav_count, 1);

    // update_sessdata 后 WBI 缓存失效
    engine.update_sessdata(&Sessdata::new("NEW_FAKE_TOKEN"));
    assert!(!engine.has_cached_wbi_keys());
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );
    let nav_count2 = srv
        .recorded_paths()
        .iter()
        .filter(|p| p.starts_with("/x/web-interface/nav"))
        .count();
    assert_eq!(nav_count2, 2);
}

#[cfg(unix)]
#[test]
fn bili_unlogged_and_api_auth_error_emit_clear_messages() {
    let tmp = TempDir::new("bili-auth");
    let argv_log = tmp.path().join("mpv_argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");

    // 1) 未登录（空 Sessdata）：不崩、不调 mpv、明说未登录
    let cfg = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv,
        DevLogger::disabled(),
    );
    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );
    let evs = collect_events_until(&rx, Duration::from_secs(1), |e| !e.is_empty());
    assert!(evs.iter().any(
        |e| matches!(e, EngineEvent::Log(s) if s.contains("未登录") && s.contains("重新登录"))
    ));
    assert!(!argv_log.exists());

    // 2) /nav 返回 -101（SESSDATA 无效）：明说无效/过期提示重新登录
    let srv_bad =
        LoopbackServer::spawn(|_| MockResponse::json(r#"{"code":-101,"message":"账号未登录"}"#));
    let mut cfg2 = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg2.bili_api_base = Some(srv_bad.base_url.clone());
    cfg2.initial_sessdata = Sessdata::new("EXPIRED_FAKE_TOKEN");
    let mut engine2 = RealPlaybackEngine::new(cfg2, || {});
    engine2.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );
    let evs2 = collect_events_until(&rx, Duration::from_secs(1), |e| {
        e.iter()
            .any(|x| matches!(x, EngineEvent::Log(s) if s.contains("无效") || s.contains("过期")))
    });
    assert!(evs2
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("重新登录"))));
}

#[cfg(unix)]
#[test]
fn bangumi_ep_uses_pgc_api_and_dev_logger_controls_log_file() {
    let tmp = TempDir::new("pgc");
    let argv_log = tmp.path().join("mpv_argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");
    let srv = spawn_bili_mock_server();

    // 开启开发日志时，MpvLaunch.log_file 透传 --log-file=
    let log_dir = tmp.path().join("dev-logs");
    let dev_logger = DevLogger::with_policy(Some(log_dir.clone()), false, Some("1".to_string()));
    let mut cfg = make_base_config(&tmp, PlatformBundle::unavailable(), &fake_mpv, dev_logger);
    cfg.bili_api_base = Some(srv.base_url.clone());
    cfg.initial_sessdata = Sessdata::new("PGC_FAKE_SESS");

    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();
    engine.play(
        &MatchedLink {
            kind: LinkKind::Episode,
            id: "123456".to_string(),
            page: None,
        },
        &tx,
    );

    let argv = read_argv_when_ready(&argv_log);
    assert_no_redline_args(&argv, false);
    assert_eq!(argv[0], "https://cdn.local/pgc_v.m4s");
    assert!(argv.contains(&"--audio-file=https://cdn.local/pgc_a.m4s".to_string()));
    assert!(argv
        .iter()
        .any(|a| a.starts_with("--log-file=") && a.ends_with("mpv.log")));

    let paths = srv.recorded_paths();
    assert!(paths
        .iter()
        .any(|p| p.starts_with("/pgc/player/web/playurl")));
    assert!(!paths.iter().any(|p| p.starts_with("/x/player/wbi/playurl")));

    let events = collect_events_until(&rx, event_timeout(Duration::from_secs(2)), |evs| {
        evs.iter().any(|e| matches!(e, EngineEvent::History(_)))
    });
    assert!(events.iter().any(
        |e| matches!(e, EngineEvent::History(h) if h.platform == "番剧" && h.vid == "ep123456")
    ));
}

#[cfg(unix)]
#[test]
fn youtube_direct_throttle_cache_reuse_and_botcheck_fallback() {
    let tmp = TempDir::new("yt");
    let argv_log = tmp.path().join("yt_argv.txt");
    let ytdlp_calls_log = tmp.path().join("ytdlp_calls.log");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");

    let probe_hits = Arc::new(AtomicUsize::new(0));
    let probe_hits_c = Arc::clone(&probe_hits);
    let cdn = LoopbackServer::spawn(move |path| {
        if path.starts_with("/throttled/") {
            probe_hits_c.fetch_add(1, Ordering::Relaxed);
            MockResponse {
                status: 403,
                reason: "Forbidden",
                headers: vec![],
                body: "blocked".into(),
            }
        } else {
            MockResponse {
                status: 206,
                reason: "Partial Content",
                headers: vec![("Content-Range".into(), "bytes 0-0/10485760".into())],
                body: "x".into(),
            }
        }
    });

    // 1) 直链 206 不限流
    let ytdlp_ok = tmp.path().join("yt-dlp-ok.sh");
    let ok_json = format!(
        r#"{{"title":"YT Direct OK","http_headers":{{"User-Agent":"MockUA/1.0","Accept":"*/*"}},"formats":[{{"format_id":"299","url":"{base}/ok/v.mp4","protocol":"https","vcodec":"avc1","acodec":"none","width":1920,"height":1080,"fps":60,"tbr":5000,"filesize":10485760}},{{"format_id":"251","url":"{base}/ok/a.webm","protocol":"https","vcodec":"none","acodec":"opus","abr":160}}]}}"#,
        base = cdn.base_url
    );
    write_executable(
        &ytdlp_ok,
        &format!("#!/bin/sh\nprintf '%s\\n' '{ok_json}'\n"),
    );

    // 注入带密码的假系统代理，确认日志脱敏
    let bundle_proxy = PlatformBundle {
        system_proxy: Some(Arc::new(FakeSystemProxy(Some(
            "http://alice:supersecret@127.0.0.1:7890".to_string(),
        )))),
        ..PlatformBundle::unavailable()
    };
    let mut cfg_ok = make_base_config(&tmp, bundle_proxy, &fake_mpv, DevLogger::disabled());
    cfg_ok.ytdlp_path = Some(ytdlp_ok);
    cfg_ok.no_proxy = false;
    cfg_ok.get_env = Arc::new(|_| None);
    let mut engine_ok = RealPlaybackEngine::new(cfg_ok, || {});
    let (tx, rx) = mpsc::channel();
    engine_ok.play(
        &MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        },
        &tx,
    );
    let argv_ok = read_argv_when_ready(&argv_log);
    assert_no_redline_args(&argv_ok, true);
    assert_eq!(argv_ok[0], format!("{}/ok/v.mp4", cdn.base_url));
    assert!(argv_ok.contains(&format!("--audio-file={}/ok/a.webm", cdn.base_url)));
    let ok_events = collect_events_until(&rx, Duration::from_secs(2), |evs| {
        evs.iter().any(|e| matches!(e, EngineEvent::History(_)))
    });
    assert!(ok_events
        .iter()
        .all(|e| !matches!(e, EngineEvent::Log(s) if s.contains("supersecret"))));
    assert!(ok_events
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("http://***@127.0.0.1:7890"))));

    // 2) 会话级限流缓存复用：第 1 次 403 → 重调 android；第 2 次直接 android 且不再发 403 探测
    let argv_log_th1 = tmp.path().join("yt_th1_argv.txt");
    let fake_mpv_th1 = write_fake_mpv(tmp.path(), &argv_log_th1, 0, "");
    let ytdlp_throttle = tmp.path().join("yt-dlp-throttle.sh");
    let first_json = format!(
        r#"{{"title":"YT First","formats":[{{"format_id":"299","url":"{base}/throttled/v.mp4","protocol":"https","vcodec":"avc1","acodec":"none","width":1920,"height":1080,"fps":30,"tbr":4000,"filesize":10485760}},{{"format_id":"140","url":"{base}/throttled/a.m4a","protocol":"https","vcodec":"none","acodec":"mp4a.40.2","abr":128}}]}}"#,
        base = cdn.base_url
    );
    let android_json = format!(
        r#"{{"title":"YT Android","formats":[{{"format_id":"18","url":"{base}/ok/android.mp4","protocol":"https","vcodec":"avc1","acodec":"mp4a.40.2","width":640,"height":360,"fps":30,"tbr":600}}]}}"#,
        base = cdn.base_url
    );
    write_executable(
        &ytdlp_throttle,
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *player_client=android*)\n\
                 printf 'android\\n' >> '{calls}'\n\
                 printf '%s\\n' '{android}'\n\
                 ;;\n\
               *)\n\
                 printf 'normal\\n' >> '{calls}'\n\
                 printf '%s\\n' '{first}'\n\
                 ;;\n\
             esac\n",
            calls = ytdlp_calls_log.display(),
            android = android_json,
            first = first_json,
        ),
    );
    let fake_now = Arc::new(AtomicUsize::new(1000));
    let fake_now_c = Arc::clone(&fake_now);
    let mut cfg_th = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv_th1,
        DevLogger::disabled(),
    );
    cfg_th.ytdlp_path = Some(ytdlp_throttle);
    cfg_th.now_secs = Arc::new(move || fake_now_c.load(Ordering::Relaxed) as f64);
    let mut engine_th = RealPlaybackEngine::new(cfg_th, || {});
    let (tx_th, rx_th) = mpsc::channel();

    // 第 1 次播放：normal → 403 探测 → android
    engine_th.play(
        &MatchedLink {
            kind: LinkKind::Youtube,
            id: "aaaaaaaaaaa".to_string(),
            page: None,
        },
        &tx_th,
    );
    let argv_th1 = read_argv_when_ready(&argv_log_th1);
    assert_eq!(argv_th1[0], format!("{}/ok/android.mp4", cdn.base_url));
    assert_eq!(probe_hits.load(Ordering::Relaxed), 1);

    // 等第一次假 mpv 退出并删掉日志，确保第二次读取的是新输出
    let _ = collect_events_until(&rx_th, Duration::from_secs(2), |evs| {
        evs.iter()
            .any(|e| matches!(e, EngineEvent::History(h) if h.vid == "aaaaaaaaaaa"))
    });
    // 第 2 次播放（TTL 内）：直接命中缓存 android，不再走 normal 也不再发探测请求
    fake_now.store(1060, Ordering::Relaxed);
    let _ = fs::remove_file(&argv_log_th1);
    engine_th.play(
        &MatchedLink {
            kind: LinkKind::Youtube,
            id: "bbbbbbbbbbb".to_string(),
            page: None,
        },
        &tx_th,
    );
    let argv_th2 = read_argv_when_ready(&argv_log_th1);
    assert_eq!(argv_th2[0], format!("{}/ok/android.mp4", cdn.base_url));
    assert_eq!(probe_hits.load(Ordering::Relaxed), 1);
    let calls: Vec<String> = fs::read_to_string(&ytdlp_calls_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(calls, vec!["normal", "android", "android"]);

    // 3) Bot-check 回退 ytdl_hook
    let argv_log_bot = tmp.path().join("yt_bot_argv.txt");
    let fake_mpv_bot = write_fake_mpv(tmp.path(), &argv_log_bot, 0, "");
    let ytdlp_bot = tmp.path().join("yt-dlp-bot.sh");
    write_executable(
        &ytdlp_bot,
        "#!/bin/sh\necho \"ERROR: Sign in to confirm you're not a bot\" >&2\nexit 1\n",
    );
    let mut cfg_bot = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv_bot,
        DevLogger::disabled(),
    );
    cfg_bot.ytdlp_path = Some(ytdlp_bot);
    let mut engine_bot = RealPlaybackEngine::new(cfg_bot, || {});
    let (tx_bot, rx_bot) = mpsc::channel();
    engine_bot.play(
        &MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        },
        &tx_bot,
    );
    let argv_bot = read_argv_when_ready(&argv_log_bot);
    assert_no_redline_args(&argv_bot, true);
    assert_eq!(argv_bot[0], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert!(argv_bot
        .iter()
        .any(|a| a.starts_with("--script-opts=ytdl_hook-ytdl_path=")));
    let bot_events = collect_events_until(&rx_bot, Duration::from_secs(2), |evs| {
        evs.iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("人机验证")))
    });
    assert!(bot_events
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("人机验证"))));
}

#[test]
fn early_exit_is_reported_to_gui_log() {
    let tmp = TempDir::new("early-exit");
    let argv_log = tmp.path().join("mpv_argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 2, "ERROR: Cannot open stream");
    let srv = spawn_bili_mock_server();

    let mut cfg = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg.bili_api_base = Some(srv.base_url.clone());
    cfg.initial_sessdata = Sessdata::new("FAKE_EARLY_EXIT");

    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );

    let events = collect_events_until(&rx, event_timeout(Duration::from_secs(3)), |evs| {
        evs.iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("早期退出")))
    });
    assert!(events.iter().any(
        |e| matches!(e, EngineEvent::Log(s) if s.contains("早期退出") && s.contains("Cannot open"))
    ));
}

#[test]
fn md_and_youtube_clear_episode_state_and_backends_are_invoked() {
    let tmp = TempDir::new("episodes");
    let argv_log = tmp.path().join("mpv_argv.txt");
    let fake_mpv = write_fake_mpv(tmp.path(), &argv_log, 0, "");
    let srv = spawn_bili_mock_server();

    #[cfg(windows)]
    let fake_ipc_endpoint = r"\\.\pipe\fake-bili-ipc";
    #[cfg(not(windows))]
    let fake_ipc_endpoint = "/tmp/fake-bili-ipc.sock";
    let ipc = Arc::new(FakeMpvIpc::new(fake_ipc_endpoint, false));
    let guard = Arc::new(FakeProcessGuard {
        list_calls: AtomicUsize::new(0),
    });
    let media_pause = Arc::new(FakeMediaPause::new(false));

    let bundle = PlatformBundle {
        mpv_ipc: Some(ipc.clone()),
        process_guard: Some(guard.clone()),
        media_pause: Some(media_pause.clone()),
        ..PlatformBundle::unavailable()
    };

    let ytdlp_ok = write_fake_ytdlp(
        tmp.path(),
        r#"{"title":"YT Clear","formats":[{"format_id":"18","url":"https://cdn.local/yt.mp4","protocol":"https","vcodec":"avc1","acodec":"mp4a.40.2","width":640,"height":360,"fps":30,"tbr":600}]}"#,
    );

    let mut cfg = make_base_config(&tmp, bundle, &fake_mpv, DevLogger::disabled());
    cfg.bili_api_base = Some(srv.base_url.clone());
    cfg.ytdlp_path = Some(ytdlp_ok);
    cfg.initial_sessdata = Sessdata::new("FAKE_EP_SESS");

    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();

    // 1) 播 BV（含 2 个分 P）：episode_snapshot len=2，且触发 media_pause 与管道未就绪警告
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(2),
        },
        &tx,
    );
    let snap_bv = engine
        .episode_snapshot()
        .expect("episode controller active");
    assert_eq!(snap_bv.len, 2);
    assert_eq!(snap_bv.index, 1);
    assert!(media_pause.calls.load(Ordering::Acquire) >= 1);
    assert!(ipc.probe_calls.load(Ordering::Relaxed) >= 2);
    let evs = collect_events_until(&rx, event_timeout(Duration::from_secs(2)), |e| {
        e.iter()
            .any(|x| matches!(x, EngineEvent::Log(s) if s.contains("没能建立")))
    });
    assert!(evs
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("没能建立"))));

    // 2) 播 MD：必须清空剧集状态（红线 20）
    engine.play(
        &MatchedLink {
            kind: LinkKind::Media,
            id: "28229".to_string(),
            page: None,
        },
        &tx,
    );
    let snap_md = engine.episode_snapshot().unwrap();
    assert_eq!(snap_md.len, 0);
    assert_eq!(snap_md.index, -1);
    assert!(snap_md.gen > snap_bv.gen);

    // 3) 再播 BV 设回剧集，然后播 YouTube：必须再次清空（红线 20）
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );
    let snap_bv2 = engine.episode_snapshot().unwrap();
    assert_eq!(snap_bv2.len, 2);

    engine.play(
        &MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        },
        &tx,
    );
    let snap_yt = engine.episode_snapshot().unwrap();
    assert_eq!(snap_yt.len, 0);
    assert_eq!(snap_yt.index, -1);
    assert!(snap_yt.gen > snap_bv2.gen);
}

#[cfg(unix)]
#[test]
fn bili_playurl_failure_keeps_episode_state_empty_and_no_loaded_event() {
    let tmp = TempDir::new("playurl-fail-ep");
    let spawn_log = tmp.path().join("mpv_spawns.txt");
    let fake_mpv = tmp.path().join("fake-mpv-count.sh");
    write_executable(
        &fake_mpv,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nexit 0\n",
            spawn_log.display()
        ),
    );

    let fail_playurl = Arc::new(AtomicBool::new(false));
    let fail_playurl_srv = Arc::clone(&fail_playurl);
    let srv = LoopbackServer::spawn(move |path| {
        if path.starts_with("/x/web-interface/nav") {
            MockResponse::json(
                r#"{"code":0,"data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#,
            )
        } else if path.starts_with("/x/web-interface/view") {
            MockResponse::json(
                r#"{"code":0,"data":{"title":"测试合集","pages":[{"page":1,"cid":101,"part":"第一P"},{"page":2,"cid":202,"part":"第二P"}]}}"#,
            )
        } else if path.starts_with("/x/player/wbi/playurl") {
            if fail_playurl_srv.load(Ordering::Acquire) {
                MockResponse::json(r#"{"code":-404,"message":"playurl unavailable"}"#)
            } else {
                MockResponse::json(
                    r#"{"code":0,"data":{"dash":{"video":[{"id":80,"bandwidth":5000000,"codecid":7,"codecs":"avc1","baseUrl":"https://cdn.local/bv_v.m4s"}],"audio":[{"id":30280,"bandwidth":192000,"codecs":"mp4a.40.2","baseUrl":"https://cdn.local/bv_a.m4s"}]}}}"#,
                )
            }
        } else {
            MockResponse {
                status: 404,
                reason: "Not Found",
                headers: vec![],
                body: "{}".into(),
            }
        }
    });

    let ipc = Arc::new(FakeMpvIpc::new("/tmp/fake-bili-ep-fail.sock", false));
    let guard = Arc::new(FakeProcessGuard {
        list_calls: AtomicUsize::new(0),
    });
    let bundle = PlatformBundle {
        mpv_ipc: Some(ipc),
        process_guard: Some(guard),
        ..PlatformBundle::unavailable()
    };

    let mut cfg = make_base_config(&tmp, bundle, &fake_mpv, DevLogger::disabled());
    cfg.bili_api_base = Some(srv.base_url.clone());
    cfg.initial_sessdata = Sessdata::new("FAKE_EP_FAIL_SESS");

    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();

    // 1) 第一次播放成功，确认剧集上下文已建立且发出 EpisodesLoaded
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(2),
        },
        &tx,
    );
    let snap_ok = engine
        .episode_snapshot()
        .expect("episode controller active");
    assert_eq!(snap_ok.len, 2);
    assert_eq!(snap_ok.index, 1);
    let ok_evs = collect_events_until(&rx, Duration::from_secs(2), |evs| {
        evs.iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("剧集列表 2 集")))
    });
    assert!(ok_evs.iter().any(|e| matches!(
        e,
        EngineEvent::Log(s) if s.contains("剧集列表 2 集") && s.contains("切集和自动连播")
    )));

    // 等待第一次假 mpv 确实启动并写入一次 spawn 记录，避免与第二次断言竞争
    let first_spawns = read_argv_when_ready(&spawn_log);
    assert_eq!(first_spawns.len(), 1);

    // 2) 切到「剧集列表 fetch 成功但 playurl 失败」
    fail_playurl.store(true, Ordering::Release);
    engine.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );

    let fail_evs = collect_events_until(&rx, Duration::from_secs(2), |evs| {
        evs.iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("playurl unavailable")))
    });
    assert!(
        fail_evs
            .iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("playurl unavailable"))),
        "expected playurl failure event, got: {fail_evs:?}"
    );
    assert!(
        fail_evs
            .iter()
            .all(|e| !matches!(e, EngineEvent::Log(s) if s.contains("剧集列表"))),
        "EpisodesLoaded must not be emitted when playurl fails: {fail_evs:?}"
    );
    let spawns_after: Vec<String> = fs::read_to_string(&spawn_log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        spawns_after.len(),
        1,
        "mpv must not be spawned on playurl failure: {spawns_after:?}"
    );

    let snap_after = engine.episode_snapshot().unwrap();
    assert_eq!(snap_after.len, 0);
    assert_eq!(snap_after.index, -1);
    assert!(snap_after.current.is_none());
    assert!(snap_after.gen > snap_ok.gen);
}

#[cfg(unix)]
#[test]
fn media_pause_repause_runs_only_for_idempotent_backend() {
    let tmp = TempDir::new("media_repause");
    let srv = spawn_bili_mock_server();
    let spawn_log = tmp.path().join("mpv-spawns.log");
    let fake_mpv = write_fake_mpv(tmp.path(), &spawn_log, 0, "ok");

    // 1) 幂等后端：起播前调一次 + spawn 后延迟补发一次，日志含「补发暂停浏览器媒体」
    let idem_pause = Arc::new(FakeMediaPause::new(true));
    let mut cfg_idem = make_base_config(
        &tmp,
        PlatformBundle {
            media_pause: Some(idem_pause.clone()),
            ..PlatformBundle::unavailable()
        },
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg_idem.bili_api_base = Some(srv.base_url.clone());
    cfg_idem.initial_sessdata = Sessdata::new("FAKE_REPAUSE_SESS");
    cfg_idem.media_repause_delay = Duration::from_millis(20);

    let mut engine_idem = RealPlaybackEngine::new(cfg_idem, || {});
    let (tx, rx) = mpsc::channel();
    engine_idem.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx,
    );
    let evs = collect_events_until(&rx, Duration::from_secs(2), |e| {
        e.iter()
            .any(|x| matches!(x, EngineEvent::Log(s) if s.contains("补发暂停浏览器媒体")))
    });
    assert!(evs
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("暂停浏览器媒体：已发送 Pause"))));
    assert!(evs
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("补发暂停浏览器媒体"))));
    assert_eq!(idem_pause.calls.load(Ordering::Acquire), 2);
    drop(engine_idem);

    // 2) 非幂等后端（Windows 切换键模型）：只调一次，绝不补发
    let non_idem_pause = Arc::new(FakeMediaPause::new(false));
    let mut cfg_non = make_base_config(
        &tmp,
        PlatformBundle {
            media_pause: Some(non_idem_pause.clone()),
            ..PlatformBundle::unavailable()
        },
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg_non.bili_api_base = Some(srv.base_url.clone());
    cfg_non.initial_sessdata = Sessdata::new("FAKE_REPAUSE_SESS");
    cfg_non.media_repause_delay = Duration::from_millis(20);

    let mut engine_non = RealPlaybackEngine::new(cfg_non, || {});
    let (tx2, rx2) = mpsc::channel();
    engine_non.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx2,
    );
    thread::sleep(Duration::from_millis(100));
    let evs2: Vec<EngineEvent> = rx2.try_iter().collect();
    assert!(evs2
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("无法确认"))));
    assert!(evs2
        .iter()
        .all(|e| !matches!(e, EngineEvent::Log(s) if s.contains("补发暂停浏览器媒体"))));
    assert_eq!(non_idem_pause.calls.load(Ordering::Acquire), 1);
    drop(engine_non);
}

#[cfg(unix)]
#[test]
fn media_pause_skips_non_idempotent_when_page_paused_but_still_runs_idempotent() {
    let tmp = TempDir::new("media_pause_flag");
    let srv = spawn_bili_mock_server();
    let spawn_log = tmp.path().join("mpv-spawns.log");
    let fake_mpv = write_fake_mpv(tmp.path(), &spawn_log, 0, "ok");

    // 1) 非幂等后端 + page_paused=true：跳过媒体键（调用 0 次）、打明确日志、mpv 照常 spawn
    let non_idem_pause = Arc::new(FakeMediaPause::new(false));
    let mut cfg_non = make_base_config(
        &tmp,
        PlatformBundle {
            media_pause: Some(non_idem_pause.clone()),
            ..PlatformBundle::unavailable()
        },
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg_non.bili_api_base = Some(srv.base_url.clone());
    cfg_non.initial_sessdata = Sessdata::new("FAKE_SKIP_PAUSE_SESS");
    cfg_non.media_repause_delay = Duration::from_millis(20);

    let mut engine_non = RealPlaybackEngine::new(cfg_non, || {});
    let (tx_non, rx_non) = mpsc::channel();
    engine_non.play_with_page_paused(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &PagePausedFlag::new(true),
        &tx_non,
    );
    thread::sleep(Duration::from_millis(100));
    let evs_non: Vec<EngineEvent> = rx_non.try_iter().collect();
    assert_eq!(non_idem_pause.calls.load(Ordering::Acquire), 0);
    assert!(
        evs_non.iter().any(|e| matches!(
            e,
            EngineEvent::Log(s) if s.contains("脚本已暂停页面，跳过系统媒体键")
        )),
        "expected skip log, got: {evs_non:?}"
    );
    assert!(
        spawn_log.exists(),
        "mpv must still spawn when media pause is skipped"
    );
    let spawns_after_non = fs::read_to_string(&spawn_log).unwrap_or_default();
    assert!(
        !spawns_after_non.trim().is_empty(),
        "fake mpv argv log must be non-empty"
    );
    assert!(
        evs_non
            .iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("已启动 mpv"))),
        "expected MpvStarted log, got: {evs_non:?}"
    );
    drop(engine_non);

    // 2) 幂等后端 + page_paused=true：照发首发 + 延迟补发（调用 2 次）
    let idem_pause = Arc::new(FakeMediaPause::new(true));
    let mut cfg_idem = make_base_config(
        &tmp,
        PlatformBundle {
            media_pause: Some(idem_pause.clone()),
            ..PlatformBundle::unavailable()
        },
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg_idem.bili_api_base = Some(srv.base_url.clone());
    cfg_idem.initial_sessdata = Sessdata::new("FAKE_IDEM_PAUSE_SESS");
    cfg_idem.media_repause_delay = Duration::from_millis(20);

    let mut engine_idem = RealPlaybackEngine::new(cfg_idem, || {});
    let (tx_idem, rx_idem) = mpsc::channel();
    engine_idem.play_with_page_paused(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &PagePausedFlag::new(true),
        &tx_idem,
    );
    let evs_idem = collect_events_until(&rx_idem, Duration::from_secs(2), |e| {
        e.iter()
            .any(|x| matches!(x, EngineEvent::Log(s) if s.contains("补发暂停浏览器媒体")))
    });
    assert!(evs_idem
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("暂停浏览器媒体：已发送 Pause"))));
    assert_eq!(idem_pause.calls.load(Ordering::Acquire), 2);
    drop(engine_idem);
}

#[cfg(unix)]
#[test]
fn ytdlp_cancel_aborts_without_fallback_mpv_or_history() {
    let tmp = TempDir::new("cancel_no_fallback");
    let spawn_log = tmp.path().join("mpv-spawns.log");
    let fake_mpv = write_fake_mpv(tmp.path(), &spawn_log, 0, "ok");

    let started_marker = tmp.path().join("ytdlp-started");
    let fake_ytdlp = tmp.path().join("fake-ytdlp-hang.sh");
    let script = format!(
        "#!/bin/sh\necho started > '{}'\nsleep 30\n",
        started_marker.display()
    );
    fs::write(&fake_ytdlp, script).unwrap();
    let mut perms = fs::metadata(&fake_ytdlp).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_ytdlp, perms).unwrap();

    let token = CancelToken::new();
    let token_trigger = token.clone();
    let mut cfg = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg.ytdlp_path = Some(fake_ytdlp);
    cfg.cancel_token = Some(token);

    let mut engine = RealPlaybackEngine::new(cfg, || {});
    let (tx, rx) = mpsc::channel();
    let play_thread = thread::spawn(move || {
        engine.play(
            &MatchedLink {
                kind: LinkKind::Youtube,
                id: "dQw4w9WgXcQ".to_string(),
                page: None,
            },
            &tx,
        );
        engine
    });

    // 等假 yt-dlp 真正跑起来后再触发取消
    let deadline = Instant::now() + Duration::from_secs(3);
    while !started_marker.exists() {
        assert!(Instant::now() < deadline, "fake yt-dlp did not start");
        thread::sleep(Duration::from_millis(10));
    }

    let t0 = Instant::now();
    token_trigger.cancel();
    let mut engine = play_thread.join().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "cancel play() took too long: {:?}",
        t0.elapsed()
    );

    let evs: Vec<EngineEvent> = rx.try_iter().collect();
    assert!(
        evs.iter()
            .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("已取消"))),
        "expected cancelled log, got: {evs:?}"
    );
    assert!(
        evs.iter().all(|e| !matches!(e, EngineEvent::History(_))),
        "cancelled play must not emit history: {evs:?}"
    );
    assert!(
        !spawn_log.exists(),
        "cancelled yt-dlp must NOT fallback to launching mpv"
    );

    // 再验证 B 站路径在令牌已取消时也不起播 mpv、不写历史
    let srv = spawn_bili_mock_server();
    let mut cfg_bili = make_base_config(
        &tmp,
        PlatformBundle::unavailable(),
        &fake_mpv,
        DevLogger::disabled(),
    );
    cfg_bili.bili_api_base = Some(srv.base_url.clone());
    cfg_bili.initial_sessdata = Sessdata::new("FAKE_CANCEL_SESS");
    cfg_bili.cancel_token = Some(token_trigger);
    let mut engine_bili = RealPlaybackEngine::new(cfg_bili, || {});
    let (tx_b, rx_b) = mpsc::channel();
    engine_bili.play(
        &MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        },
        &tx_b,
    );
    let bili_evs: Vec<EngineEvent> = rx_b.try_iter().collect();
    assert!(bili_evs
        .iter()
        .any(|e| matches!(e, EngineEvent::Log(s) if s.contains("已取消"))));
    assert!(bili_evs
        .iter()
        .all(|e| !matches!(e, EngineEvent::History(_))));
    assert!(
        !spawn_log.exists(),
        "cancelled Bili playback must NOT launch mpv"
    );
    let _ = &mut engine;
}
