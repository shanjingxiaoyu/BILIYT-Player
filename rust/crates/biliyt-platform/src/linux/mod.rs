//! Linux 原生平台后端集合（完整 10 个平台能力：剪贴板 + 系统代理 + 硬件探测 + 协议注册 +
//! 单实例 + 进程守卫 + mpv IPC + 媒体暂停 + 依赖检查 + 凭据存储）。
//!
//! 组装入口为 [`LinuxPlatform`]：
//! - 持有 [`LinuxPaths`] 与全部 10 个 Linux 后端 / 通用凭据存储实例；
//! - `CredentialStore` 直接复用通用层 [`DotEnvCredentialStore::from_config_dir`]；
//! - `ClipboardWatcher` 按 `WAYLAND_DISPLAY` > `DISPLAY` 判定会话并缓存探测结果。

pub mod clipboard;
pub mod cmd;
pub mod deps;
pub mod hardware;
pub mod instance;
pub mod media_pause;
pub mod mpris;
pub mod mpv_ipc;
pub mod paths;
pub mod process;
pub mod protocol;
pub mod proxy;

use std::sync::Arc;

use crate::env_store::DotEnvCredentialStore;

pub use clipboard::{
    classify_wayland_globals, detect_display_session, map_wayland_probe_result,
    wayland_mode_to_capability, DisplaySession, LinuxClipboardWatcher, WaylandClipboardMode,
    WaylandDataControlProtocol, HEADLESS_SESSION_REASON, WAYLAND_NO_DATA_CONTROL_REASON,
};
pub use cmd::{CmdError, CmdOutput, CommandRunner, ProcessCommandRunner};
pub use deps::{parse_mpv_version, parse_ytdlp_date_version, LinuxDepChecker};
pub use hardware::{
    parse_drm_modes, parse_lspci_output, parse_xrandr_output, scan_pci_display_ids,
    select_drm_display, DrmDisplay, LinuxHardwareProbe,
};
pub use instance::LinuxSingleInstance;
pub use media_pause::{
    is_browser_mpris_name, parse_dbus_string_array, parse_playback_status, LinuxMediaPause,
};
pub use mpris::{
    discover_mpris_plugin, discover_mpris_plugin_from, MPRIS_PATH_ENV_VAR, MPRIS_PLUGIN_CANDIDATES,
};
pub use mpv_ipc::LinuxMpvIpc;
pub use paths::LinuxPaths;
pub use process::{is_proc_stat_zombie, read_proc_exe, strip_deleted_suffix, LinuxProcessGuard};
pub use protocol::{
    escape_desktop_exec_arg, is_dev_build_path, render_desktop_entry, strip_biliyt_from_mimeapps,
    LinuxProtocolRegistrar,
};
pub use proxy::{
    is_kde_desktop, parse_kioslaverc, percent_encode_userinfo, read_kioslaverc_file,
    unquote_gsettings_value, LinuxSystemProxy,
};

/// Linux 平台后端完整组装结构体（涵盖 10 个冻结平台 trait）。
pub struct LinuxPlatform {
    pub paths: LinuxPaths,
    pub clipboard: Arc<LinuxClipboardWatcher>,
    pub system_proxy: Arc<LinuxSystemProxy>,
    pub hardware: Arc<LinuxHardwareProbe>,
    pub protocol_registrar: Arc<LinuxProtocolRegistrar>,
    pub single_instance: Arc<LinuxSingleInstance>,
    pub process_guard: Arc<LinuxProcessGuard>,
    pub mpv_ipc: Arc<LinuxMpvIpc>,
    pub media_pause: Arc<LinuxMediaPause>,
    pub dep_checker: Arc<LinuxDepChecker>,
    pub credential_store: Arc<DotEnvCredentialStore>,
}

impl LinuxPlatform {
    /// 从当前进程环境变量构造完整 Linux 后端集合。
    pub fn from_env() -> Self {
        Self::with_paths(LinuxPaths::from_env())
    }

    /// 使用指定的 [`LinuxPaths`] 构造 Linux 后端集合（便于隔离目录测试与组装验证）。
    ///
    /// 凭据存储复用通用层 [`DotEnvCredentialStore::from_config_dir`]，配置目录取 `paths.config_dir`；
    /// mpv IPC 端点取 `paths.resolve_mpv_ipc_endpoint(None)`（固定名 `bili-mpv-ipc.sock`，支持 `BILIYT_IPC_PATH` 覆盖）。
    pub fn with_paths(paths: LinuxPaths) -> Self {
        let clipboard = Arc::new(LinuxClipboardWatcher::from_env());
        let system_proxy = Arc::new(LinuxSystemProxy::new(paths.kioslaverc()));
        let hardware = Arc::new(LinuxHardwareProbe::from_env());
        let protocol_registrar = Arc::new(LinuxProtocolRegistrar::new(paths.clone()));
        let single_instance = Arc::new(LinuxSingleInstance::new(paths.clone()));
        let process_guard = Arc::new(LinuxProcessGuard::new());
        let mpv_ipc = Arc::new(LinuxMpvIpc::new(paths.resolve_mpv_ipc_endpoint(None)));
        let media_pause = Arc::new(LinuxMediaPause::new());
        let dep_checker = Arc::new(LinuxDepChecker::from_env(paths.home_dir.clone()));
        let credential_store = Arc::new(DotEnvCredentialStore::from_config_dir(
            None,
            Some(&paths.config_dir),
        ));

        Self {
            paths,
            clipboard,
            system_proxy,
            hardware,
            protocol_registrar,
            single_instance,
            process_guard,
            mpv_ipc,
            media_pause,
            dep_checker,
            credential_store,
        }
    }
}
