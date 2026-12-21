//! 平台抽象契约（T09 冻结版本）。
//!
//! 本模块定义 10 个对象安全且 `Send + Sync` 的平台 trait，以及跨平台共用的报告类型、
//! 错误类型、遮蔽凭据类型、路径安全绳纯函数与通用代理归并函数。
//!
//! 归属分工：
//! - **通用层（本 crate）**：`.env` 凭据存储、代理归并逻辑、路径安全绳判定、IPC JSON 行协议、
//!   热唤起消息编解码、切集与清退协调器。
//! - **T10（Windows 后端）**：剪贴板监听、系统代理读取、硬件探测、协议注册、单实例与命名管道、
//!   进程枚举与终止、媒体暂停、mpv 命名管道 IPC、Windows 依赖检查。
//! - **T13（Linux 后端）**：X11/Wayland 剪贴板能力与监听、桌面代理读取、硬件探测、协议注册、
//!   单实例与 Unix Domain Socket、进程枚举与终止、MPRIS 媒体暂停、mpv Unix socket IPC、Linux 依赖检查。
//! - **T11（egui GUI）**：只依赖本 crate 冻结的 trait 对象（`Box<dyn ...>` / `Arc<dyn ...>`）与协调器。

use std::fmt;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use biliyt_core::proxy::{
    classify, normalize_system_proxy, pick_env_proxy, probe_ports_with, resolve, ProxyKind,
};
use biliyt_core::yt::DeviceProfile;
use serde_json::Value;

use crate::ipc::{encode_mpv_command, ActivationMessage};

/// 通用默认显示分辨率宽（探测回退用）。
pub const DEFAULT_DISPLAY_WIDTH: u32 = 1920;
/// 通用默认显示分辨率高（探测回退用）。
pub const DEFAULT_DISPLAY_HEIGHT: u32 = 1080;
/// 通用默认显示刷新率（探测回退用）。
pub const DEFAULT_DISPLAY_REFRESH_HZ: u32 = 60;
/// 默认同机 HTTP 代理端口 TCP 探测超时（对照 legacy 0.3s）。
pub const DEFAULT_PROXY_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

// ============================================================================
// 统一错误与后台线程停止句柄
// ============================================================================

/// 平台抽象层统一错误类型。
#[derive(Debug)]
pub enum PlatformError {
    /// 当前平台或会话环境不支持该能力（例如无后台剪贴板权限的会话）。
    Unsupported(String),
    /// 底层 I/O 失败（文件、管道、套接字、进程操作等）。
    Io(io::Error),
    /// 协议消息畸形、版本号不支持、URL 非法或参数不合法。
    InvalidData(String),
    /// 其他平台后端错误。
    Other(String),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlatformError::Unsupported(msg) => write!(f, "平台不支持: {msg}"),
            PlatformError::Io(err) => write!(f, "平台 I/O 错误: {err}"),
            PlatformError::InvalidData(msg) => write!(f, "数据或协议非法: {msg}"),
            PlatformError::Other(msg) => write!(f, "平台错误: {msg}"),
        }
    }
}

impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PlatformError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for PlatformError {
    fn from(err: io::Error) -> Self {
        PlatformError::Io(err)
    }
}

/// 平台抽象层统一返回结果。
pub type PlatformResult<T> = Result<T, PlatformError>;

/// 通用后台工作线程停止句柄（供 [`ClipboardWatcher`]、[`SingleInstance`] 与 IPC 监听循环共用）。
///
/// **退出时限契约**：后端工作线程在停止标志置位后**必须在约 1 秒内退出**。若线程会阻塞在
/// `accept` / `read` 等系统调用上，后端必须配置读超时（参见 [`MpvEventStream::read_event`]）
/// 或通过 [`WorkerHandle::with_on_stop`] 注册唤醒回调解除阻塞；`WorkerHandle::stop` 与 `Drop`
/// 均会 `join` 非自身线程，违反该契约会导致 GUI 退出挂死。
pub struct WorkerHandle {
    stop: Arc<AtomicBool>,
    on_stop: Option<Box<dyn FnOnce() + Send>>,
    join: Option<thread::JoinHandle<()>>,
}

impl WorkerHandle {
    /// 绑定停止标志与工作线程句柄。
    pub fn new(stop: Arc<AtomicBool>, join: thread::JoinHandle<()>) -> Self {
        Self {
            stop,
            on_stop: None,
            join: Some(join),
        }
    }

    /// 绑定停止标志、可选唤醒回调与可选工作线程句柄。
    pub fn with_on_stop(
        stop: Arc<AtomicBool>,
        on_stop: impl FnOnce() + Send + 'static,
        join: Option<thread::JoinHandle<()>>,
    ) -> Self {
        Self {
            stop,
            on_stop: Some(Box::new(on_stop)),
            join,
        }
    }

