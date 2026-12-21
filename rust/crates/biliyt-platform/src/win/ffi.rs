//! 手写 Win32 `extern "system"` FFI 声明、RAII 句柄封装与安全注册表/宽字符串辅助。
//!
//! 零外部 crate 依赖（不引入 `windows-sys`），所有内核/注册表句柄均通过 [`OwnedHandle`] 与
//! [`OwnedRegKey`] 在 `Drop` 中释放；所有 `GetLastError` 紧跟失败调用获取，中间绝不插其他 Win32 调用。

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_void, OsStr};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{self, null, null_mut};

pub type BOOL = i32;
pub type DWORD = u32;
pub type WORD = u16;
pub type HANDLE = *mut c_void;
pub type HGLOBAL = *mut c_void;
pub type HKEY = isize;

/// Win32 无效句柄哨兵值 `((HANDLE)(LONG_PTR)-1)`。
pub const INVALID_HANDLE_VALUE: HANDLE = (-1isize) as HANDLE;

/// 预定义注册表根键（Win32 头文件中按 32 位有符号整数符号扩展至指针宽度）。
pub const HKEY_CURRENT_USER: HKEY = 0x8000_0001_u32 as i32 as isize;
pub const HKEY_LOCAL_MACHINE: HKEY = 0x8000_0002_u32 as i32 as isize;

// ---- 通用错误码 ----
pub const ERROR_SUCCESS: i32 = 0;
pub const ERROR_FILE_NOT_FOUND: i32 = 2;
pub const ERROR_ACCESS_DENIED: i32 = 5;
pub const ERROR_NO_MORE_FILES: u32 = 18;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_BROKEN_PIPE: u32 = 109;
pub const ERROR_SEM_TIMEOUT: u32 = 121;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
pub const ERROR_PIPE_BUSY: u32 = 231;
pub const ERROR_NO_DATA: u32 = 232;
pub const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
pub const ERROR_MORE_DATA: i32 = 234;
pub const ERROR_MORE_DATA_U32: u32 = 234;
pub const ERROR_NO_MORE_ITEMS: i32 = 259;
pub const ERROR_PIPE_CONNECTED: u32 = 535;

// ---- 剪贴板常量 ----
pub const CF_UNICODETEXT: u32 = 13;

// ---- 注册表常量 ----
pub const KEY_READ: u32 = 0x0002_0019;
pub const KEY_SET_VALUE: u32 = 0x0000_0002;
pub const KEY_CREATE_SUB_KEY: u32 = 0x0000_0004;
pub const REG_OPTION_NON_VOLATILE: u32 = 0;
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_DWORD: u32 = 4;

// ---- 显示器探测常量 ----
pub const ENUM_CURRENT_SETTINGS: u32 = u32::MAX; // (DWORD)-1
pub const DISPLAY_DEVICE_ATTACHED_TO_DESKTOP: u32 = 0x0000_0001;

// ---- 命名管道 / 文件常量 ----
pub const GENERIC_READ: u32 = 0x8000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const OPEN_EXISTING: u32 = 3;
pub const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
pub const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
pub const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
pub const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
pub const PIPE_WAIT: u32 = 0x0000_0000;
pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
pub const PIPE_UNLIMITED_INSTANCES: u32 = 255;

// ---- 进程守卫常量 ----
pub const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
pub const PROCESS_TERMINATE: u32 = 0x0000_0001;
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x0000_1000;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const STILL_ACTIVE: u32 = 259;
pub const WAIT_OBJECT_0: u32 = 0x0000_0000;
pub const WAIT_TIMEOUT: u32 = 0x0000_0102;
pub const WAIT_FAILED: u32 = 0xFFFF_FFFF;

// ---- 媒体键常量 ----
pub const VK_MEDIA_PLAY_PAUSE: u8 = 0xB3;
pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;

