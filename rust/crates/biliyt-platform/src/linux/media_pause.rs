//! Linux MPRIS 浏览器媒体暂停（实现 [`MediaPause`]）。
//!
//! 通过 `dbus-send --session` 子进程实现（不引入 `zbus`）：
//! - 无 `DBUS_SESSION_BUS_ADDRESS`、ListNames 失败或单个 Pause 失败均如实写入 [`MediaPauseReport`]，不再静默吞错；
//! - 严格过滤目标名，仅暂停浏览器类 MPRIS（`firefox` / `chrome` / `google-chrome` /
//!   `chromium` / `brave` / `edge` / `microsoft-edge` / `opera` / `vivaldi` / `zen`，
//!   兼容 `.instance...` 后缀与频道后缀）；**绝不**暂停 `mpv`、`VLC`、`Spotify` 等独立播放器；
//! - 对所有命中的浏览器 MPRIS 会话无条件发 `Pause`（幂等，对已暂停的会话无害），
//!   不再前置查询 `PlaybackStatus`；
//! - 每次调用叠加 `dbus-send --reply-timeout` 与 runner 超时双保险。

use std::env;
use std::sync::Arc;
use std::time::Duration;

use crate::linux::cmd::{CmdOutput, CommandRunner, ProcessCommandRunner};
use crate::traits::{MediaPause, MediaPauseReport};

/// `dbus-send` 协议级应答超时（毫秒）。
const DBUS_REPLY_TIMEOUT_MS: &str = "1000";
/// 外部命令 runner 超时（双保险，略大于 `--reply-timeout`）。
const DEFAULT_RUNNER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ERROR_SUMMARY_CHARS: usize = 120;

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

    fn list_names(&self) -> Result<Vec<String>, String> {
        let reply_arg = format!("--reply-timeout={DBUS_REPLY_TIMEOUT_MS}");
        let out = self
            .runner
            .run_simple(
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
            )
            .map_err(|err| format!("ListNames 调用失败：{err}"))?;
        if !out.success() {
            return Err(format!("ListNames 失败：{}", format_cmd_failure(&out)));
        }
        Ok(parse_dbus_string_array(&out.stdout_lossy()))
    }

    fn send_pause(&self, service_name: &str) -> Result<(), String> {
        let reply_arg = format!("--reply-timeout={DBUS_REPLY_TIMEOUT_MS}");
        let dest_arg = format!("--dest={service_name}");
        let out = self
            .runner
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
            .map_err(|err| format!("dbus-send 调用失败：{err}"))?;
        if !out.success() {
            return Err(format_cmd_failure(&out));
        }
        Ok(())
    }
}

impl MediaPause for LinuxMediaPause {
    fn pause_browser_media(&self) -> MediaPauseReport {
        if !(self.has_session_bus)() {
            return MediaPauseReport::Unavailable {
                reason: "未检测到 D-Bus 会话总线".to_string(),
            };
        }
        let names = match self.list_names() {
            Ok(list) => list,
            Err(reason) => return MediaPauseReport::Unavailable { reason },
        };
        let browser_names: Vec<String> = names
            .into_iter()
            .filter(|name| is_browser_mpris_name(name))
            .collect();
        if browser_names.is_empty() {
            return MediaPauseReport::NoBrowserSession;
        }
        let mut targets = Vec::new();
        let mut failures = Vec::new();
        for name in browser_names {
            let short = short_mpris_name(&name).to_string();
            match self.send_pause(&name) {
                Ok(()) => targets.push(short),
                Err(reason) => failures.push((short, reason)),
            }
        }
        MediaPauseReport::Paused { targets, failures }
    }

    fn is_idempotent(&self) -> bool {
        true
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

fn short_mpris_name(name: &str) -> &str {
    name.strip_prefix(MPRIS_PREFIX).unwrap_or(name)
}

fn format_cmd_failure(out: &CmdOutput) -> String {
    let code = out
        .status
        .map(|c| format!("exit={c}"))
        .unwrap_or_else(|| "被信号终止".to_string());
    let stderr_summary = summarize_text(&out.stderr_lossy(), MAX_ERROR_SUMMARY_CHARS);
    if stderr_summary.is_empty() {
        code
    } else {
        format!("{code}: {stderr_summary}")
    }
}

fn summarize_text(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}

fn extract_quoted(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.to_string())
}