    /// 构造一个无后台线程的空句柄（便于测试 mock 或立即返回场景）。
    pub fn inert() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            on_stop: None,
            join: None,
        }
    }

    /// 仅置位停止标志而不等待线程退出。
    pub fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// 查询是否已收到停止请求。
    pub fn is_stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// 请求停止并等待后台线程退出。
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(wake) = self.on_stop.take() {
            wake();
        }
        if let Some(handle) = self.join.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

impl fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerHandle")
            .field("stop_requested", &self.stop.load(Ordering::Acquire))
            .field("has_thread", &self.join.is_some())
            .finish()
    }
}

// ============================================================================
// 1. ClipboardWatcher
// ============================================================================

/// 剪贴板后台监听能力声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardCapability {
    /// 支持后台持续监听剪贴板文本变化。
    Supported,
    /// 当前会话不支持后台监听（例如受限桌面协议），`reason` 直接展示给 GUI 提示用户。
    UnsupportedBackground { reason: String },
}

/// 剪贴板文本事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardEvent {
    pub text: String,
}

/// 剪贴板后台监听会话（含事件接收端与停止句柄）。
#[derive(Debug)]
pub struct ClipboardWatch {
    pub receiver: mpsc::Receiver<ClipboardEvent>,
    pub handle: WorkerHandle,
}

impl ClipboardWatch {
    /// 停止后台监听并回收工作线程。
    pub fn stop(self) {
        self.handle.stop();
    }
}

/// 剪贴板读取与后台监听契约。
///
/// - **实现方**：T10（Windows 后端）、T13（Linux X11/Wayland 后端）。
/// - **调用方预期**：GUI 启动时先查 [`ClipboardWatcher::capability`] 决定是否提示受限原因；
///   「刷新监听」主动读取调用 [`ClipboardWatcher::read_text`]；后台监听经 `mpsc` 投递文本事件并可用句柄停止。
/// - **线程退出契约**：后台监听线程在停止标志置位后必须在约 1 秒内退出（阻塞等待须配合超时或
///   [`WorkerHandle::with_on_stop`] 唤醒），否则 `WorkerHandle` 丢弃 `join` 会导致 GUI 退出挂死。
/// - **失败语义**：剪贴板本身为空或非文本可返回 `Ok(String::new())`；底层打不开剪贴板或环境不支持必须返回 `Err`，
///   不得用空串静默吞错。不支持后台监听时 [`ClipboardWatcher::start_watch`] 必须返回 `PlatformError::Unsupported`。
pub trait ClipboardWatcher: Send + Sync {
    /// 查询当前环境的后台剪贴板监听能力。
    fn capability(&self) -> ClipboardCapability;

    /// 主动读取当前剪贴板文本（用于「刷新监听」主动读取）。
    fn read_text(&self) -> PlatformResult<String>;

    /// 启动后台剪贴板监听，以不短于 `poll_interval` 的节奏通过通道投递文本事件。
    fn start_watch(&self, poll_interval: Duration) -> PlatformResult<ClipboardWatch>;
}

// ============================================================================
// 2. SystemProxy + 通用代理归并
// ============================================================================

/// 操作系统代理配置来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxySource {
    /// 环境变量（`HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` 等，优先级最高）。
    Env,
    /// 操作系统系统代理设置。
    System,
    /// 未检测到可用代理配置。
    None,
}

/// 通用代理归并结果（直接供 GUI 提示与 mpv / yt-dlp 参数组装消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProxy {
    /// 供 mpv `--http-proxy` 使用的代理地址（mpv 仅支持 HTTP 代理）。
    pub mpv_proxy: Option<String>,
    /// 供 yt-dlp `--proxy` / `ytdl-raw-options` 使用的代理地址（可保留 SOCKS）。
    pub ytdlp_proxy: Option<String>,
    /// 命中的配置来源。
    pub source: ProxySource,
    /// 识别到的代理协议分类（未配置时为 `None`）。
    pub kind: Option<ProxyKind>,
    /// 面向 GUI 的告警信息（例如 PAC 无法解析、SOCKS 同机未探到 HTTP 端口、读取系统代理出错）。
    pub warnings: Vec<String>,
}

/// 操作系统代理原始值读取契约。
///
/// - **实现方**：T10（Windows 系统代理设置）、T13（Linux 桌面代理配置）。
/// - **调用方预期**：本 trait 只负责返回操作系统层面的原始代理串（未开启返回 `Ok(None)`）；
///   环境变量优先、PAC 识别、SOCKS 同机 HTTP 端口探测一律走通用函数 [`resolve_proxy`] / [`resolve_proxy_with`]。
/// - **失败语义**：系统配置读取异常时返回 `Err`，通用层会记录告警而非静默吞掉。
pub trait SystemProxy: Send + Sync {
    /// 读取操作系统代理原始地址串；未启用系统代理时返回 `Ok(None)`。
    fn raw_system_proxy(&self) -> PlatformResult<Option<String>>;
}

