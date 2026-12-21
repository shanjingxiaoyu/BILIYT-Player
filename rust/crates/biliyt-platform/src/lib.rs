//! `biliyt-platform`：BiliYTPlayer 跨平台抽象契约与通用协调器。
//!
//! 本 crate 冻结 10 个对象安全且 `Send + Sync` 的平台 trait（供 T10 Windows 后端、
//! T13 Linux 后端与 T11 egui GUI 对接），并提供全部平台无关的通用能力：
//! - [`traits`]：10 个平台 trait、统一错误类型、遮蔽凭据 [`Sessdata`]、路径安全绳与通用代理归并；
//! - [`env_store`]：通用 `.env` 凭据存储（0600 权限与原子写）及配置/IPC 路径解析；
//! - [`ipc`]：传输无关的 mpv JSON 行协议骨架与单实例热唤起消息编解码；
//! - [`controller`]：可注入时钟、旧 mpv 三步清退、管道就绪验证、单实例启动协调与切集并发代次协调器。

pub mod controller;
pub mod env_store;
pub mod ipc;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod traits;

pub use controller::{
    acquire_or_forward_activation, evict_previous_mpv, format_evict_warning,
    format_pipe_ready_warning, parse_mpv_nav_event, wait_pipe_ready, Clock, CoordinatorTimeouts,
    EpisodeController, EpisodeSnapshot, EpisodeStreamResolver, EvictReport, IpcMonitorStep,
    PipeReadyResult, ResolvedEpisodeStream, StaleStage, StartupAction, SwitchOutcome, SystemClock,
    TrackedProcessOutcome, EOF_OBSERVE_ID,
};
pub use env_store::{
    load_sessdata_from_path, parse_sessdata_from_dotenv, resolve_env_path,
    resolve_env_path_from_env, resolve_ipc_path, resolve_ipc_path_from_env, save_sessdata_to_path,
    temp_env_path, DotEnvCredentialStore, ENV_PATH_VAR, IPC_PATH_VAR,
};
pub use ipc::{
    decode_activation_message, decode_mpv_event_line, encode_activation_message,
    encode_mpv_command, read_activation_message, validate_http_url, ActivationMessage,
    MpvJsonLineConn, ACTIVATION_MAX_BYTES, ACTIVATION_PROTOCOL_VERSION, MPV_IPC_MAX_LINE_BYTES,
};
pub use traits::{
    filter_owned_mpv_pids, normalize_exe_path, paths_match_executable, resolve_proxy,
    resolve_proxy_with, tcp_can_connect, ClipboardCapability, ClipboardEvent, ClipboardWatch,
    ClipboardWatcher, CredentialStore, DepCheckItem, DepCheckRequest, DepChecker, DepsReport,
    HardwareProbe, HardwareProbeReport, MediaPause, MediaPauseReport, MpvCommand, MpvEventRead,
    MpvEventStream, MpvIpc, PlatformError, PlatformResult, ProcessGuard, ProcessInfo,
    ProtocolRegistrar, ProtocolRegistrationStatus, ProxySource, ResolvedProxy, Sessdata,
    SingleInstance, SingleInstanceListener, SingleInstanceOutcome, SystemProxy, WorkerHandle,
    DEFAULT_DISPLAY_HEIGHT, DEFAULT_DISPLAY_REFRESH_HZ, DEFAULT_DISPLAY_WIDTH,
    DEFAULT_PROXY_PROBE_TIMEOUT,
};

#[cfg(windows)]
pub mod win;

#[cfg(windows)]
pub use win::{
    config_dir, credential_store, default_mpv_ipc, WindowsClipboard, WindowsDepChecker,
    WindowsHardwareProbe, WindowsMediaPause, WindowsMpvIpc, WindowsProcessGuard,
    WindowsProtocolRegistrar, WindowsSingleInstance, WindowsSystemProxy,
};
