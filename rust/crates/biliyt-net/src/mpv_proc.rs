//! mpv 子进程启动与 stdout/stderr 合并排空。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 的 `launch_player` 与 `_drain_mpv_output`：
//! - 使用单一合并管道同时接管 `stdout` 与 `stderr`，后台线程持续读取至 EOF，防止管道写满阻塞 mpv。
//! - `MpvProcess::spawn` 尊重调用方填入的 `MpvLaunch.log_file`（红线 22：决定权在组装层，发布版填 `None` 静默，
//!   仅开发态显式传 `Some` 时透传 `--log-file`）；`spawn_raw_cmd` 保留 `--log-file` 拦截。
//! - 退出回收排空线程时带超时上限（1s），防止孙进程握着管道导致 `wait()` 无限挂起。
//! - 按 `\r` 和 `\n` 切分行（兼容 mpv `AV: ...` 进度回写），丢弃空行与进度行，保留末尾最多 50 行，
//!   并在退出时复用 `biliyt_core::mpv::format_early_exit_report` 生成早期报错摘要。

use biliyt_core::mpv::{
    format_early_exit_report, is_mpv_progress_line, EarlyExitReport, MpvLaunch, MPV_OUTPUT_TAIL_MAX,
};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const READ_CHUNK_SIZE: usize = 4096;
const MAX_LINE_BYTES: usize = 64 * 1024;
/// 子进程退出后等待合并管道排空线程结束的上限，避免孙进程持有管道时无限挂起。
const DRAIN_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct MpvSpawnError(pub String);

impl fmt::Display for MpvSpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "启动 mpv 失败: {}", self.0)
    }
}

impl std::error::Error for MpvSpawnError {}

#[derive(Debug, Clone, PartialEq)]
pub struct MpvExit {
    pub exit_code: i64,
    pub elapsed_secs: f64,
    pub tail: Vec<String>,
    pub early_exit: Option<EarlyExitReport>,
}

pub struct MpvProcess {
    child: Child,
    start_time: Instant,
    tail: Arc<Mutex<VecDeque<String>>>,
    drain_done_rx: Option<mpsc::Receiver<()>>,
}

impl fmt::Debug for MpvProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MpvProcess")
            .field("pid", &self.child.id())
            .field("elapsed_secs", &self.start_time.elapsed().as_secs_f64())
            .finish()
    }
}

impl MpvProcess {
    /// 根据 `MpvLaunch` 启动 mpv 并合并排空 stdout+stderr。
    /// 尊重调用方填入的 `launch.log_file`（`None` 时绝无 `--log-file`，`Some` 时按红线 22 开发态透传）。
    pub fn spawn(launch: &MpvLaunch) -> Result<Self, MpvSpawnError> {
        let cmd_vec = launch.build_cmd();
        Self::spawn_raw_cmd_inner(&cmd_vec, true)
    }

    /// 供原型/测试使用的原始命令启动入口（强制拦截 `--log-file`）。
    pub fn spawn_raw_cmd(cmd_args: &[String]) -> Result<Self, MpvSpawnError> {
        Self::spawn_raw_cmd_inner(cmd_args, false)
    }

    fn spawn_raw_cmd_inner(
        cmd_args: &[String],
        allow_log_file: bool,
    ) -> Result<Self, MpvSpawnError> {
        let Some((program, args)) = cmd_args.split_first() else {
            return Err(MpvSpawnError("命令行不能为空".into()));
        };
        if !allow_log_file
            && args
                .iter()
                .any(|a| a == "--log-file" || a.starts_with("--log-file="))
        {
            return Err(MpvSpawnError("安全红线禁止向 mpv 传递 --log-file".into()));
        }

        let (reader, writer) =
            std::io::pipe().map_err(|e| MpvSpawnError(format!("创建合并管道失败: {e}")))?;
        let writer_err = writer
            .try_clone()
            .map_err(|e| MpvSpawnError(format!("克隆管道写端失败: {e}")))?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::from(writer_err));

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let start_time = Instant::now();
        let child = cmd
            .spawn()
            .map_err(|e| MpvSpawnError(format!("子进程启动失败: {e}")))?;
        // 丢弃 cmd（及其持有的管道写端），确保子进程退出时读端能收到 EOF
        drop(cmd);

        let tail = Arc::new(Mutex::new(VecDeque::with_capacity(MPV_OUTPUT_TAIL_MAX)));
        let tail_clone = Arc::clone(&tail);
        let (done_tx, done_rx) = mpsc::channel();
        thread::Builder::new()
            .name("biliyt-mpv-drain".into())
            .spawn(move || {
                drain_pipe(reader, &tail_clone);
                let _ = done_tx.send(());
            })
            .map_err(|e| MpvSpawnError(format!("启动输出排空线程失败: {e}")))?;

        Ok(Self {
            child,
            start_time,
            tail,
            drain_done_rx: Some(done_rx),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.start_time.elapsed().as_secs_f64()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    pub fn tail_lines(&self) -> Vec<String> {
        let guard = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    /// 用已获取的退出码评估是否属于起播早期失败，复用 `biliyt_core::mpv::format_early_exit_report`。
    pub fn early_exit_report(&self, exit_code: i64) -> Option<EarlyExitReport> {
        let tail = self.tail_lines();
        format_early_exit_report(&tail, exit_code, self.elapsed_secs())
    }

    /// 等待子进程结束并有界等待排空线程（1s），超时则放弃等待、按已收集输出继续返回。
    pub fn wait(mut self) -> io::Result<MpvExit> {
        let status = self.child.wait()?;
        if let Some(rx) = self.drain_done_rx.take() {
            let _ = rx.recv_timeout(DRAIN_JOIN_TIMEOUT);
        }
        let elapsed_secs = self.start_time.elapsed().as_secs_f64();
        let exit_code = status.code().map(i64::from).unwrap_or(-1);
        let tail = self.tail_lines();
        let early_exit = format_early_exit_report(&tail, exit_code, elapsed_secs);
        Ok(MpvExit {
            exit_code,
            elapsed_secs,
            tail,
            early_exit,
        })
    }
}

fn push_line(tail: &Mutex<VecDeque<String>>, buf: &mut Vec<u8>) {
    if buf.is_empty() {
        return;
    }
    let decoded = String::from_utf8_lossy(buf);
    let trimmed = decoded.trim();
    if !trimmed.is_empty() && !is_mpv_progress_line(trimmed) {
        let mut guard = tail.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MPV_OUTPUT_TAIL_MAX {
            guard.pop_front();
        }
        guard.push_back(trimmed.to_string());
    }
    buf.clear();
}

fn drain_pipe(mut reader: impl Read, tail: &Mutex<VecDeque<String>>) {
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    let mut line_buf = Vec::with_capacity(256);
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                push_line(tail, &mut line_buf);
                break;
            }
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' || b == b'\r' {
                        push_line(tail, &mut line_buf);
                    } else if line_buf.len() < MAX_LINE_BYTES {
                        line_buf.push(b);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                push_line(tail, &mut line_buf);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn drain_pipe_splits_cr_lf_and_filters_progress() {
        let input =
            b"Playing: test.mp4\nAV: 00:00:01 / 00:00:05\rV: 00:00:02\r\n   \r\nERROR: boom\r";
        let tail = Mutex::new(VecDeque::with_capacity(MPV_OUTPUT_TAIL_MAX));
        drain_pipe(Cursor::new(input), &tail);
        let lines: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        assert_eq!(lines, vec!["Playing: test.mp4", "ERROR: boom"]);
    }
}
