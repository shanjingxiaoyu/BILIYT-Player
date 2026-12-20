//! `yt-dlp -J` 子进程运行器（可执行路径可注入、超时控制、bot-check 检测）。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 的 `_run_ytdlp_json`，并复用
//! `biliyt_core::yt::{is_bot_check_stderr, extract_ytdlp_error_line}`。

use biliyt_core::yt::{extract_ytdlp_error_line, is_bot_check_stderr};
use serde_json::Value;
use std::env;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFAULT_YTDLP_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_SOCKET_TIMEOUT_SECS: u64 = 8;

#[derive(Debug, Clone)]
pub struct YtdlpConfig {
    pub executable: PathBuf,
    pub timeout: Duration,
    pub socket_timeout_secs: u64,
}

impl YtdlpConfig {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            timeout: DEFAULT_YTDLP_TIMEOUT,
            socket_timeout_secs: DEFAULT_SOCKET_TIMEOUT_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YtdlpError {
    NotFound(PathBuf),
    SpawnFailed(String),
    Timeout(Duration),
    BotCheck { message: String },
    ProcessFailed { code: i32, message: String },
    InvalidJson(String),
}

impl YtdlpError {
    pub fn is_bot_check(&self) -> bool {
        matches!(self, YtdlpError::BotCheck { .. })
    }
}

impl fmt::Display for YtdlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            YtdlpError::NotFound(p) => write!(f, "未找到 yt-dlp 可执行文件: {}", p.display()),
            YtdlpError::SpawnFailed(m) => write!(f, "启动 yt-dlp 失败: {m}"),
            YtdlpError::Timeout(d) => write!(f, "yt-dlp 执行超时 ({:.1}s)", d.as_secs_f64()),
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

/// 解析可用的 `yt-dlp` 路径（显式传入 → `BILIYT_YTDLP_PATH` → Unix `~/.local/bin/yt-dlp` → `PATH`）。
///
/// 不写死系统旧版路径（例如 `/usr/bin/yt-dlp`），调用方与测试可直接注入路径。
pub fn discover_ytdlp_executable(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit.filter(|p| p.is_file()) {
        return Some(p.to_path_buf());
    }
    if let Some(env_p) = env::var_os("BILIYT_YTDLP_PATH") {
        let p = PathBuf::from(env_p);
        if p.is_file() {
            return Some(p);
        }
    }
    #[cfg(unix)]
    if let Some(home) = env::var_os("HOME") {
        let local = PathBuf::from(home).join(".local/bin/yt-dlp");
        if local.is_file() {
            return Some(local);
        }
    }
    let bin_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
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
        if !self.config.executable.is_file() {
            return Err(YtdlpError::NotFound(self.config.executable.clone()));
        }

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

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| YtdlpError::SpawnFailed(e.to_string()))?;

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| YtdlpError::SpawnFailed("无法获取 stdout 管道".into()))?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| YtdlpError::SpawnFailed("无法获取 stderr 管道".into()))?;

        let out_handle = thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let err_handle = thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + self.config.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        return Err(YtdlpError::Timeout(self.config.timeout));
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(YtdlpError::SpawnFailed(e.to_string()));
                }
            }
        };

        let stdout_bytes = out_handle.join().unwrap_or_default();
        let stderr_bytes = err_handle.join().unwrap_or_default();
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