// ---- 进程创建标志 ----
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 完整 Win32 `DEVMODEW`（220 字节，绝不使用 legacy 截断布局）。
///
/// 关键偏移核对（对照 Windows SDK `wingdi.h`）：
/// - `dmSize`: 68
/// - `dmPelsWidth`: 172
/// - `dmPelsHeight`: 176
/// - `dmDisplayFrequency`: 184
/// - 总尺寸: 220 字节
#[repr(C)]
pub struct DEVMODEW {
    pub dmDeviceName: [u16; 32],
    pub dmSpecVersion: WORD,
    pub dmDriverVersion: WORD,
    pub dmSize: WORD,
    pub dmDriverExtra: WORD,
    pub dmFields: DWORD,
    pub dmPositionX: i32,
    pub dmPositionY: i32,
    pub dmDisplayOrientation: DWORD,
    pub dmDisplayFixedOutput: DWORD,
    pub dmColor: i16,
    pub dmDuplex: i16,
    pub dmYResolution: i16,
    pub dmTTOption: i16,
    pub dmCollate: i16,
    pub dmFormName: [u16; 32],
    pub dmLogPixels: WORD,
    pub dmBitsPerPel: DWORD,
    pub dmPelsWidth: DWORD,
    pub dmPelsHeight: DWORD,
    pub dmDisplayFlags: DWORD,
    pub dmDisplayFrequency: DWORD,
    pub dmICMMethod: DWORD,
    pub dmICMIntent: DWORD,
    pub dmMediaType: DWORD,
    pub dmDitherType: DWORD,
    pub dmReserved1: DWORD,
    pub dmReserved2: DWORD,
    pub dmPanningWidth: DWORD,
    pub dmPanningHeight: DWORD,
}

impl DEVMODEW {
    pub fn zeroed_with_size() -> Self {
        // SAFETY: `DEVMODEW` 是全由整数组成的 `#[repr(C)]` POD 结构，全零位模式完全合法。
        let mut dm: Self = unsafe { std::mem::zeroed() };
        dm.dmSize = std::mem::size_of::<Self>() as WORD;
        dm
    }
}

/// Win32 `DISPLAY_DEVICEW`（840 字节，对照 `wingdi.h`）。
#[repr(C)]
pub struct DISPLAY_DEVICEW {
    pub cb: DWORD,
    pub DeviceName: [u16; 32],
    pub DeviceString: [u16; 128],
    pub StateFlags: DWORD,
    pub DeviceID: [u16; 128],
    pub DeviceKey: [u16; 128],
}

impl DISPLAY_DEVICEW {
    pub fn zeroed_with_size() -> Self {
        // SAFETY: `DISPLAY_DEVICEW` 是全由整数组成的 `#[repr(C)]` POD 结构，全零位模式完全合法。
        let mut dd: Self = unsafe { std::mem::zeroed() };
        dd.cb = std::mem::size_of::<Self>() as DWORD;
        dd
    }
}

/// Win32 `PROCESSENTRY32W`（对照 `tlhelp32.h`，x64 下含对齐填充共 568 字节）。
#[repr(C)]
pub struct PROCESSENTRY32W {
    pub dwSize: DWORD,
    pub cntUsage: DWORD,
    pub th32ProcessID: DWORD,
    pub th32DefaultHeapID: usize,
    pub th32ModuleID: DWORD,
    pub cntThreads: DWORD,
    pub th32ParentProcessID: DWORD,
    pub pcPriClassBase: i32,
    pub dwFlags: DWORD,
    pub szExeFile: [u16; 260],
}

impl PROCESSENTRY32W {
    pub fn zeroed_with_size() -> Self {
        // SAFETY: `PROCESSENTRY32W` 是全由整数组成的 `#[repr(C)]` POD 结构，全零位模式完全合法。
        let mut entry: Self = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<Self>() as DWORD;
        entry
    }
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetLastError() -> DWORD;
    pub fn CloseHandle(hObject: HANDLE) -> BOOL;