/// 通用 TCP 连通性探测默认实现（供 [`resolve_proxy`] 探测同机 HTTP 代理端口）。
pub fn tcp_can_connect(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// 通用代理归并函数（环境变量与 TCP 探测均可注入，供单元测试零网络执行）。
///
/// 规则完全复用 `biliyt_core::proxy`：
/// 1. 环境变量优先于操作系统代理；
/// 2. 系统代理无 scheme 时自动补 `http://`；
/// 3. PAC 脚本返回 `(None, None)` 并附带明确告警，绝不静默假装直连无事；
/// 4. SOCKS 代理探测同 host 常见 HTTP 端口：探到则 mpv 走 HTTP、yt-dlp 保留 SOCKS；未探到则附带告警。
pub fn resolve_proxy_with(
    system: &dyn SystemProxy,
    get_env: impl Fn(&str) -> Option<String>,
    mut can_connect: impl FnMut(&str, u16) -> bool,
) -> ResolvedProxy {
    let mut warnings = Vec::new();
    let (source, raw) = if let Some(env_raw) = pick_env_proxy(get_env) {
        (ProxySource::Env, Some(env_raw))
    } else {
        match system.raw_system_proxy() {
            Ok(Some(sys_raw)) => match normalize_system_proxy(&sys_raw) {
                Some(norm) => (ProxySource::System, Some(norm)),
                None => (ProxySource::None, None),
            },
            Ok(None) => (ProxySource::None, None),
            Err(err) => {
                warnings.push(format!("读取系统代理失败，将按无代理继续: {err}"));
                (ProxySource::None, None)
            }
        }
    };

    let Some(raw_str) = raw else {
        return ResolvedProxy {
            mpv_proxy: None,
            ytdlp_proxy: None,
            source: ProxySource::None,
            kind: None,
            warnings,
        };
    };

    let kind = classify(&raw_str);
    let (mpv_proxy, ytdlp_proxy) = resolve(Some(raw_str), |host| {
        probe_ports_with(host, &mut can_connect)
    });

    match kind {
        ProxyKind::Pac => {
            warnings.push(
                "检测到 PAC 自动代理脚本，无法自动解析实际代理地址；请改用固定 HTTP/SOCKS 代理或设置代理环境变量。"
                    .to_string(),
            );
        }
        ProxyKind::Socks if mpv_proxy.is_none() => {
            warnings.push(
                "当前代理为 SOCKS 协议且未探测到同机 HTTP 代理端口：yt-dlp 将使用 SOCKS 代理，mpv 无法直接走 SOCKS。"
                    .to_string(),
            );
        }
        _ => {}
    }

    ResolvedProxy {
        mpv_proxy,
        ytdlp_proxy,
        source,
        kind: Some(kind),
        warnings,
    }
}

/// 使用真实进程环境变量与默认 TCP 探测执行代理归并。
pub fn resolve_proxy(system: &dyn SystemProxy) -> ResolvedProxy {
    resolve_proxy_with(
        system,
        |key| std::env::var(key).ok(),
        |host, port| tcp_can_connect(host, port, DEFAULT_PROXY_PROBE_TIMEOUT),
    )
}

// ============================================================================
// 3. HardwareProbe
// ============================================================================

/// 硬件与显示能力探测报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareProbeReport {
    /// `biliyt-core` 构造的设备画像（分辨率分级、编解码硬解权重与摘要）。
    pub profile: DeviceProfile,
    /// 显示器信息来源说明（仅用于展示/日志，调用方不得解析其文案判断回退）。
    pub display_source: String,
    /// GPU 信息来源说明。
    pub gpu_source: String,
    /// 显示器分辨率是否回退到了默认值（显式布尔契约，替代字符串猜测）。
    pub display_is_fallback: bool,
    /// 探测过程中的补充说明或降级提示。
    pub notes: Vec<String>,
}

impl HardwareProbeReport {
    /// 构造标准默认回退报告（1920x1080@60Hz、空 GPU 列表、`display_is_fallback = true`）。
    pub fn fallback(reason: impl Into<String>) -> Self {
        let reason_str = reason.into();
        let profile = DeviceProfile::from_hardware(
            DEFAULT_DISPLAY_WIDTH,
            DEFAULT_DISPLAY_HEIGHT,
            DEFAULT_DISPLAY_REFRESH_HZ,
            Vec::new(),
        );
        Self {
            profile,
            display_source: "默认回退 (1920x1080@60Hz)".to_string(),
            gpu_source: "未探测".to_string(),
            display_is_fallback: true,
            notes: vec![reason_str],
        }
    }
}

