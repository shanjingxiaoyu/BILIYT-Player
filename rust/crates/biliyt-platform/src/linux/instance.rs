//! Linux 单实例守卫与热唤起 Unix Domain Socket 监听/转发（实现 [`SingleInstance`]）。
//!
//! 关键契约：
//! - 先抢 `biliytplayer.lock` 排他非阻塞文件锁（`File::try_lock`）；抢不到返回 `AlreadyRunning`；
//! - 抢到锁后清理残留 `biliytplayer.sock`、bind `UnixListener`、权限收紧为 `0600`；
//! - 监听线程以非阻塞 `accept` + 约 100ms 轮询运行，确保停机在 1 秒内退出并删除 socket；
//! - 文件锁句柄直接移入监听线程持有，**一直存活至监听线程退出与 [`SingleInstanceListener`] 丢弃**；
//! - 单连接设读超时后复用通用层 [`read_activation_message`] 解码校验，坏消息静默丢弃且不断线程；
//! - `forward_activation` 在连不上时重试约 2 秒（主实例可能刚抢锁尚未 bind），最终失败返回 `Err`；
//! - **严禁触碰剪贴板**。

use std::fs::{self, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::ipc::{
    decode_activation_message, encode_activation_message, ActivationMessage, ACTIVATION_MAX_BYTES,
};
use crate::linux::paths::LinuxPaths;
use crate::traits::{
    PlatformError, PlatformResult, SingleInstance, SingleInstanceListener, SingleInstanceOutcome,
    WorkerHandle,
};

/// 监听线程无连接时的 accept 轮询休眠间隔。
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 单条热唤起连接每次 read 的超时上限。
const CONN_READ_TIMEOUT: Duration = Duration::from_millis(500);
/// 单条热唤起连接读取总期限（防慢速滴灌占住监听线程）。
const CONN_TOTAL_TIMEOUT: Duration = Duration::from_secs(1);
/// 热唤起转发连不上时的最大重试窗口。
const FORWARD_RETRY_WINDOW: Duration = Duration::from_secs(2);
/// 热唤起转发重试间隔。
const FORWARD_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// 转发写入超时。
const FORWARD_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Linux 单实例守卫后端。
pub struct LinuxSingleInstance {
    paths: LinuxPaths,
    lock_path: PathBuf,
    socket_path: PathBuf,
    conn_total_timeout: Duration,
}

impl LinuxSingleInstance {
    /// 使用 [`LinuxPaths`] 构造单实例守卫（锁为 `biliytplayer.lock`，监听为 `biliytplayer.sock`）。
    pub fn new(paths: LinuxPaths) -> Self {
        let lock_path = paths.instance_lock();
        let socket_path = paths.instance_socket();
        Self {
            paths,
            lock_path,
            socket_path,
            conn_total_timeout: CONN_TOTAL_TIMEOUT,
        }
    }

    /// 调整单条热唤起连接读取总期限（默认 1 秒，测试可缩短避免慢或抖动）。
    pub fn with_conn_total_timeout(mut self, timeout: Duration) -> Self {
        self.conn_total_timeout = timeout;
        self
    }

    /// 返回当前锁文件路径。
    pub fn lock_path(&self) -> &std::path::Path {
        &self.lock_path
    }

    /// 返回当前监听 socket 路径。
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }
}

