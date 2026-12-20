//! Linux 剪贴板读取与后台监听（实现 [`ClipboardWatcher`]）。
//!
//! 会话判定顺序（严格遵循 T13-2 契约）：
//! 1. `WAYLAND_DISPLAY` 非空 → 一律走 Wayland（即使 `DISPLAY` 同时存在，绝不借 XWayland 冒充，
//!    防止读到陈旧剪贴板播错视频）；
//!    - 首次探测只读连接 Wayland 合成器列 `wl_registry` globals 并缓存结果（不建 surface、不碰 selection）；
//!    - 存在 `ext_data_control_manager_v1`（优先）或 `zwlr_data_control_manager_v1` → 报 `Supported`
//!      并走对应 data-control 协议实现 `read_text` 与 `start_watch`（注：无 wlroots/ext 合成器实机验证，
//!      详见 T13-2 报告）；
//!    - 两者皆无（例如 GNOME Shell 50.1 实测仅暴露 `wl_data_device_manager`）→ 报 `UnsupportedBackground`，
//!      `start_watch` 与 `read_text` 均返回 `PlatformError::Unsupported`（仅陈述原因，操作引导由 GUI 层统一拼接）；
//!    - 探测连接失败 → 降级为 `UnsupportedBackground` 并说明原因，不崩。
//! 2. 否则 `DISPLAY` 非空 → 走纯 Rust `x11rb` X11 实现（`CLIPBOARD` selection、`UTF8_STRING` 退 `STRING`、
//!    支持 `INCR` 分片与超时/上限保护；后台监听优先 `XFixes` selection owner 通知，不可用退到 `poll_interval` 轮询）。
//! 3. 两者皆空 → `UnsupportedBackground`。

pub mod wayland;
pub mod x11;

use std::env;
use std::io;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::traits::{
    ClipboardCapability, ClipboardWatch, ClipboardWatcher, PlatformError, PlatformResult,
};

/// 单次剪贴板文本读取硬上限（4 MiB），防止恶意/超大剪贴板耗尽内存。
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

/// 剪贴板单次同步读取默认超时。
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Wayland 会话缺少 data-control 协议时的原因说明（纯原因，无尾部句号，交互引导由 GUI 层统一拼接）。
pub const WAYLAND_NO_DATA_CONTROL_REASON: &str =
    "当前 Wayland 桌面环境基于安全限制未开放后台剪贴板协议，无法后台监听或全局读取剪贴板";

/// 无图形显示会话（`WAYLAND_DISPLAY` 与 `DISPLAY` 均未设置）时的原因说明（纯原因，无尾部句号）。
pub const HEADLESS_SESSION_REASON: &str =
    "未检测到 Wayland 或 X11 图形显示会话（WAYLAND_DISPLAY 与 DISPLAY 均未设置），无法访问系统剪贴板";

/// Linux 桌面显示会话类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplaySession {
    Wayland { display: String },
    X11 { display: String },
    Headless,
}

/// 纯函数：按规则判定当前显示会话。
///
/// `WAYLAND_DISPLAY` 非空时一律返回 [`DisplaySession::Wayland`]，即使 `DISPLAY` 同时存在
/// （避免误用 XWayland 的陈旧剪贴板）。
pub fn detect_display_session(
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> DisplaySession {
    if let Some(wl) = wayland_display.map(str::trim).filter(|s| !s.is_empty()) {
        return DisplaySession::Wayland {
            display: wl.to_string(),
        };
    }
    if let Some(x11) = x11_display.map(str::trim).filter(|s| !s.is_empty()) {
        return DisplaySession::X11 {
            display: x11.to_string(),
        };
    }
    DisplaySession::Headless
}

/// Wayland 支持的后台剪贴板控制协议（`ExtV1` 优先于 `WlrV1`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandDataControlProtocol {
    ExtV1,
    WlrV1,
}

/// Wayland registry 探测后的剪贴板能力分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaylandClipboardMode {
    DataControl(WaylandDataControlProtocol),
    Unsupported { reason: String },
}