    pub fn GlobalLock(hMem: HGLOBAL) -> *mut c_void;
    pub fn GlobalUnlock(hMem: HGLOBAL) -> BOOL;
    pub fn GlobalSize(hMem: HGLOBAL) -> usize;

    pub fn ExpandEnvironmentStringsW(lpSrc: *const u16, lpDst: *mut u16, nSize: DWORD) -> DWORD;

    pub fn CreateMutexW(
        lpMutexAttributes: *const c_void,
        bInitialOwner: BOOL,
        lpName: *const u16,
    ) -> HANDLE;

    pub fn CreateNamedPipeW(
        lpName: *const u16,
        dwOpenMode: DWORD,
        dwPipeMode: DWORD,
        nMaxInstances: DWORD,
        nOutBufferSize: DWORD,
        nInBufferSize: DWORD,
        nDefaultTimeOut: DWORD,
        lpSecurityAttributes: *const c_void,
    ) -> HANDLE;
    pub fn ConnectNamedPipe(hNamedPipe: HANDLE, lpOverlapped: *mut c_void) -> BOOL;
    pub fn DisconnectNamedPipe(hNamedPipe: HANDLE) -> BOOL;
    pub fn WaitNamedPipeW(lpNamedPipeName: *const u16, nTimeOut: DWORD) -> BOOL;

    pub fn CreateFileW(
        lpFileName: *const u16,
        dwDesiredAccess: DWORD,
        dwShareMode: DWORD,
        lpSecurityAttributes: *const c_void,
        dwCreationDisposition: DWORD,
        dwFlagsAndAttributes: DWORD,
        hTemplateFile: HANDLE,
    ) -> HANDLE;
    pub fn ReadFile(
        hFile: HANDLE,
        lpBuffer: *mut c_void,
        nNumberOfBytesToRead: DWORD,
        lpNumberOfBytesRead: *mut DWORD,
        lpOverlapped: *mut c_void,
    ) -> BOOL;
    pub fn WriteFile(
        hFile: HANDLE,
        lpBuffer: *const c_void,
        nNumberOfBytesToWrite: DWORD,
        lpNumberOfBytesWritten: *mut DWORD,
        lpOverlapped: *mut c_void,
    ) -> BOOL;
    pub fn PeekNamedPipe(
        hNamedPipe: HANDLE,
        lpBuffer: *mut c_void,
        nBufferSize: DWORD,
        lpBytesRead: *mut DWORD,
        lpTotalBytesAvail: *mut DWORD,
        lpBytesLeftThisMessage: *mut DWORD,
    ) -> BOOL;

