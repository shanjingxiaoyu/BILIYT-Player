//! `yt-dlp -J` 子进程运行器（可执行路径可注入、超时控制、bot-check 检测）。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 的 `_run_ytdlp_json`，并复用
//! `biliyt_core::yt::{is_bot_check_stderr, extract_ytdlp_error_line}`。

use biliyt_core::yt::{extract_ytdlp_error_line, is_bot_check_stderr};
use serde_json::Value;
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 协作式取消令牌（用于退出时立即中止 `yt-dlp` 进程树、跳过回退起播与终止延迟补发）。
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

const DEFAULT_YTDLP_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_SOCKET_TIMEOUT_SECS: u64 = 8;
/// 子进程退出/超时后等待 stdout/stderr 排空线程的上限，防止孙进程握着管道导致无限阻塞。
const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
const PIPE_READ_CHUNK: usize = 8192;

#[derive(Debug, Clone)]
pub struct YtdlpConfig {
    pub executable: PathBuf,
    pub timeout: Duration,
    pub socket_timeout_secs: u64,
    /// 可选取消令牌。
    ///
    /// Unix 下仅在设置了令牌时才对 `yt-dlp` 调用 `process_group(0)` 并按进程组强杀；
    /// 不设令牌（CLI）不改进程组，避免用户按 Ctrl+C 时 `yt-dlp` 收不到 SIGINT 变孤儿，
    /// CLI 超时路径仍退回 `child.kill()`。
    pub cancel_token: Option<CancelToken>,
}

impl YtdlpConfig {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            timeout: DEFAULT_YTDLP_TIMEOUT,
            socket_timeout_secs: DEFAULT_SOCKET_TIMEOUT_SECS,
            cancel_token: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YtdlpError {
    NotFound(PathBuf),
    SpawnFailed(String),
    Timeout(Duration),
    Cancelled,
    BotCheck { message: String },
    ProcessFailed { code: i32, message: String },
    InvalidJson(String),
}

impl YtdlpError {
    pub fn is_bot_check(&self) -> bool {
        matches!(self, YtdlpError::BotCheck { .. })
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, YtdlpError::Cancelled)
    }
}

impl fmt::Display for YtdlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            YtdlpError::NotFound(p) => write!(f, "未找到 yt-dlp 可执行文件: {}", p.display()),
            YtdlpError::SpawnFailed(m) => write!(f, "启动 yt-dlp 失败: {m}"),
            YtdlpError::Timeout(d) => write!(f, "yt-dlp 执行超时 ({:.1}s)", d.as_secs_f64()),
            YtdlpError::Cancelled => write!(f, "yt-dlp 执行已取消"),
            YtdlpError::BotCheck { message } => {
                write!(f, "YouTube 人机验证触发: {message}")
            }
            YtdlpError::ProcessFailed { code, message } => {
                write!(f, "yt-dlp 执行失败 (exit={code}): {message}")
            }
            YtdlpError::InvalidJson(m) => write!(f, "yt-dlp JSON 解析失败: {m}"),
        }
    }
}

impl std::error::Error for YtdlpError {}