/// 本机显示器与 GPU 硬解能力探测契约。
///
/// - **实现方**：T10（Windows 后端）、T13（Linux 后端）。
/// - **调用方预期**：探测失败时后端可降级返回 `display_is_fallback = true` 的报告并在 `notes` 说明原因；
///   当 `force_fallback == true` 时应跳过系统探测直接返回默认画像。
/// - **失败语义**：仅在调用方要求或遇到不可恢复的系统异常时返回 `Err`；常规探不到屏幕应通过
///   `display_is_fallback = true` 与 `notes` 如实汇报。
pub trait HardwareProbe: Send + Sync {
    /// 探测设备显示与 GPU 能力并生成画像报告。
    fn probe(&self, force_fallback: bool) -> PlatformResult<HardwareProbeReport>;
}

// ============================================================================
// 4. ProtocolRegistrar
// ============================================================================

/// `biliyt://` 自定义协议注册结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolRegistrationStatus {
    /// 系统协议已存在且正指向当前可执行文件，无需重复写入。
    AlreadyCurrent,
    /// 已新建或覆盖指向 `target_exe`（含程序搬家后的路径自愈）。
    Registered { target_exe: PathBuf },
    /// 按策略跳过注册（例如源码开发态且 `force == false`）。
    Skipped { reason: String },
}

/// `biliyt://` 自定义协议注册与注销契约。
///
/// - **实现方**：T10（Windows 用户级协议注册）、T13（Linux desktop entry / xdg-mime）。
/// - **调用方预期（搬家自愈语义）**：若协议此前已注册到其他路径，[`ProtocolRegistrar::ensure_registered`]
///   必须自动覆盖改写为当前的 `exe_path` 并返回 [`ProtocolRegistrationStatus::Registered`]；
///   若已指向当前路径则返回 [`ProtocolRegistrationStatus::AlreadyCurrent`] 不做无谓写入。
/// - **失败语义**：权限不足、写入失败或底层工具出错必须返回 `Err`，不得用 `bool` 静默吞错。
pub trait ProtocolRegistrar: Send + Sync {
    /// 确保自定义协议指向 `exe_path`；`force == true` 时即使在非打包开发态也执行写入。
    fn ensure_registered(
        &self,
        exe_path: &Path,
        force: bool,
    ) -> PlatformResult<ProtocolRegistrationStatus>;

    /// 注销自定义协议；返回 `Ok(true)` 表示实际删除了注册项，`Ok(false)` 表示原本未注册。
    fn unregister(&self) -> PlatformResult<bool>;
}

// ============================================================================
// 5. SingleInstance
// ============================================================================

/// 主实例热唤起消息监听端。
#[derive(Debug)]
pub struct SingleInstanceListener {
    pub receiver: mpsc::Receiver<ActivationMessage>,
    pub handle: WorkerHandle,
}

impl SingleInstanceListener {
    /// 停止监听并释放监听线程。
    pub fn stop(self) {
        self.handle.stop();
    }
}

/// 单实例抢占结果。
#[derive(Debug)]
pub enum SingleInstanceOutcome {
    /// 当前进程成为主实例，并获得已解码热唤起消息的监听端。
    Primary(SingleInstanceListener),
    /// 已有主实例在运行，调用方可按需调用 [`SingleInstance::forward_activation`] 转发消息后退出。
    AlreadyRunning,
}

/// 单实例守卫与热唤起消息转发契约。
///
/// - **实现方**：T10（Windows 互斥体 + 命名管道）、T13（Linux 文件锁 + Unix Domain Socket）。
/// - **调用方预期**：与 legacy 不同，Rust 版热唤起**严禁读写剪贴板**；全部经本机 IPC 通道传递
///   [`ActivationMessage`]，且主实例解码侧必须二次校验 URL 仅放行 `http(s)://`。
/// - **锁生命周期契约**：主实例抢占的系统锁/互斥体/文件锁**必须一直存活至 [`SingleInstanceListener`]
///   被丢弃为止**（可由监听线程、[`WorkerHandle::with_on_stop`] 闭包或后端内部状态托管），
///   绝不允许在 [`SingleInstance::acquire`] 返回时就提前释放。
/// - **线程退出契约**：监听线程在停止标志置位后必须在约 1 秒内退出（阻塞在 `accept`/`read` 上须靠读超时或
///   [`WorkerHandle::with_on_stop`] 唤醒回调），否则 `Drop` 时 `join` 会导致 GUI 退出挂死。
/// - **失败语义**：创建锁/监听端或转发消息失败返回 `Err`，不得静默假装转发成功。
pub trait SingleInstance: Send + Sync {
    /// 尝试成为主实例；成功返回监听端（主实例锁须保活至该监听端被丢弃），
    /// 已有实例则返回 [`SingleInstanceOutcome::AlreadyRunning`]。
    fn acquire(&self) -> PlatformResult<SingleInstanceOutcome>;

    /// 将热唤起消息转发给已运行的主实例（严禁触碰剪贴板）。
    fn forward_activation(&self, msg: &ActivationMessage) -> PlatformResult<()>;
}