/// 纯函数：根据 Wayland `wl_registry` 枚举出的 global 接口名列表判定剪贴板模式。
///
/// 优先级：`ext_data_control_manager_v1` > `zwlr_data_control_manager_v1` > 不支持。
pub fn classify_wayland_globals<'a, I>(globals: I) -> WaylandClipboardMode
where
    I: IntoIterator<Item = &'a str>,
{
    let mut has_ext = false;
    let mut has_wlr = false;
    for iface in globals {
        if iface == "ext_data_control_manager_v1" {
            has_ext = true;
        } else if iface == "zwlr_data_control_manager_v1" {
            has_wlr = true;
        }
    }
    if has_ext {
        WaylandClipboardMode::DataControl(WaylandDataControlProtocol::ExtV1)
    } else if has_wlr {
        WaylandClipboardMode::DataControl(WaylandDataControlProtocol::WlrV1)
    } else {
        WaylandClipboardMode::Unsupported {
            reason: WAYLAND_NO_DATA_CONTROL_REASON.to_string(),
        }
    }
}

/// 纯函数：将 Wayland globals 探测结果（含连接错误）映射为 [`WaylandClipboardMode`]。
pub fn map_wayland_probe_result(probe: Result<Vec<String>, String>) -> WaylandClipboardMode {
    match probe {
        Ok(globals) => classify_wayland_globals(globals.iter().map(String::as_str)),
        Err(err) => WaylandClipboardMode::Unsupported {
            reason: format!("无法连接 Wayland 合成器探测剪贴板能力（{err}）"),
        },
    }
}

/// 将 [`WaylandClipboardMode`] 映射为冻结 trait 的 [`ClipboardCapability`]。
pub fn wayland_mode_to_capability(mode: &WaylandClipboardMode) -> ClipboardCapability {
    match mode {
        WaylandClipboardMode::DataControl(_) => ClipboardCapability::Supported,
        WaylandClipboardMode::Unsupported { reason } => {
            ClipboardCapability::UnsupportedBackground {
                reason: reason.clone(),
            }
        }
    }
}

#[derive(Debug, Clone)]
enum ResolvedBackend {
    X11 {
        display: String,
    },
    X11Unavailable {
        display: String,
        reason: String,
    },
    WaylandDataControl {
        display: String,
        runtime_dir: Option<PathBuf>,
        protocol: WaylandDataControlProtocol,
    },
    Unsupported {
        reason: String,
    },
}

/// Linux 剪贴板读取与后台监听后端（探测结果经 [`OnceLock`] 缓存，不会重复连合成器）。
pub struct LinuxClipboardWatcher {
    session: DisplaySession,
    xdg_runtime_dir: Option<PathBuf>,
    read_timeout: Duration,
    force_x11_poll_fallback: bool,
    resolved: OnceLock<ResolvedBackend>,
}

impl LinuxClipboardWatcher {
    /// 从当前进程环境变量构造（不立即连接合成器/X11，首次调用时惰性探测并缓存）。
    pub fn from_env() -> Self {
        let wl = env::var("WAYLAND_DISPLAY").ok();
        let x11 = env::var("DISPLAY").ok();
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self::with_env(wl.as_deref(), x11.as_deref(), runtime_dir)
    }