impl SingleInstance for LinuxSingleInstance {
    fn acquire(&self) -> PlatformResult<SingleInstanceOutcome> {
        self.paths.ensure_runtime_dir()?;

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.lock_path)?;

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(SingleInstanceOutcome::AlreadyRunning),
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }

        // 已持有排他锁，任何遗留 socket 必为上一代残留，安全清理后再 bind
        match fs::remove_file(&self.socket_path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let listener = UnixListener::bind(&self.socket_path)?;
        let mut perms = fs::metadata(&self.socket_path)?.permissions();
        perms.set_mode(0o600);
        if let Err(err) = fs::set_permissions(&self.socket_path, perms) {
            let _ = fs::remove_file(&self.socket_path);
            return Err(err.into());
        }

        if let Err(err) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(&self.socket_path);
            return Err(err.into());
        }

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let socket_path = self.socket_path.clone();
        let conn_total_timeout = self.conn_total_timeout;

        let join = match thread::Builder::new()
            .name("biliyt-single-instance".to_string())
            .spawn(move || {
                // 将 lock_file 所有权移入线程：只要监听线程还在运行，锁就不会释放。
                let _lock_guard = lock_file;
                while !stop_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _addr)) => {
                            if let Ok(Some(msg)) =
                                read_single_activation(stream, conn_total_timeout)
                            {
                                let _ = tx.send(msg);
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(ACCEPT_POLL_INTERVAL);
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => {
                            thread::sleep(ACCEPT_POLL_INTERVAL);
                        }
                    }
                }
                drop(listener);
                let _ = fs::remove_file(&socket_path);
            }) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = fs::remove_file(&self.socket_path);
                return Err(err.into());
            }
        };

        Ok(SingleInstanceOutcome::Primary(SingleInstanceListener {
            receiver: rx,
            handle: WorkerHandle::new(stop, join),
        }))
    }

    fn forward_activation(&self, msg: &ActivationMessage) -> PlatformResult<()> {
        let payload = encode_activation_message(msg)?;
        let start = Instant::now();
        let mut last_err: Option<io::Error> = None;

        let mut stream = loop {
            match UnixStream::connect(&self.socket_path) {
                Ok(s) => break s,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound
                            | ErrorKind::ConnectionRefused
                            | ErrorKind::WouldBlock
                            | ErrorKind::TimedOut
                    ) =>
                {
                    let elapsed = start.elapsed();
                    if elapsed >= FORWARD_RETRY_WINDOW {
                        return Err(PlatformError::Io(err));
                    }
                    last_err = Some(err);
                    let remaining = FORWARD_RETRY_WINDOW - elapsed;
                    thread::sleep(FORWARD_RETRY_INTERVAL.min(remaining));
                }
                Err(err) => return Err(err.into()),
            }
        };

        let _ = last_err;
        stream.set_write_timeout(Some(FORWARD_WRITE_TIMEOUT))?;
        stream.write_all(payload.as_bytes())?;
        stream.flush()?;
        Ok(())
    }
}

/// 读取单条连接上的热唤起消息；严守总期限与字节上限。
/// 任何超时、慢速滴灌超期、坏消息或非法 URL 均静默返回 `Ok(None)`。
fn read_single_activation(
    mut stream: UnixStream,
    total_timeout: Duration,
) -> PlatformResult<Option<ActivationMessage>> {
    // 监听 socket 处于非阻塞模式，accepted 连接须显式切回阻塞并配读超时
    if stream.set_nonblocking(false).is_err() {
        return Ok(None);
    }
    let deadline = Instant::now() + total_timeout;
    let limit = ACTIVATION_MAX_BYTES + 1;
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 1024];

    loop {
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return Ok(None);
        }
        // 至少 1ms，避免亚微秒值在 POSIX SO_RCVTIMEO 中被截断为 0（无限阻塞）
        let step_timeout = remaining
            .min(CONN_READ_TIMEOUT)
            .max(Duration::from_millis(1));
        if stream.set_read_timeout(Some(step_timeout)).is_err() {
            return Ok(None);
        }
        let remaining_cap = limit.saturating_sub(buf.len());
        if remaining_cap == 0 {
            return Ok(None);
        }
        let to_read = remaining_cap.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                let start = buf.len();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(rel) = chunk[..n].iter().position(|&b| b == b'\n') {
                    buf.truncate(start + rel + 1);
                    break;
                }
                if buf.len() > ACTIVATION_MAX_BYTES {
                    return Ok(None);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        }
    }

    if buf.is_empty() || buf.len() > ACTIVATION_MAX_BYTES {
        return Ok(None);
    }
    let Ok(line) = std::str::from_utf8(&buf) else {
        return Ok(None);
    };
    match decode_activation_message(line) {
        Ok(msg) => Ok(Some(msg)),
        Err(_) => Ok(None),
    }
}