// ============================================================================
// 6. ProcessGuard + 路径安全绳纯函数
// ============================================================================

/// 系统候选进程快照（用于旧 mpv 强杀安全绳判定）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    /// 可执行文件完整路径；因权限不足、进程刚退出等无法查询时必须为 `None`。
    pub exe_path: Option<PathBuf>,
}

/// 进程枚举与终止原语契约。
///
/// - **实现方**：T10（Windows 进程 API）、T13（Linux 进程遍历与信号）。
/// - **调用方预期**：本 trait 只提供进程枚举、温和终止、强杀和存活查询原语；
///   「只杀路径等于本软件播放器」的安全绳判定与三步清退时序全部由通用层
///   [`filter_owned_mpv_pids`] 与 [`crate::controller::evict_previous_mpv`] 完成。
/// - **路径规范化约定**：后端上报 [`ProcessInfo::exe_path`] 时能规范化（如展开符号链接）应尽量规范化，
///   调用方传入 `expected_player` 时亦然，以免符号链接差异导致安全绳漏认本软件 mpv。
/// - **失败语义**：枚举或杀进程失败返回 `Err`；目标 PID 查询不到路径时不要报错，而是以 `exe_path: None` 上报，
///   通用安全绳会一律跳过而不误杀。
pub trait ProcessGuard: Send + Sync {
    /// 该平台可执行文件路径比对是否大小写敏感（Windows 报 `false`，Linux 报 `true`）。
    fn path_case_sensitive(&self) -> bool;

    /// 枚举候选 mpv 进程列表（无需在后端做路径过滤）。
    fn list_candidate_processes(&self) -> PlatformResult<Vec<ProcessInfo>>;

    /// 温和终止单个进程（如 SIGTERM / 常规关闭）。
    fn terminate_pid(&self, pid: u32) -> PlatformResult<()>;

    /// 强制终止单个进程（如 SIGKILL / 强制结束）。
    fn force_kill_pid(&self, pid: u32) -> PlatformResult<()>;

    /// 检查指定 PID 当前是否存活。
    fn is_pid_alive(&self, pid: u32) -> PlatformResult<bool>;
}

/// 将可执行文件路径归一化为可比较的规范字符串（纯函数，不访问文件系统）。
///
/// 处理规则：
/// - 统一 `\` 与 `/` 分隔符；
/// - 去除 Windows 扩展路径前缀 `\\?\`（归一化后为 `//?/`，后接盘符时剥离）；
/// - 消解 `.`、`..` 段、连续分隔符与尾随斜杠；
/// - 按 `case_sensitive` 参数决定是否折叠大小写（不由通用层按 `cfg!` 猜测）。
pub fn normalize_exe_path(path: &Path, case_sensitive: bool) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut unified = trimmed.replace('\\', "/");

    // 处理扩展盘符路径 `//?/C:/...` → `C:/...`
    if let Some(rest) = unified.strip_prefix("//?/") {
        if has_drive_prefix(rest) {
            unified = rest.to_string();
        }
    }

    enum RootKind {
        None,
        Posix,
        Unc,
        Drive(String),
    }

    let (root, body) = if let Some(rest) = unified.strip_prefix("//") {
        (RootKind::Unc, rest)
    } else if has_drive_prefix(&unified) {
        let drive = unified[..2].to_string();
        let rest = unified[2..].trim_start_matches('/');
        (RootKind::Drive(drive), rest)
    } else if let Some(rest) = unified.strip_prefix('/') {
        (RootKind::Posix, rest)
    } else {
        (RootKind::None, unified.as_str())
    };

    let rooted = !matches!(root, RootKind::None);
    let mut stack: Vec<&str> = Vec::new();
    for seg in body.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = stack.last() {
                if last != ".." {
                    stack.pop();
                    continue;
                }
            }
            if !rooted {
                stack.push("..");
            }
            continue;
        }
        stack.push(seg);
    }

    let mut out = match root {
        RootKind::None => stack.join("/"),
        RootKind::Posix => {
            if stack.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", stack.join("/"))
            }
        }
        RootKind::Unc => {
            if stack.is_empty() {
                "//".to_string()
            } else {
                format!("//{}", stack.join("/"))
            }
        }
        RootKind::Drive(drive) => {
            if stack.is_empty() {
                format!("{drive}/")
            } else {
                format!("{drive}/{}", stack.join("/"))
            }
        }
    };

    if !case_sensitive {
        out = out.to_lowercase();
    }
    out
}

fn has_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// 判定候选进程路径是否与本软件播放器路径指向同一可执行文件。
pub fn paths_match_executable(
    candidate: &Path,
    expected_player: &Path,
    case_sensitive: bool,
) -> bool {
    let left = normalize_exe_path(candidate, case_sensitive);
    let right = normalize_exe_path(expected_player, case_sensitive);
    !left.is_empty() && !right.is_empty() && left == right
}