    /// 显式注入 `WAYLAND_DISPLAY` / `DISPLAY` / `XDG_RUNTIME_DIR` 构造（便于隔离测试）。
    pub fn with_env(
        wayland_display: Option<&str>,
        x11_display: Option<&str>,
        xdg_runtime_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            session: detect_display_session(wayland_display, x11_display),
            xdg_runtime_dir,
            read_timeout: DEFAULT_READ_TIMEOUT,
            force_x11_poll_fallback: false,
            resolved: OnceLock::new(),
        }
    }

    /// 仅针对指定 X11 显示号构造（例如测试中的 Xvfb `:99`，绝不触碰宿主 Wayland 会话）。
    pub fn for_x11_display(display: impl Into<String>) -> Self {
        let d = display.into();
        Self::with_env(None, Some(&d), None)
    }

    /// 覆盖单次剪贴板读取超时时间。
    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// 测试专用：强制 X11 后台监听跳过 XFixes 走 `poll_interval` 轮询回退路径。
    pub fn with_force_x11_poll_fallback(mut self, force: bool) -> Self {
        self.force_x11_poll_fallback = force;
        self
    }

    /// 查看判定的显示会话类型。
    pub fn session(&self) -> &DisplaySession {
        &self.session
    }

    fn resolve(&self) -> &ResolvedBackend {
        self.resolved.get_or_init(|| match &self.session {
            DisplaySession::Headless => ResolvedBackend::Unsupported {
                reason: HEADLESS_SESSION_REASON.to_string(),
            },
            DisplaySession::Wayland { display } => {
                let probe = wayland::probe_wayland_globals(
                    display,
                    self.xdg_runtime_dir.as_deref(),
                    self.read_timeout,
                );
                match map_wayland_probe_result(probe) {
                    WaylandClipboardMode::DataControl(protocol) => {
                        ResolvedBackend::WaylandDataControl {
                            display: display.clone(),
                            runtime_dir: self.xdg_runtime_dir.clone(),
                            protocol,
                        }
                    }
                    WaylandClipboardMode::Unsupported { reason } => {
                        ResolvedBackend::Unsupported { reason }
                    }
                }
            }
            DisplaySession::X11 { display } => match x11::probe_x11_display(display) {
                Ok(()) => ResolvedBackend::X11 {
                    display: display.clone(),
                },
                Err(reason) => ResolvedBackend::X11Unavailable {
                    display: display.clone(),
                    reason,
                },
            },
        })
    }
}

impl ClipboardWatcher for LinuxClipboardWatcher {
    fn capability(&self) -> ClipboardCapability {
        match self.resolve() {
            ResolvedBackend::X11 { .. } | ResolvedBackend::WaylandDataControl { .. } => {
                ClipboardCapability::Supported
            }
            ResolvedBackend::X11Unavailable { reason, .. } => {
                ClipboardCapability::UnsupportedBackground {
                    reason: reason.clone(),
                }
            }
            ResolvedBackend::Unsupported { reason } => ClipboardCapability::UnsupportedBackground {
                reason: reason.clone(),
            },
        }
    }

    fn read_text(&self) -> PlatformResult<String> {
        match self.resolve() {
            ResolvedBackend::X11 { display } => {
                x11::read_clipboard_text(display, self.read_timeout)
            }
            ResolvedBackend::X11Unavailable { display, reason } => Err(PlatformError::Other(
                format!("无法连接 X11 显示 {display} 读取剪贴板：{reason}"),
            )),
            ResolvedBackend::WaylandDataControl {
                display,
                runtime_dir,
                protocol,
            } => wayland::read_clipboard_text(
                display,
                runtime_dir.as_deref(),
                *protocol,
                self.read_timeout,
            ),
            ResolvedBackend::Unsupported { reason } => {
                Err(PlatformError::Unsupported(reason.clone()))
            }
        }
    }

    fn start_watch(&self, poll_interval: Duration) -> PlatformResult<ClipboardWatch> {
        match self.resolve() {
            ResolvedBackend::X11 { display } => x11::start_x11_watch(
                display,
                poll_interval,
                self.read_timeout,
                self.force_x11_poll_fallback,
            ),
            ResolvedBackend::X11Unavailable { reason, .. } => {
                Err(PlatformError::Unsupported(reason.clone()))
            }
            ResolvedBackend::WaylandDataControl {
                display,
                runtime_dir,
                protocol,
            } => wayland::start_wayland_watch(
                display,
                runtime_dir.as_deref(),
                *protocol,
                self.read_timeout,
            ),
            ResolvedBackend::Unsupported { reason } => {
                Err(PlatformError::Unsupported(reason.clone()))
            }
        }
    }
}

/// 等待文件描述符可读（处理 `EINTR`），超时返回 `Ok(false)`。
pub(crate) fn poll_fd_readable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 指向合法单元素栈上 `pollfd` 结构体，nfds=1。
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            continue;
        }
        return Err(err);
    }
}
