//! Linux MPRIS 浏览器媒体暂停（实现 [`MediaPause`]）。
//!
//! 通过 `dbus-send --session` 子进程实现（不引入 `zbus`）：
//! - 无 `DBUS_SESSION_BUS_ADDRESS`、无服务、命令失败或超时一律静默返回 `false`；
//! - 严格过滤目标名，仅暂停浏览器类 MPRIS（`firefox` / `chrome` / `google-chrome` /
//!   `chromium` / `brave` / `edge` / `microsoft-edge` / `opera` / `vivaldi` / `zen`，
//!   兼容 `.instance...` 后缀与频道后缀）；**绝不**暂停 `mpv`、`VLC`、`Spotify` 等独立播放器；
//! - 先查询 `PlaybackStatus`，仅对 `"Playing"` 发送 `Pause`；
//! - 每次调用叠加 `dbus-send --reply-timeout` 与 runner 超时双保险。

use std::env;
use std::sync::Arc;
use std::time::Duration;

use crate::linux::cmd::{CommandRunner, ProcessCommandRunner};
use crate::traits::MediaPause;

/// `dbus-send` 协议级应答超时（毫秒）。
const DBUS_REPLY_TIMEOUT_MS: &str = "1000";
/// 外部命令 runner 超时（双保险，略大于 `--reply-timeout`）。
const DEFAULT_RUNNER_TIMEOUT: Duration = Duration::from_secs(2);

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";

const BROWSER_PREFIXES: [&str; 10] = [
    "firefox",
    "chrome",
    "google-chrome",
    "chromium",
    "brave",
    "edge",
    "microsoft-edge",
    "opera",
    "vivaldi",
    "zen",
];

type BusCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Linux MPRIS 媒体暂停后端。
pub struct LinuxMediaPause {
    runner: Arc<dyn CommandRunner>,
    has_session_bus: BusCheck,
    timeout: Duration,
}

impl Default for LinuxMediaPause {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxMediaPause {
    /// 使用真实 `dbus-send` 子进程与 `DBUS_SESSION_BUS_ADDRESS` 检测构造。
    pub fn new() -> Self {
        Self {
            runner: Arc::new(ProcessCommandRunner::new()),
            has_session_bus: Arc::new(|| {
                env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
            }),
            timeout: DEFAULT_RUNNER_TIMEOUT,
        }
    }

    /// 注入自定义 runner 与会话总线判定函数（便于测试，绝不触碰真实 D-Bus 会话）。
    pub fn with_deps(
        runner: Arc<dyn CommandRunner>,
        has_session_bus: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            runner,
            has_session_bus: Arc::new(has_session_bus),
            timeout: DEFAULT_RUNNER_TIMEOUT,
        }
    }

    fn list_names(&self) -> Vec<String> {
        let reply_arg = format!("--reply-timeout={DBUS_REPLY_TIMEOUT_MS}");
        let Ok(out) = self.runner.run_simple(
            "dbus-send",
            &[
                "--session",
                "--print-reply",
                &reply_arg,
                "--dest=org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus.ListNames",
            ],
            self.timeout,
        ) else {
            return Vec::new();
        };
        if !out.success() {
            return Vec::new();
        }
        parse_dbus_string_array(&out.stdout_lossy())
    }

    fn is_playing(&self, service_name: &str) -> bool {
        let reply_arg = format!("--reply-timeout={DBUS_REPLY_TIMEOUT_MS}");
        let dest_arg = format!("--dest={service_name}");
        let Ok(out) = self.runner.run_simple(
            "dbus-send",
            &[
                "--session",
                "--print-reply",
                &reply_arg,
                &dest_arg,
                "/org/mpris/MediaPlayer2",
                "org.freedesktop.DBus.Properties.Get",
                "string:org.mpris.MediaPlayer2.Player",
                "string:PlaybackStatus",
            ],
            self.timeout,
        ) else {
            return false;
        };
        if !out.success() {
            return false;
        }
        parse_playback_status(&out.stdout_lossy()).as_deref() == Some("Playing")
    }

    fn send_pause(&self, service_name: &str) -> bool {
        let reply_arg = format!("--reply-timeout={DBUS_REPLY_TIMEOUT_MS}");
        let dest_arg = format!("--dest={service_name}");
        self.runner
            .run_simple(
                "dbus-send",
                &[
                    "--session",
                    "--print-reply",
                    &reply_arg,
                    &dest_arg,
                    "/org/mpris/MediaPlayer2",
                    "org.mpris.MediaPlayer2.Player.Pause",
                ],
                self.timeout,
            )
            .is_ok_and(|out| out.success())
    }
}

impl MediaPause for LinuxMediaPause {
    fn pause_browser_media(&self) -> bool {
        if !(self.has_session_bus)() {
            return false;
        }
        let mut paused_any = false;
        for name in self.list_names() {
            if !is_browser_mpris_name(&name) {
                continue;
            }
            if !self.is_playing(&name) {
                continue;
            }
            if self.send_pause(&name) {
                paused_any = true;
            }
        }
        paused_any
    }
}

/// 判定 D-Bus 服务名是否属于浏览器类 MPRIS 实例（严禁匹配 `mpv`、`vlc`、`spotify` 等播放器）。
pub fn is_browser_mpris_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(MPRIS_PREFIX) else {
        return false;
    };
    let base = rest.split('.').next().unwrap_or("").to_ascii_lowercase();
    BROWSER_PREFIXES
        .iter()
        .any(|prefix| base == *prefix || base.starts_with(&format!("{prefix}-")))
}

/// 从 `dbus-send --print-reply` 的 `ListNames` 输出中提取字符串数组元素。
pub fn parse_dbus_string_array(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(after_type) = trimmed.strip_prefix("string ") else {
            continue;
        };
        if let Some(val) = extract_quoted(after_type.trim()) {
            names.push(val);
        }
    }
    names
}

/// 从 `dbus-send --print-reply` 的 `Properties.Get PlaybackStatus` 输出中提取状态字符串。
pub fn parse_playback_status(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        let body = trimmed
            .strip_prefix("variant")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        if let Some(after_type) = body.strip_prefix("string ") {
            return extract_quoted(after_type.trim());
        }
    }
    None
}

fn extract_quoted(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.to_string())
}