    pub fn CreateToolhelp32Snapshot(dwFlags: DWORD, th32ProcessID: DWORD) -> HANDLE;
    pub fn Process32FirstW(hSnapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
    pub fn Process32NextW(hSnapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
    pub fn OpenProcess(dwDesiredAccess: DWORD, bInheritHandle: BOOL, dwProcessId: DWORD) -> HANDLE;
    pub fn QueryFullProcessImageNameW(
        hProcess: HANDLE,
        dwFlags: DWORD,
        lpExeName: *mut u16,
        lpdwSize: *mut DWORD,
    ) -> BOOL;
    pub fn TerminateProcess(hProcess: HANDLE, uExitCode: u32) -> BOOL;
    pub fn GetExitCodeProcess(hProcess: HANDLE, lpExitCode: *mut DWORD) -> BOOL;
    pub fn WaitForSingleObject(hHandle: HANDLE, dwMilliseconds: DWORD) -> DWORD;
    pub fn GetCurrentProcessId() -> DWORD;
    pub fn ProcessIdToSessionId(dwProcessId: DWORD, pSessionId: *mut DWORD) -> BOOL;
}

#[link(name = "user32")]
extern "system" {
    pub fn OpenClipboard(hWndNewOwner: HANDLE) -> BOOL;
    pub fn CloseClipboard() -> BOOL;
    pub fn GetClipboardData(uFormat: u32) -> HGLOBAL;
    pub fn IsClipboardFormatAvailable(format: u32) -> BOOL;
    pub fn GetClipboardSequenceNumber() -> DWORD;

    pub fn EnumDisplaySettingsW(
        lpszDeviceName: *const u16,
        iModeNum: DWORD,
        lpDevMode: *mut DEVMODEW,
    ) -> BOOL;
    pub fn EnumDisplayDevicesW(
        lpDevice: *const u16,
        iDevNum: DWORD,
        lpDisplayDevice: *mut DISPLAY_DEVICEW,
        dwFlags: DWORD,
    ) -> BOOL;

    pub fn keybd_event(bVk: u8, bScan: u8, dwFlags: DWORD, dwExtraInfo: usize);
}

#[link(name = "advapi32")]
extern "system" {
    pub fn RegOpenKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        ulOptions: DWORD,
        samDesired: DWORD,
        phkResult: *mut HKEY,
    ) -> i32;
    pub fn RegCreateKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        Reserved: DWORD,
        lpClass: *mut u16,
        dwOptions: DWORD,
        samDesired: DWORD,
        lpSecurityAttributes: *const c_void,
        phkResult: *mut HKEY,
        lpdwDisposition: *mut DWORD,
    ) -> i32;
    pub fn RegQueryValueExW(
        hKey: HKEY,
        lpValueName: *const u16,
        lpReserved: *mut DWORD,
        lpType: *mut DWORD,
        lpData: *mut u8,
        lpcbData: *mut DWORD,
    ) -> i32;
    pub fn RegSetValueExW(
        hKey: HKEY,
        lpValueName: *const u16,
        Reserved: DWORD,
        dwType: DWORD,
        lpData: *const u8,
        cbData: DWORD,
    ) -> i32;
    pub fn RegDeleteKeyW(hKey: HKEY, lpSubKey: *const u16) -> i32;
    pub fn RegDeleteValueW(hKey: HKEY, lpValueName: *const u16) -> i32;
    pub fn RegEnumKeyExW(
        hKey: HKEY,
        dwIndex: DWORD,
        lpName: *mut u16,
        lpcchName: *mut DWORD,
        lpReserved: *mut DWORD,
        lpClass: *mut u16,
        lpcchClass: *mut DWORD,
        lpftLastWriteTime: *mut c_void,
    ) -> i32;
    pub fn RegCloseKey(hKey: HKEY) -> i32;
    pub fn GetUserNameW(lpBuffer: *mut u16, pcbBuffer: *mut DWORD) -> BOOL;
}

// ============================================================================
// RAII 句柄与错误辅助
// ============================================================================

/// 判定 Win32 内核句柄是否无效（同时排除 `NULL` 与 `INVALID_HANDLE_VALUE`）。
#[inline]
pub fn is_invalid_handle(h: HANDLE) -> bool {
    h.is_null() || h == INVALID_HANDLE_VALUE
}

/// 持有所有权的 Win32 内核对象句柄，`Drop` 时自动 `CloseHandle`。
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

// SAFETY: Win32 内核对象句柄（互斥体、命名管道、进程句柄、快照等）属进程级句柄表项，
// 跨线程移交所有权并在持有线程释放或执行单线程 I/O 均合法。
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    /// 接管一个非空且非 `INVALID_HANDLE_VALUE` 的 Win32 内核句柄。
    pub fn from_raw(h: HANDLE) -> Option<Self> {
        if is_invalid_handle(h) {
            None
        } else {
            Some(Self(h))
        }
    }

    #[inline]
    pub fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !is_invalid_handle(self.0) {
            // SAFETY: `self.0` 是本结构独占持有的有效 Win32 内核句柄，仅在 Drop 关闭一次。
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

/// 持有所有权的 Win32 注册表键句柄，`Drop` 时自动 `RegCloseKey`。
/// 绝不用于包裹 `HKEY_CURRENT_USER` / `HKEY_LOCAL_MACHINE` 等预定义根键。
#[derive(Debug)]
pub struct OwnedRegKey(HKEY);

impl OwnedRegKey {
    #[inline]
    pub fn as_raw(&self) -> HKEY {
        self.0
    }
}

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `self.0` 是通过 `RegOpenKeyExW` / `RegCreateKeyExW` 打开的独占注册表键句柄。
            unsafe {
                RegCloseKey(self.0);
            }
            self.0 = 0;
        }
    }
}

