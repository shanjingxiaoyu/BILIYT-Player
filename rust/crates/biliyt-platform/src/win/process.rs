//! Windows 进程枚举、存活查询与强杀原语（实现 [`ProcessGuard`]）。
//!
//! 关键平台语义说明：
//! - `path_case_sensitive()` 返回 `false`（Windows 路径大小写不敏感）；
//! - 枚举使用 `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` 仅收集映像名为 `mpv.exe`（大小写不敏感）
//!   的进程，再通过 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW`
//!   取完整路径；查询不到路径时返回 `exe_path: None` 而不报错（通用安全绳自动跳过）；
//! - **`terminate_pid` 与 `force_kill_pid`**：Windows 无 POSIX `SIGTERM` 等价物，优雅退出由通用层
//!   协调器先经 mpv IPC 发送 `["quit"]` 完成；此处的两个进程终止原语在 Windows 上均如实执行
//!   `TerminateProcess` 强杀，不假装存在语义差异；
//! - **`is_pid_alive`**：优先 `OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject(h, 0)` 判活，
//!   彻底规避退出码恰好为 `STILL_ACTIVE (259)` 的误判；若申请 `SYNCHRONIZE` 被拒（`ERROR_ACCESS_DENIED`），
//!   退回 `PROCESS_QUERY_LIMITED_INFORMATION` + `GetExitCodeProcess` 老路径；PID 不存在
//!   （`ERROR_INVALID_PARAMETER`）返 `Ok(false)`，权限不足仍如实返 `Err`（避免把受保护进程误判为已退出，
//!   并让通用层 [`crate::controller::evict_previous_mpv`] 产出 `TrackedProcessOutcome::CheckFailed` 告警）。

use std::path::PathBuf;

use crate::traits::{PlatformError, PlatformResult, ProcessGuard, ProcessInfo};
use crate::win::ffi::{
    from_wide_bounded, last_error_code, last_os_error, os_error_from_win32,
    strip_verbatim_drive_prefix, CreateToolhelp32Snapshot, GetExitCodeProcess, OpenProcess,
    OwnedHandle, Process32FirstW, Process32NextW, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject, DWORD, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER,
    ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, PROCESSENTRY32W,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, STILL_ACTIVE, SYNCHRONIZE,
    TH32CS_SNAPPROCESS, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};

/// 默认候选播放器可执行文件名。
const DEFAULT_CANDIDATE_IMAGE_NAME: &str = "mpv.exe";

/// Windows 进程守卫原语实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsProcessGuard;

impl WindowsProcessGuard {
    pub fn new() -> Self {
        Self
    }
}

/// 查询指定 PID 的完整可执行文件路径；打不开或查询失败返回 `None`（绝不报错，防误杀）。
fn query_process_exe_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: 仅请求最小查询权限 `PROCESS_QUERY_LIMITED_INFORMATION`，不继承句柄。
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let handle = OwnedHandle::from_raw(raw)?;

    let mut cap: usize = 1024;
    while cap <= 32768 {
        let mut buf = vec![0u16; cap];
        let mut size: DWORD = buf.len() as DWORD;
        // SAFETY: `handle` 有效，`buf` 长度与 `size` 一致，`dwFlags = 0` 返回 Win32 路径格式。
        let ok =
            unsafe { QueryFullProcessImageNameW(handle.as_raw(), 0, buf.as_mut_ptr(), &mut size) };
        if ok != 0 {
            let used = (size as usize).min(buf.len());
            let path_str = from_wide_bounded(&buf[..used]);
            if path_str.is_empty() {
                return None;
            }
            let raw_path = PathBuf::from(path_str);
            // 尽量展开符号链接并去掉 \\?\ 盘符前缀，使安全绳路径比对稳健
            let normalized = std::fs::canonicalize(&raw_path)
                .map(|p| strip_verbatim_drive_prefix(&p))
                .unwrap_or(raw_path);
            return Some(normalized);
        }
        let err = last_error_code();
        if err == ERROR_INSUFFICIENT_BUFFER {
            cap *= 2;
            continue;
        }
        return None;
    }
    None
}

/// 在 Windows 上通过 `TerminateProcess` 强杀单个 PID。
fn terminate_process_win32(pid: u32) -> PlatformResult<()> {
    // SAFETY: 仅请求 `PROCESS_TERMINATE` 权限，不继承句柄。
    let raw = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    let Some(handle) = OwnedHandle::from_raw(raw) else {
        return Err(PlatformError::Io(last_os_error()));
    };
    // SAFETY: `handle` 为持有 `PROCESS_TERMINATE` 权限的有效进程句柄。
    let ok = unsafe { TerminateProcess(handle.as_raw(), 1) };
    if ok == 0 {
        return Err(PlatformError::Io(last_os_error()));
    }
    Ok(())
}

