//! Linux 进程枚举与终止原语（实现 [`ProcessGuard`]）。
//!
//! 只提供底层原语，安全绳比对与三步清退时序全部复用通用层：
//! - `path_case_sensitive()` 恒返回 `true`；
//! - 扫描 `/proc` 数字目录，`read_link` 获取 `exe`，剥掉 `" (deleted)"` 后缀并尽量 `canonicalize`；
//! - 无权限或已消失的进程上报 `exe_path: None`，绝不让单进程失败打断枚举；
//! - `terminate_pid` 发 `SIGTERM`、`force_kill_pid` 发 `SIGKILL`，拒绝 `pid <= 1`、自身 PID 与超出 `i32::MAX` 的 PID；
//! - `is_pid_alive` 综合 `kill(pid, 0)` 与 `/proc/<pid>/stat` 状态（僵尸 `Z` 视为不存活）。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::traits::{PlatformError, PlatformResult, ProcessGuard, ProcessInfo};

/// Linux `/proc` 进程管理后端。
#[derive(Debug, Clone)]
pub struct LinuxProcessGuard {
    proc_dir: PathBuf,
}

impl Default for LinuxProcessGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxProcessGuard {
    /// 使用真实 `/proc` 构造。
    pub fn new() -> Self {
        Self {
            proc_dir: PathBuf::from("/proc"),
        }
    }

    /// 注入自定义 `/proc` 目录（便于测试覆盖读不到 exe 路径等边界分支）。
    pub fn with_proc_dir(proc_dir: PathBuf) -> Self {
        Self { proc_dir }
    }

    fn send_signal(&self, pid: u32, signal: libc::c_int, label: &str) -> PlatformResult<()> {
        if pid <= 1 {
            return Err(PlatformError::InvalidData(format!(
                "拒绝向受保护 PID ({pid}) 发送 {label}"
            )));
        }
        if pid == std::process::id() {
            return Err(PlatformError::InvalidData(format!(
                "拒绝向当前进程自身 ({pid}) 发送 {label}"
            )));
        }
        let Ok(raw_pid) = i32::try_from(pid) else {
            return Err(PlatformError::InvalidData(format!(
                "非法 PID ({pid})，超出 pid_t 范围"
            )));
        };

        let rc = unsafe { libc::kill(raw_pid as libc::pid_t, signal) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().into())
        }
    }
}

impl ProcessGuard for LinuxProcessGuard {
    fn path_case_sensitive(&self) -> bool {
        true
    }

    fn list_candidate_processes(&self) -> PlatformResult<Vec<ProcessInfo>> {
        let entries = fs::read_dir(&self.proc_dir)?;
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(pid) = name_str.parse::<u32>() else {
                continue;
            };
            let exe_path = read_proc_exe(&entry.path());
            out.push(ProcessInfo { pid, exe_path });
        }
        Ok(out)
    }

    fn terminate_pid(&self, pid: u32) -> PlatformResult<()> {
        self.send_signal(pid, libc::SIGTERM, "SIGTERM")
    }

    fn force_kill_pid(&self, pid: u32) -> PlatformResult<()> {
        self.send_signal(pid, libc::SIGKILL, "SIGKILL")
    }

    fn is_pid_alive(&self, pid: u32) -> PlatformResult<bool> {
        if pid == 0 {
            return Err(PlatformError::InvalidData(
                "非法 PID (0)，无法查询存活状态".to_string(),
            ));
        }
        let Ok(raw_pid) = i32::try_from(pid) else {
            return Err(PlatformError::InvalidData(format!(
                "非法 PID ({pid})，超出 pid_t 范围"
            )));
        };

        let rc = unsafe { libc::kill(raw_pid as libc::pid_t, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ESRCH) => Ok(false),
                Some(libc::EPERM) => Ok(!self.is_zombie_in_proc(pid)),
                _ => Err(err.into()),
            };
        }

        match fs::read_to_string(self.proc_dir.join(pid.to_string()).join("stat")) {
            Ok(stat) => Ok(!is_proc_stat_zombie(&stat)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => Ok(true),
        }
    }
}

impl LinuxProcessGuard {
    fn is_zombie_in_proc(&self, pid: u32) -> bool {
        fs::read_to_string(self.proc_dir.join(pid.to_string()).join("stat"))
            .map(|stat| is_proc_stat_zombie(&stat))
            .unwrap_or(false)
    }
}

/// 读取 `<proc>/<pid>/exe`，剥除 `" (deleted)"` 后缀并尽量 `canonicalize`；失败返回 `None`。
pub fn read_proc_exe(proc_pid_dir: &Path) -> Option<PathBuf> {
    let raw = fs::read_link(proc_pid_dir.join("exe")).ok()?;
    let stripped = strip_deleted_suffix(&raw);
    Some(fs::canonicalize(&stripped).unwrap_or(stripped))
}

/// 剥离 Linux `/proc/<pid>/exe` 在二进制被替换或删除后附带的 `" (deleted)"` 后缀。
pub fn strip_deleted_suffix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(base) = s.strip_suffix(" (deleted)") {
        PathBuf::from(base)
    } else {
        path.to_path_buf()
    }
}

/// 解析 `/proc/<pid>/stat` 判断进程是否处于僵尸（`Z`）或已死亡（`X`/`x`）状态。
///
/// 通过查找最后一个 `')'` 跳过 `comm` 字段，避免进程名含空格或括号时误判。
pub fn is_proc_stat_zombie(stat_content: &str) -> bool {
    let Some(close_paren) = stat_content.rfind(')') else {
        return false;
    };
    let rest = stat_content[close_paren + 1..].trim_start();
    matches!(rest.chars().next(), Some('Z' | 'X' | 'x'))
}