/// 按注入的目录与环境变量计算可用的 `yt-dlp` 路径（便于单元测试，不依赖真实 `current_exe`）：
/// 1. `explicit`（若传入则严格校验存在性，不存在直接返回 `None`）
/// 2. `env_override` / `BILIYT_YTDLP_PATH`（若非空则严格校验存在性，不存在直接返回 `None`）
/// 3. `exe_dir/mpv-portable/yt-dlp(.exe)`
/// 4. `exe_dir/yt-dlp(.exe)`
/// 5. Unix: `home_dir/.local/bin/yt-dlp`
/// 6. `path_var`（`PATH`）中的 `yt-dlp(.exe)`
pub fn discover_ytdlp_in(
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    exe_dir: Option<&Path>,
    home_dir: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(p) = env_override.filter(|p| !p.as_os_str().is_empty()) {
        return p.is_file().then(|| p.to_path_buf());
    }
    let bin_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    if let Some(dir) = exe_dir {
        let portable = dir.join("mpv-portable").join(bin_name);
        if portable.is_file() {
            return Some(portable);
        }
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    #[cfg(unix)]
    if let Some(home) = home_dir.filter(|h| !h.as_os_str().is_empty()) {
        let local = home.join(".local/bin/yt-dlp");
        if local.is_file() {
            return Some(local);
        }
    }
    #[cfg(not(unix))]
    let _ = home_dir;
    if let Some(pv) = path_var {
        for dir in env::split_paths(pv) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 解析可用的 `yt-dlp` 路径：
/// 显式传入 → `BILIYT_YTDLP_PATH` → exe 同级 `mpv-portable/yt-dlp(.exe)` → exe 同级 `yt-dlp(.exe)` → Unix `~/.local/bin/yt-dlp` → `PATH`。
///
/// 不写死系统旧版路径（例如 `/usr/bin/yt-dlp`），显式路径或环境变量指定但不存在时严格返回 `None`。
pub fn discover_ytdlp_executable(explicit: Option<&Path>) -> Option<PathBuf> {
    let env_override = env::var_os("BILIYT_YTDLP_PATH")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let home_dir = env::var_os("HOME").map(PathBuf::from);
    let path_var = env::var_os("PATH");
    discover_ytdlp_in(
        explicit,
        env_override.as_deref(),
        exe_dir.as_deref(),
        home_dir.as_deref(),
        path_var.as_deref(),
    )
}

#[derive(Debug, Clone)]
pub struct YtdlpRunner {
    config: YtdlpConfig,
}

impl YtdlpRunner {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            config: YtdlpConfig::new(executable),
        }
    }

    pub fn with_config(config: YtdlpConfig) -> Self {
        Self { config }
    }

    pub fn executable(&self) -> &Path {
        &self.config.executable
    }

    /// 执行 `yt-dlp --no-warnings -J --no-playlist --socket-timeout <N> ... -- <page_url>`。
    pub fn fetch_json(
        &self,
        page_url: &str,
        ytdlp_proxy: Option<&str>,
        extra_args: &[&str],
    ) -> Result<Value, YtdlpError> {
        if self
            .config
            .cancel_token
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
        {
            return Err(YtdlpError::Cancelled);
        }
        if !self.config.executable.is_file() {
            return Err(YtdlpError::NotFound(self.config.executable.clone()));
        }

        let has_cancel_token = self.config.cancel_token.is_some();

        let mut cmd = Command::new(&self.config.executable);
        cmd.arg("--no-warnings")
            .arg("-J")
            .arg("--no-playlist")
            .arg("--socket-timeout")
            .arg(self.config.socket_timeout_secs.to_string());
        if let Some(proxy) = ytdlp_proxy.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg(format!("--proxy={proxy}"));
        }
        for arg in extra_args {
            cmd.arg(arg);
        }
        cmd.arg("--").arg(page_url);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Unix：仅在带取消令牌时让 yt-dlp 自成进程组，便于取消/超时整组清退；
        // 不带令牌（CLI）不改进程组，确保 Ctrl+C 的 SIGINT 仍能直接送到 yt-dlp。
        #[cfg(unix)]
        if has_cancel_token {
            cmd.process_group(0);
        }

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| YtdlpError::SpawnFailed(e.to_string()))?;

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| YtdlpError::SpawnFailed("无法获取 stdout 管道".into()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| YtdlpError::SpawnFailed("无法获取 stderr 管道".into()))?;

        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let err_buf = Arc::new(Mutex::new(Vec::new()));
        let out_buf_c = Arc::clone(&out_buf);
        let err_buf_c = Arc::clone(&err_buf);
        let (out_done_tx, out_done_rx) = mpsc::channel();
        let (err_done_tx, err_done_rx) = mpsc::channel();

        let _ = thread::spawn(move || {
            read_pipe_into(stdout_pipe, &out_buf_c);
            let _ = out_done_tx.send(());
        });
        let _ = thread::spawn(move || {
            read_pipe_into(stderr_pipe, &err_buf_c);
            let _ = err_done_tx.send(());
        });

        let wait_pipes = |deadline: Instant| {
            let rem1 = deadline.saturating_duration_since(Instant::now());
            let _ = out_done_rx.recv_timeout(rem1);
            let rem2 = deadline.saturating_duration_since(Instant::now());
            let _ = err_done_rx.recv_timeout(rem2);
        };

        let deadline = Instant::now() + self.config.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if self
                        .config
                        .cancel_token
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                    {
                        kill_process_tree(&mut child, has_cancel_token);
                        let _ = child.wait();
                        wait_pipes(Instant::now() + PIPE_JOIN_TIMEOUT);
                        return Err(YtdlpError::Cancelled);
                    }
                    if Instant::now() >= deadline {
                        kill_process_tree(&mut child, has_cancel_token);
                        let _ = child.wait();
                        wait_pipes(Instant::now() + PIPE_JOIN_TIMEOUT);
                        return Err(YtdlpError::Timeout(self.config.timeout));
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    wait_pipes(Instant::now() + PIPE_JOIN_TIMEOUT);
                    return Err(YtdlpError::SpawnFailed(e.to_string()));
                }
            }
        };

        // 共享有界等待上限（1s），避免孙进程仍持有管道时无限 join；超时则按已有缓冲继续返回。
        wait_pipes(Instant::now() + PIPE_JOIN_TIMEOUT);
        let stdout_bytes = out_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let stderr_bytes = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);

        let is_bot = is_bot_check_stderr(&stderr);
        let code = status.code().unwrap_or(-1);
        if !status.success() || stdout.trim().is_empty() {
            let message = extract_ytdlp_error_line(&stderr, code);
            if is_bot {
                return Err(YtdlpError::BotCheck { message });
            }
            return Err(YtdlpError::ProcessFailed { code, message });
        }

        serde_json::from_str(&stdout).map_err(|e| YtdlpError::InvalidJson(e.to_string()))
    }
}