impl ProcessGuard for WindowsProcessGuard {
    fn path_case_sensitive(&self) -> bool {
        false
    }

    fn list_candidate_processes(&self) -> PlatformResult<Vec<ProcessInfo>> {
        // SAFETY: 拍摄进程列表快照，`th32ProcessID = 0` 表示系统全部进程。
        let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        let Some(snap) = OwnedHandle::from_raw(raw_snap) else {
            return Err(PlatformError::Io(last_os_error()));
        };

        let mut entry = PROCESSENTRY32W::zeroed_with_size();
        // SAFETY: `snap` 是有效 Toolhelp 快照句柄，`entry.dwSize` 已填完整结构体大小。
        let first_ok = unsafe { Process32FirstW(snap.as_raw(), &mut entry) };
        if first_ok == 0 {
            let err = last_error_code();
            if err == ERROR_NO_MORE_FILES {
                return Ok(Vec::new());
            }
            return Err(PlatformError::Io(os_error_from_win32(err)));
        }

        let mut candidates = Vec::new();
        loop {
            let image_name = from_wide_bounded(&entry.szExeFile);
            if image_name.eq_ignore_ascii_case(DEFAULT_CANDIDATE_IMAGE_NAME) {
                let pid = entry.th32ProcessID;
                let exe_path = query_process_exe_path(pid);
                candidates.push(ProcessInfo { pid, exe_path });
            }

            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as DWORD;
            // SAFETY: `snap` 为有效快照句柄，`&mut entry` 可写且 `dwSize` 正确。
            if unsafe { Process32NextW(snap.as_raw(), &mut entry) } == 0 {
                let err = last_error_code();
                if err != ERROR_NO_MORE_FILES {
                    return Err(PlatformError::Io(os_error_from_win32(err)));
                }
                break;
            }
        }

        Ok(candidates)
    }

    /// Windows 无 SIGTERM 等价物：优雅退出靠通用层先发 IPC `["quit"]`，此处与 `force_kill_pid` 同为 `TerminateProcess`。
    fn terminate_pid(&self, pid: u32) -> PlatformResult<()> {
        terminate_process_win32(pid)
    }

    /// 调用 `TerminateProcess` 强制终止目标进程。
    fn force_kill_pid(&self, pid: u32) -> PlatformResult<()> {
        terminate_process_win32(pid)
    }

    fn is_pid_alive(&self, pid: u32) -> PlatformResult<bool> {
        // 优先申请 SYNCHRONIZE + WaitForSingleObject(h, 0)，避免退出码恰好为 259 (STILL_ACTIVE) 时误判存活
        // SAFETY: 仅请求 `SYNCHRONIZE` 等待权限，不继承句柄。
        let raw_sync = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        if let Some(handle) = OwnedHandle::from_raw(raw_sync) {
            // SAFETY: `handle` 为持有 `SYNCHRONIZE` 权限的有效进程句柄，超时 0ms 非阻塞探测退出信号。
            let wait_rc = unsafe { WaitForSingleObject(handle.as_raw(), 0) };
            return match wait_rc {
                WAIT_OBJECT_0 => Ok(false),
                WAIT_TIMEOUT => Ok(true),
                WAIT_FAILED => Err(PlatformError::Io(last_os_error())),
                other => Err(PlatformError::Other(format!(
                    "WaitForSingleObject 返回非预期状态码: 0x{other:08X}"
                ))),
            };
        }

        let sync_err = last_error_code();
        if sync_err == ERROR_INVALID_PARAMETER {
            return Ok(false);
        }
        if sync_err != ERROR_ACCESS_DENIED as u32 {
            return Err(PlatformError::Io(os_error_from_win32(sync_err)));
        }

        // SYNCHRONIZE 被拒时退回仅申请 PROCESS_QUERY_LIMITED_INFORMATION + GetExitCodeProcess
        // SAFETY: 仅请求最小查询权限 `PROCESS_QUERY_LIMITED_INFORMATION`。
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let Some(handle) = OwnedHandle::from_raw(raw) else {
            let err = last_error_code();
            if err == ERROR_INVALID_PARAMETER {
                return Ok(false);
            }
            // ERROR_ACCESS_DENIED 等权限/系统错误如实返 Err，避免把受保护存活进程误报为已退出
            return Err(PlatformError::Io(os_error_from_win32(err)));
        };

        let mut exit_code: DWORD = 0;
        // SAFETY: `handle` 为有效进程句柄，`&mut exit_code` 可写。
        let ok = unsafe { GetExitCodeProcess(handle.as_raw(), &mut exit_code) };
        if ok == 0 {
            return Err(PlatformError::Io(last_os_error()));
        }
        Ok(exit_code == STILL_ACTIVE)
    }
}
