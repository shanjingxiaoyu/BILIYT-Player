//! 带超时的外部命令执行器（供 gsettings / dbus-send / xrandr / lspci / xdg-mime / 版本探测复用）。
//!
//! 所有外部命令均通过 [`CommandRunner`] 调用：
//! - 默认实现 [`ProcessCommandRunner`] 在 spawn 后立即用后台线程排空 stdout/stderr，
//!   再轮询 `try_wait()`，超时立即 `kill()` + `wait()` 并返回 [`CmdError::Timeout`]，绝不无限阻塞。
//! - 单元测试注入假 [`CommandRunner`]，不碰真实用户会话状态。

use std::borrow::Cow;
use std::fmt;
use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::traits::PlatformError;

/// `try_wait()` 轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 外部命令执行输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    /// 进程退出码；若被信号终止则为 `None`。
    pub status: Option<i32>,
    /// 标准输出字节。
    pub stdout: Vec<u8>,
    /// 标准错误字节。
    pub stderr: Vec<u8>,
}

impl CmdOutput {
    /// 构造退出码为 0 的输出（便捷测试辅助）。
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            status: Some(0),
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    /// 进程是否以退出码 0 正常结束。
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    /// 以 UTF-8 有损解码获取 stdout。
    pub fn stdout_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }

    /// 以 UTF-8 有损解码获取 stderr。
    pub fn stderr_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.stderr)
    }
}

/// 外部命令执行失败原因。
#[derive(Debug)]
pub enum CmdError {
    /// 可执行文件不存在（`ENOENT`）。
    NotFound(String),
    /// 执行超过限定时间，进程已被终止。
    Timeout { program: String, timeout: Duration },
    /// 其他 spawn / wait I/O 错误。
    Io(io::Error),
}

impl fmt::Display for CmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CmdError::NotFound(prog) => write!(f, "未找到命令: {prog}"),
            CmdError::Timeout { program, timeout } => {
                write!(f, "命令执行超时 ({}ms): {program}", timeout.as_millis())
            }
            CmdError::Io(err) => write!(f, "命令执行 I/O 错误: {err}"),
        }
    }
}

impl std::error::Error for CmdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CmdError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CmdError> for PlatformError {
    fn from(err: CmdError) -> Self {
        match err {
            CmdError::Io(io_err) => PlatformError::Io(io_err),
            other => PlatformError::Other(other.to_string()),
        }
    }
}

/// 可注入的外部命令执行器抽象。
pub trait CommandRunner: Send + Sync {
    /// 以指定环境变量覆盖和超时上限执行外部命令。
    fn run(
        &self,
        program: &str,
        args: &[&str],
        env_overrides: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<CmdOutput, CmdError>;

    /// 无额外环境变量覆盖的快捷执行入口。
    fn run_simple(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CmdOutput, CmdError> {
        self.run(program, args, &[], timeout)
    }
}

/// 真实子进程执行器（带 stdout/stderr 并发排空与超时强杀）。
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessCommandRunner;

impl ProcessCommandRunner {
    pub fn new() -> Self {
        Self
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(mut pipe: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

impl CommandRunner for ProcessCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        env_overrides: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<CmdOutput, CmdError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                CmdError::NotFound(program.to_string())
            } else {
                CmdError::Io(err)
            }
        })?;

        let stdout_handle = child.stdout.take().map(spawn_pipe_reader);
        let stderr_handle = child.stderr.take().map(spawn_pipe_reader);

        let start = Instant::now();
        let exit_status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let elapsed = start.elapsed();
                    if elapsed >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        // 超时后不无限等待 reader 线程（防止孙进程继承管道 FD 拖住超时返回）。
                        return Err(CmdError::Timeout {
                            program: program.to_string(),
                            timeout,
                        });
                    }
                    let remaining = timeout - elapsed;
                    thread::sleep(POLL_INTERVAL.min(remaining));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CmdError::Io(err));
                }
            }
        };

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        Ok(CmdOutput {
            status: exit_status.code(),
            stdout,
            stderr,
        })
    }
}