/// 旧 mpv 强杀安全绳纯函数：仅保留可执行路径精确匹配本软件播放器的 PID。
///
/// 凡 `exe_path == None`（无法获取路径）或路径不匹配的独立 mpv 进程一律排除，绝不误杀。
pub fn filter_owned_mpv_pids(
    candidates: &[ProcessInfo],
    expected_player: &Path,
    case_sensitive: bool,
) -> Vec<u32> {
    candidates
        .iter()
        .filter(|proc_info| {
            proc_info
                .exe_path
                .as_deref()
                .is_some_and(|exe| paths_match_executable(exe, expected_player, case_sensitive))
        })
        .map(|proc_info| proc_info.pid)
        .collect()
}

// ============================================================================
// 7. MediaPause
// ============================================================================

/// 浏览器媒体暂停结果报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaPauseReport {
    /// 已尝试向一个或多个浏览器媒体会话发送暂停指令（可附带个别失败明细）。
    Paused {
        targets: Vec<String>,
        failures: Vec<(String, String)>,
    },
    /// 会话总线可用，但未发现浏览器媒体会话。
    NoBrowserSession,
    /// 暂停能力不可用（如无 D-Bus 会话总线、ListNames 失败等）。
    Unavailable { reason: String },
    /// 已发送系统级切换键（如 Windows `VK_MEDIA_PLAY_PAUSE`），系统不回告结果，无法确认。
    SentUnconfirmed { note: String },
}

impl MediaPauseReport {
    /// 格式化为一行面向用户的中文日志；`is_retry` 为 `true` 时标明是延迟补发。
    pub fn format_log(&self, is_retry: bool) -> String {
        let prefix = if is_retry {
            "[*] 补发暂停浏览器媒体"
        } else {
            "[*] 暂停浏览器媒体"
        };
        match self {
            MediaPauseReport::Paused { targets, failures } => {
                let fail_text = if failures.is_empty() {
                    None
                } else {
                    Some(
                        failures
                            .iter()
                            .map(|(t, r)| format!("{t}（{r}）"))
                            .collect::<Vec<_>>()
                            .join("、"),
                    )
                };
                match (targets.is_empty(), fail_text) {
                    (false, None) => {
                        format!("{prefix}：已发送 Pause 到 {}", targets.join("、"))
                    }
                    (false, Some(f)) => {
                        format!(
                            "{prefix}：已发送 Pause 到 {}；失败：{f}",
                            targets.join("、")
                        )
                    }
                    (true, Some(f)) => {
                        format!("{prefix}：发送 Pause 失败：{f}")
                    }
                    (true, None) => {
                        format!("{prefix}：未发现浏览器媒体会话")
                    }
                }
            }
            MediaPauseReport::NoBrowserSession => {
                format!("{prefix}：未发现浏览器媒体会话")
            }
            MediaPauseReport::Unavailable { reason } => {
                format!("{prefix}：不可用（{reason}）")
            }
            MediaPauseReport::SentUnconfirmed { note } => {
                format!("{prefix}：{note}")
            }
        }
    }
}

/// 暂停浏览器当前播放媒体的契约。
///
/// - **实现方**：Windows 媒体键、Linux MPRIS 暂停浏览器播放器。
/// - **失败语义**：起播前暂停浏览器视频不得阻断主起播流程，因此不返回 `PlatformResult`，
///   而是返回可观测的 [`MediaPauseReport`] 供运行时写入状态日志。
pub trait MediaPause: Send + Sync {
    /// 尝试暂停浏览器媒体播放并返回结果报告。
    fn pause_browser_media(&self) -> MediaPauseReport;

    /// 暂停操作是否幂等（只有幂等后端才允许在 mpv spawn 后延迟补发一次）。
    ///
    /// 默认 `false`；Windows 的 `VK_MEDIA_PLAY_PAUSE` 是切换键，绝不可补发。
    fn is_idempotent(&self) -> bool {
        false
    }
}

// ============================================================================
// 8. CredentialStore + Sessdata
// ============================================================================

/// B 站登录态 `SESSDATA` 的遮蔽包装类型。
///
/// `Debug` 与 `Display` 均遮蔽明文值，防止凭据随日志、错误消息或诊断结构泄露；
/// 仅在组装 mpv HTTP 请求头、B 站 API Cookie 或持久化写入时通过 [`Sessdata::expose`] 显式取出。
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Sessdata(String);

impl Sessdata {
    /// 从原始值构造并去除首尾水平空格/制表符（保留换行/回车等控制字符，由持久化层显式校验拒绝）。
    pub fn new(raw: impl Into<String>) -> Self {
        let s = raw.into();
        Self(s.trim_matches([' ', '\t']).to_string())
    }

    /// 构造空凭据（表示未登录）。
    pub fn empty() -> Self {
        Self(String::new())
    }