/// 读取当前线程最近一次 Win32 错误码（必须紧跟失败的 Win32 调用）。
#[inline]
pub fn last_error_code() -> u32 {
    // SAFETY: `GetLastError` 无前提条件，读取当前线程 TLS 中的错误码。
    unsafe { GetLastError() }
}

/// 由 Win32 错误码构造 `io::Error`。
#[inline]
pub fn os_error_from_win32(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

/// 紧跟失败 Win32 调用获取 `io::Error`。
#[inline]
pub fn last_os_error() -> io::Error {
    os_error_from_win32(last_error_code())
}

// ============================================================================
// 宽字符串编解码
// ============================================================================

/// 将 Rust `OsStr` / `&str` 编码为以 NUL 结尾的 UTF-16 向量。
pub fn to_wide_null(s: impl AsRef<OsStr>) -> Vec<u16> {
    let mut wide: Vec<u16> = s.as_ref().encode_wide().collect();
    wide.push(0);
    wide
}

/// 将已知长度的 UTF-16 切片（遇到首个 NUL 即截断）转为 `String`。
pub fn from_wide_bounded(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len])
}

/// 展开 `REG_EXPAND_SZ` 中的 `%VAR%` 环境变量占位符。
///
/// 若两次调用之间环境变量变长（`written > needed`），按新长度最多重试 4 次，仍不足则返回 `Err`，
/// 绝不静默截断。
pub fn expand_env_strings(input: &str) -> io::Result<String> {
    if !input.contains('%') {
        return Ok(input.to_string());
    }
    let src = to_wide_null(input);
    // SAFETY: `src` 以 NUL 结尾；`lpDst` 为空且 `nSize = 0` 时返回所需字符数（含末尾 NUL）。
    let mut needed = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), null_mut(), 0) };
    if needed == 0 {
        return Err(last_os_error());
    }
    for _ in 0..4 {
        let mut buf = vec![0u16; needed as usize];
        // SAFETY: `buf` 长度为 `needed` 个 UTF-16 单元，可写且不会越界。
        let written = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), buf.as_mut_ptr(), needed) };
        if written == 0 {
            return Err(last_os_error());
        }
        if written > needed {
            needed = written;
            continue;
        }
        return Ok(from_wide_bounded(&buf[..written as usize]));
    }
    Err(io::Error::new(
        io::ErrorKind::Interrupted,
        "展开环境变量时目标长度持续变化，超过重试上限",
    ))
}

// ============================================================================
// 安全注册表读写封装
// ============================================================================