/// 强杀尚未回收的子进程（调用前必须已确认 `child.try_wait()` 返回 `Ok(None)`，避免 PID 复用）。
#[cfg(unix)]
fn kill_process_tree(child: &mut Child, in_own_process_group: bool) {
    if in_own_process_group {
        let pid = child.id() as i32;
        if pid > 0 {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // Linux 与 macOS 上 SIGKILL 均为 9。
            const SIGKILL: i32 = 9;
            // SAFETY: 调用方已确认 `child.try_wait()` 为 `Ok(None)`，子进程尚未 wait 回收，
            // PID/PGID 不会被复用；且 spawn 时已 `process_group(0)`，`-pid` 仅指向 yt-dlp 进程组。
            let rc = unsafe { kill(-pid, SIGKILL) };
            if rc == 0 {
                return;
            }
        }
    }
    let _ = child.kill();
}

/// Windows 下用 `taskkill /PID <pid> /T /F` 杀整棵子进程树（带 `CREATE_NO_WINDOW`），失败兜底 `child.kill()`。
#[cfg(windows)]
fn kill_process_tree(child: &mut Child, _in_own_process_group: bool) {
    let pid = child.id().to_string();
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid, "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if let Ok(status) = cmd.status() {
        if status.success() {
            return;
        }
    }
    let _ = child.kill();
}

#[cfg(not(any(unix, windows)))]
fn kill_process_tree(child: &mut Child, _in_own_process_group: bool) {
    let _ = child.kill();
}

fn read_pipe_into(mut pipe: impl Read, buf: &Mutex<Vec<u8>>) {
    let mut chunk = [0u8; PIPE_READ_CHUNK];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                guard.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}