    /// 是否为空（未登录）。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 显式访问明文值（调用方须保证不落入日志与临时文件）。
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Sessdata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("Sessdata(<empty>)")
        } else {
            f.write_str("Sessdata(<redacted>)")
        }
    }
}

impl fmt::Display for Sessdata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("<empty>")
        } else {
            f.write_str("<redacted>")
        }
    }
}

/// 登录凭据持久化读写契约。
///
/// - **实现方**：通用层 [`crate::env_store::DotEnvCredentialStore`]（基于 `.env` 原子读写）；
///   T10 / T13 传入各自配置目录即可复用，亦可提供其他凭据后端。
/// - **调用方预期**：凭据文件缺失时 [`CredentialStore::load_sessdata`] 返回空 [`Sessdata`] 而非错误；
///   写入必须保证原子性与最小权限（Unix 下 `0600`）。
/// - **失败语义**：I/O 错误或权限收紧失败必须如实返回 `Err`，严禁吞错。
pub trait CredentialStore: Send + Sync {
    /// 读取已保存的 `SESSDATA`；不存在时返回 `Ok(Sessdata::empty())`。
    fn load_sessdata(&self) -> PlatformResult<Sessdata>;

    /// 持久化保存 `SESSDATA`。
    fn save_sessdata(&self, sessdata: &Sessdata) -> PlatformResult<()>;
}

// ============================================================================
// 9. MpvIpc + MpvCommand + MpvEventStream
// ============================================================================

/// 一条 mpv JSON IPC 命令（对应 `{"command": [...]}`）。
///
/// 参数使用 `serde_json::Value` 保留原始 JSON 类型，避免 `observe_property` 的整数 `id`
/// 被压扁为字符串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MpvCommand {
    pub args: Vec<Value>,
}

impl MpvCommand {
    /// 直接用 `serde_json::Value` 列表构造命令。
    pub fn new(args: Vec<Value>) -> Self {
        Self { args }
    }

    /// 由纯字符串参数序列构造命令（例如从 `biliyt_core::mpv::ipc_loadfile_cmds` 转换）。
    pub fn from_strings<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            args: args.into_iter().map(|s| Value::String(s.into())).collect(),
        }
    }

    /// 构造 `["observe_property", id, property]`（`id` 严格编码为 JSON 整数）。
    pub fn observe_property(id: i64, property: &str) -> Self {
        Self {
            args: vec![
                Value::String("observe_property".to_string()),
                Value::from(id),
                Value::String(property.to_string()),
            ],
        }
    }

    /// 构造 `["set_property", property, value]`。
    pub fn set_property_str(property: &str, value: &str) -> Self {
        Self::from_strings(["set_property", property, value])
    }

    /// 构造 `["loadfile", url, "replace"]`。
    pub fn loadfile_replace(url: &str) -> Self {
        Self::from_strings(["loadfile", url, "replace"])
    }

    /// 构造 `["audio-add", url, "select"]`。
    pub fn audio_add_select(url: &str) -> Self {
        Self::from_strings(["audio-add", url, "select"])
    }

    /// 构造 `["quit"]`（优雅退出，可释放独占音频设备）。
    pub fn quit() -> Self {
        Self::from_strings(["quit"])
    }

    /// 编码为以 `\n` 结尾的单行 JSON 命令。
    pub fn to_json_line(&self) -> String {
        encode_mpv_command(self)
    }
}

/// [`MpvEventStream::read_event`] 单次读取结果。
///
/// 明确区分「收到事件」「读超时暂无数据」「对端关闭」，避免把读超时与 EOF 混淆。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvEventRead {
    /// 收到一条合法 JSON 对象事件。
    Event(Value),
    /// 本次读取超时且尚无完整事件到达；调用方应检查停止标志后再继续读。
    Timeout,
    /// 对端已关闭连接（EOF）。
    Eof,
}

/// 已连接的 mpv IPC 事件流（长连接读写）。
///
/// 通用传输骨架 [`crate::ipc::MpvJsonLineConn`] 已为任意 `Read + Write + Send` 流实现本 trait，
/// T10（命名管道流）与 T13（Unix Domain Socket 流）直接包裹即可。
///
/// **读超时硬契约**：后端**必须**为底层流配置读超时，确保无数据时 [`MpvEventStream::read_event`]
/// 周期性返回 `Ok(MpvEventRead::Timeout)`，超时周期**不超过 500ms**，绝不允许无限阻塞
/// （否则长时间无事件期间 GUI 退出调用 `WorkerHandle::stop` / `Drop` 会永久挂死）。
pub trait MpvEventStream: Send {
    /// 在该长连接上发送一条命令（如订阅 `eof-reached`）。
    fn send_command(&mut self, cmd: &MpvCommand) -> PlatformResult<()>;