/// 打开注册表键；键不存在返回 `Ok(None)`，其他错误返回 `Err`。
pub fn reg_open_key(root: HKEY, subkey: &str, sam: u32) -> io::Result<Option<OwnedRegKey>> {
    let wide = to_wide_null(subkey);
    let mut out: HKEY = 0;
    // SAFETY: `wide` 以 NUL 结尾，`&mut out` 为有效可写指针。
    let rc = unsafe { RegOpenKeyExW(root, wide.as_ptr(), 0, sam, &mut out) };
    if rc == ERROR_SUCCESS {
        Ok(Some(OwnedRegKey(out)))
    } else if rc == ERROR_FILE_NOT_FOUND {
        Ok(None)
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// 创建或打开注册表键。
pub fn reg_create_key(root: HKEY, subkey: &str, sam: u32) -> io::Result<OwnedRegKey> {
    let wide = to_wide_null(subkey);
    let mut out: HKEY = 0;
    let mut disp: DWORD = 0;
    // SAFETY: `wide` 以 NUL 结尾，`&mut out` 与 `&mut disp` 均为有效可写指针。
    let rc = unsafe {
        RegCreateKeyExW(
            root,
            wide.as_ptr(),
            0,
            null_mut(),
            REG_OPTION_NON_VOLATILE,
            sam,
            null(),
            &mut out,
            &mut disp,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(OwnedRegKey(out))
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// 读取 `REG_DWORD` 注册表值；值不存在返回 `Ok(None)`，类型不是 `REG_DWORD` 返回 `InvalidData`。
pub fn reg_query_dword(key: &OwnedRegKey, value_name: &str) -> io::Result<Option<u32>> {
    let wide = to_wide_null(value_name);
    let mut val_type: DWORD = 0;
    let mut data: u32 = 0;
    let mut cb_data: DWORD = std::mem::size_of::<u32>() as DWORD;
    // SAFETY: `wide` 以 NUL 结尾，`&mut data` 长度 4 字节与 `cb_data` 一致。
    let rc = unsafe {
        RegQueryValueExW(
            key.as_raw(),
            wide.as_ptr(),
            null_mut(),
            &mut val_type,
            (&mut data as *mut u32).cast::<u8>(),
            &mut cb_data,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc));
    }
    if val_type != REG_DWORD || cb_data != std::mem::size_of::<u32>() as DWORD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("注册表值 {value_name:?} 类型为 {val_type}，期望 REG_DWORD"),
        ));
    }
    Ok(Some(data))
}

/// 读取 `REG_SZ` 或 `REG_EXPAND_SZ` 注册表字符串值。
///
/// 严格按两阶段查大小再读取，容忍值未以 NUL 结尾，并在 `REG_EXPAND_SZ` 时自动展开环境变量；
/// 值不存在返回 `Ok(None)`，值类型不是字符串返回 `Err(InvalidData)`。
pub fn reg_query_string(key: &OwnedRegKey, value_name: &str) -> io::Result<Option<String>> {
    let wide_name = to_wide_null(value_name);
    let mut val_type: DWORD = 0;
    let mut cb_data: DWORD = 0;

    // 阶段 1：先查询所需字节数与值类型
    // SAFETY: `wide_name` 以 NUL 结尾，`lpData` 为空指针用于查询大小。
    let rc = unsafe {
        RegQueryValueExW(
            key.as_raw(),
            wide_name.as_ptr(),
            null_mut(),
            &mut val_type,
            null_mut(),
            &mut cb_data,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc));
    }
    if val_type != REG_SZ && val_type != REG_EXPAND_SZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("注册表值 {value_name:?} 类型为 {val_type}，期望 REG_SZ 或 REG_EXPAND_SZ"),
        ));
    }
    if cb_data == 0 {
        return Ok(Some(String::new()));
    }

    // 阶段 2：按字节数分配 UTF-16 缓冲（向上取整 +1 留 NUL 余量），并发写变大时重试
    for _ in 0..4 {
        let cap_u16 = (cb_data as usize).div_ceil(2) + 1;
        let mut buf = vec![0u16; cap_u16];
        let mut actual_bytes = (buf.len() * 2) as DWORD;
        // SAFETY: `buf` 实际容量为 `actual_bytes` 字节，与传入长度一致。
        let rc2 = unsafe {
            RegQueryValueExW(
                key.as_raw(),
                wide_name.as_ptr(),
                null_mut(),
                &mut val_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if rc2 == ERROR_MORE_DATA {
            cb_data = actual_bytes;
            continue;
        }
        if rc2 == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if rc2 != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc2));
        }
        if val_type != REG_SZ && val_type != REG_EXPAND_SZ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("注册表值 {value_name:?} 类型变为 {val_type}，期望字符串"),
            ));
        }
        // 按实际返回字节数切片（向下取整到完整 u16），不依赖值末尾一定存在 NUL
        let units = (actual_bytes as usize / 2).min(buf.len());
        let decoded = from_wide_bounded(&buf[..units]);
        if val_type == REG_EXPAND_SZ {
            return expand_env_strings(&decoded).map(Some);
        }
        return Ok(Some(decoded));
    }

    Err(io::Error::new(
        io::ErrorKind::Interrupted,
        format!("读取注册表字符串 {value_name:?} 时值持续变化（ERROR_MORE_DATA）"),
    ))
}

