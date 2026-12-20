//! Windows 原生平台后端（T10，零外部依赖手写 Win32 FFI）。
//!
//! 实现 `biliyt-platform` 冻结的全部 Windows 端能力，供 T11 GUI 与协调器装配调用。

pub mod clipboard;
pub mod deps;
pub mod ffi;
pub mod hardware;
pub mod media;
pub mod mpv_ipc;
pub mod process;
pub mod protocol;
pub mod proxy;
pub mod single_instance;

pub use clipboard::{run_clipboard_watch_loop, start_clipboard_watch_with, WindowsClipboard};
pub use deps::{
    config_dir, config_dir_with, credential_store, credential_store_with, discover_win_executable,
    discover_win_js_runtime, discover_win_lua_script, discover_win_mpv_conf,
    probe_version_with_timeout, WindowsDepChecker,
};
pub use hardware::{WindowsHardwareProbe, DISPLAY_CLASS_REG_SUBKEY};
pub use media::{
    build_media_pause_sequence, pause_browser_media_with, MediaKeyEvent, WindowsMediaPause,
};
pub use mpv_ipc::{
    default_mpv_ipc, mpv_ipc_from_env, NamedPipeStream, WindowsMpvIpc, DEFAULT_EVENT_READ_TIMEOUT,
};
pub use process::WindowsProcessGuard;
pub use protocol::{is_cargo_target_exe, WindowsProtocolRegistrar, DEFAULT_PROTOCOL_SUBKEY};
pub use proxy::{parse_windows_proxy_server, WindowsSystemProxy, DEFAULT_INTERNET_SETTINGS_SUBKEY};
pub use single_instance::{
    WindowsSingleInstance, DEFAULT_ACTIVATION_PIPE_NAME, DEFAULT_MUTEX_NAME,
};