    /// 读取下一条合法 JSON 对象事件：
    /// - `Ok(MpvEventRead::Event(v))`：收到合法 JSON 对象；
    /// - `Ok(MpvEventRead::Timeout)`：读超时（周期 <= 500ms）尚无完整事件，已读半行字节须保留待下轮续拼；
    /// - `Ok(MpvEventRead::Eof)`：对端已关闭连接；
    /// - `Err(e)`：底层 I/O 错误或协议异常（如超长无换行行）。
    ///
    /// 空行与坏 JSON 行须由实现自动跳过不崩。
    fn read_event(&mut self) -> PlatformResult<MpvEventRead>;
}

/// mpv IPC 客户端原语契约。
///
/// - **实现方**：T10（Windows 命名管道）、T13（Linux Unix Domain Socket）。
/// - **调用方预期**：探测端点成功即关闭（不留句柄）；单次发命令走短连接；事件监听走长连接，
///   且长连接底层读超时须不超过 500ms（T13 用 `UnixStream::set_read_timeout`，T10 用 `PeekNamedPipe` 轮询或重叠 I/O 超时）。
/// - **失败语义**：[`MpvIpc::probe_endpoint`] 仅在非预期系统错误时返 `Err`，端点不存在/超时未就绪返 `Ok(false)`；
///   [`MpvIpc::send_command`] 与 [`MpvIpc::connect_events`] 连接或写入失败如实返 `Err`。
pub trait MpvIpc: Send + Sync {
    /// 返回当前 IPC 端点名称（管道名或 socket 路径），供用户告警文案展示。
    fn endpoint(&self) -> &str;

    /// 探测 IPC 端点是否存在并可连接（连接成功即关闭，对照 legacy `_pipe_open`）。
    fn probe_endpoint(&self, timeout: Duration) -> PlatformResult<bool>;

    /// 临时连接端点发送一条命令后立即关闭。
    fn send_command(&self, cmd: &MpvCommand, timeout: Duration) -> PlatformResult<()>;

    /// 打开事件订阅长连接，供自动连播与快捷键切集监听循环使用。
    fn connect_events(&self, timeout: Duration) -> PlatformResult<Box<dyn MpvEventStream>>;
}

// ============================================================================
// 10. DepChecker
// ============================================================================

/// 运行依赖检查请求参数（由调用方显式传入路径，后端不猜测全局目录）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepCheckRequest {
    /// 显式指定的 `mpv` 可执行文件路径（`None` 时按平台规则查找）。
    pub mpv_path: Option<PathBuf>,
    /// 显式指定的 `yt-dlp` 可执行文件路径（`None` 时按平台规则查找）。
    pub ytdlp_path: Option<PathBuf>,
    /// 显式指定的 mpv 配置目录。
    pub config_dir: Option<PathBuf>,
    /// 显式指定的 `.env` 凭据文件路径（检查存在性，不读取内容）。
    pub env_path: Option<PathBuf>,
    /// 显式指定的 `bili-ipc.lua` 脚本路径。
    pub lua_script_path: Option<PathBuf>,
}

/// 单项依赖检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepCheckItem {
    /// 稳定机器标识（如 `"mpv"` / `"yt-dlp"` / `"js-runtime"` / `"mpv-conf"` / `"bili-ipc-lua"` / `"env"`）。
    pub id: String,
    /// 面向用户的展示标签。
    pub label: String,
    /// 是否通过检查。
    pub ok: bool,
    /// 详细说明（版本号、定位路径或缺失原因）。
    pub detail: String,
    /// 是否为必需依赖。
    pub required: bool,
    /// 可选修复提示（例如安装命令或配置放置位置，供 GUI/CLI 引导修复）。
    pub remediation: Option<String>,
}

/// 完整依赖检查报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepsReport {
    pub items: Vec<DepCheckItem>,
}

impl DepsReport {
    /// 所有必需依赖是否全部就绪。
    pub fn all_required_ok(&self) -> bool {
        self.items.iter().all(|it| !it.required || it.ok)
    }

    /// 返回缺失的必需依赖项列表。
    pub fn missing_required(&self) -> Vec<&DepCheckItem> {
        self.items
            .iter()
            .filter(|it| it.required && !it.ok)
            .collect()
    }
}

/// 外部工具与配置文件依赖检查契约。
///
/// - **实现方**：T10（Windows 便携包布局检查）、T13（Linux 系统包与安装命令提示）。
/// - **调用方预期**：检查过程不得读取或回显 `.env` 明文内容；每一项带稳定 `id` 与可选 `remediation`。
/// - **失败语义**：单个依赖缺失应记录为 `DepCheckItem { ok: false, .. }` 而非整次检查返回 `Err`；
///   仅在检查器自身发生无法继续的系统错误时返回 `Err`。
pub trait DepChecker: Send + Sync {
    /// 按请求参数执行依赖检查并返回逐项报告。
    fn check(&self, req: &DepCheckRequest) -> PlatformResult<DepsReport>;
}