/// 写入 `REG_SZ` 字符串值（含结尾 NUL）。
pub fn reg_set_sz(key: &OwnedRegKey, value_name: &str, value: &str) -> io::Result<()> {
    let wide_name = to_wide_null(value_name);
    let wide_val = to_wide_null(value);
    let cb_data = (wide_val.len() * 2) as DWORD;
    // SAFETY: `wide_name` 与 `wide_val` 均以 NUL 结尾，`cb_data` 为 `wide_val` 精确字节数。
    let rc = unsafe {
        RegSetValueExW(
            key.as_raw(),
            wide_name.as_ptr(),
            0,
            REG_SZ,
            wide_val.as_ptr().cast::<u8>(),
            cb_data,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// 删除指定注册表子键（仅删单层空键）；不存在返回 `Ok(false)`，实际删除返回 `Ok(true)`。
pub fn reg_delete_key(root: HKEY, subkey: &str) -> io::Result<bool> {
    let wide = to_wide_null(subkey);
    // SAFETY: `wide` 以 NUL 结尾，`root` 为有效注册表键句柄。
    let rc = unsafe { RegDeleteKeyW(root, wide.as_ptr()) };
    if rc == ERROR_SUCCESS {
        Ok(true)
    } else if rc == ERROR_FILE_NOT_FOUND {
        Ok(false)
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// 枚举指定注册表键下的所有直接子键名。
pub fn reg_enum_subkeys(key: &OwnedRegKey) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let mut index: DWORD = 0;
    let mut buf = [0u16; 256];
    loop {
        let mut cch: DWORD = buf.len() as DWORD;
        // SAFETY: `buf` 长度为 256 个 UTF-16 单元（超过注册表键名上限 255 字符），`cch` 传入精确容量。
        let rc = unsafe {
            RegEnumKeyExW(
                key.as_raw(),
                index,
                buf.as_mut_ptr(),
                &mut cch,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc));
        }
        let len = (cch as usize).min(buf.len());
        names.push(from_wide_bounded(&buf[..len]));
        index = index.saturating_add(1);
    }
    Ok(names)
}

/// 向 Win32 文件/命名管道句柄完整写入全部字节。
pub fn write_all_handle(handle: &OwnedHandle, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let chunk_len = data.len().min(u32::MAX as usize) as DWORD;
        let mut written: DWORD = 0;
        // SAFETY: `handle` 为有效句柄，`data` 指向至少 `chunk_len` 字节可读内存，`&mut written` 可写。
        let ok = unsafe {
            WriteFile(
                handle.as_raw(),
                data.as_ptr().cast::<c_void>(),
                chunk_len,
                &mut written,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "Win32 WriteFile 写入 0 字节",
            ));
        }
        data = &data[written as usize..];
    }
    Ok(())
}

/// 判定管道读/窥探错误码是否代表对端关闭（应映射为 EOF 即 `Ok(0)`）。
#[inline]
pub fn is_pipe_eof_error(code: u32) -> bool {
    matches!(
        code,
        ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA
    )
}

/// 去除 Windows `\\?\C:\...` 扩展盘符前缀，便于写入注册表与展示。
pub fn strip_verbatim_drive_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return std::path::PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// 确保未使用的 `ptr::null` 等导入在各平台构建时无警告。
#[inline]
pub fn null_handle() -> HANDLE {
    ptr::null_mut()
}
