//! 纯应用状态机（零 egui 依赖，无需开窗即可完整测试）。
//!
//! 职责：
//! - 有上限的日志队列与播放历史队列（时间字符串由调用方注入，不引入 chrono）；
//! - 剪贴板监听状态与按钮禁用态规则；
//! - 复用 `biliyt_core::link` 的去重与入队规则；
//! - 退出标志（红线 13：关闭主程序绝不杀 mpv）。

use std::collections::VecDeque;

use biliyt_core::link::{match_link, LinkDeduper, MatchedLink};
use jiff::Zoned;

/// 日志区最大保留行数（超出后丢弃最旧）。
pub const MAX_LOG_LINES: usize = 500;

/// 播放历史区最大保留条数（超出后丢弃最旧）。
pub const MAX_HISTORY_ENTRIES: usize = 200;

/// 对齐 legacy `App.refresh_monitor` 的刷新提示文案。
pub const REFRESH_LOG_MESSAGE: &str = "[*] 已刷新监听：历史记录已清空，剪贴板上的链接可重新识别。";

/// 单条日志记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// 形如 `HH:MM:SS` 的时间串。
    pub time: String,
    pub message: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        format!("[{}] {}", self.time, self.message)
    }
}

/// 单条播放历史记录（字段对齐 legacy `_add_history`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// 形如 `HH:MM` 的时间串。
    pub time: String,
    pub platform: String,
    pub vid: String,
    pub title: String,
    pub quality: String,
    pub audio: String,
}

impl HistoryEntry {
    /// 对齐 legacy 显示格式：`[{HH:MM}] {platform} {vid}  {title}  |  {quality}  {audio}`。
    pub fn format_line(&self) -> String {
        format!(
            "[{}] {} {}  {}  |  {}  {}",
            self.time, self.platform, self.vid, self.title, self.quality, self.audio
        )
    }
}

/// 后台或全局剪贴板读取不可用时，GUI 层统一给出的手动替代引导（单一来源）。
pub const CLIPBOARD_UNSUPPORTED_GUIDANCE: &str =
    "请在窗口内按 Ctrl+V 粘贴链接，或使用 biliyt:// 一键唤起。";

/// 将原因说明与 [`CLIPBOARD_UNSUPPORTED_GUIDANCE`] 拼接为无重复引导、无双句号的完整提示。
pub fn format_clipboard_unsupported(prefix: &str, reason: &str) -> String {
    let reason = reason.trim_end_matches(['。', '.']);
    format!("{prefix}{reason}。{CLIPBOARD_UNSUPPORTED_GUIDANCE}")
}

/// 剪贴板后台监听状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorStatus {
    NotStarted,
    Listening,
    /// 当前会话不支持后台监听（如 Wayland），必须向用户如实说明原因并给出手动替代引导。
    UnsupportedBackground {
        reason: String,
    },
    /// 监听或初始化失败。
    Failed {
        reason: String,
    },
}

impl MonitorStatus {
    /// 状态栏展示的一句话文案。
    pub fn status_bar_text(&self) -> String {
        match self {
            MonitorStatus::NotStarted => "状态：尚未启动监听".to_string(),
            MonitorStatus::Listening => {
                "状态：正在监听剪贴板 — 复制 B 站 / YouTube 链接即可播放".to_string()
            }
            MonitorStatus::UnsupportedBackground { reason } => {
                format_clipboard_unsupported("不支持后台监听：", reason)
            }
            MonitorStatus::Failed { reason } => format!("监听不可用：{reason}"),
        }
    }

    /// 按钮「刷新监听」是否可用（初始化/监听失败时禁用，对齐 legacy）。
    pub fn is_refresh_enabled(&self) -> bool {
        matches!(
            self,
            MonitorStatus::Listening | MonitorStatus::UnsupportedBackground { .. }
        )
    }
}

/// 使用 `jiff` 获取本地时区当前时间的 `(HH:MM:SS, HH:MM)`。
///
/// 选用 `jiff`（而非旧版 `time`）是因为 `jiff` 在多线程 Unix 进程下读取系统时区
/// 与 `/etc/localtime` 是安全无数据竞争的，不会触发 `localtime_r`/`TZ` 竞态限制。
pub fn current_local_hms_hm() -> (String, String) {
    format_zoned_hms_hm(&Zoned::now())
}

/// 纯函数：将 `jiff::Zoned` 格式化为本地 `(HH:MM:SS, HH:MM)`。
pub fn format_zoned_hms_hm(zoned: &Zoned) -> (String, String) {
    format_hms_hm(
        zoned.hour().unsigned_abs(),
        zoned.minute().unsigned_abs(),
        zoned.second().unsigned_abs(),
    )
}

/// 纯函数：将时分秒格式化为 `(HH:MM:SS, HH:MM)`。
pub fn format_hms_hm(hour: u8, minute: u8, second: u8) -> (String, String) {
    (
        format!("{hour:02}:{minute:02}:{second:02}"),
        format!("{hour:02}:{minute:02}"),
    )
}

/// 应用核心纯状态机（无任何 UI 依赖）。
#[derive(Debug, Clone)]
pub struct AppState {
    logs: VecDeque<LogEntry>,
    history: VecDeque<HistoryEntry>,
    max_logs: usize,
    max_history: usize,
    monitor_status: MonitorStatus,
    deduper: LinkDeduper,
    exit_requested: bool,
    logged_in: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(MAX_LOG_LINES, MAX_HISTORY_ENTRIES)
    }
}

impl AppState {
    pub fn new(max_logs: usize, max_history: usize) -> Self {
        Self {
            logs: VecDeque::new(),
            history: VecDeque::new(),
            max_logs: max_logs.max(1),
            max_history: max_history.max(1),
            monitor_status: MonitorStatus::NotStarted,
            deduper: LinkDeduper::new(),
            exit_requested: false,
            logged_in: false,
        }
    }

    /// 追加一条带时间戳的日志，超出上限时丢弃最旧记录。
    pub fn push_log(&mut self, time_hms: impl Into<String>, message: impl Into<String>) {
        if self.logs.len() >= self.max_logs {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry {
            time: time_hms.into(),
            message: message.into(),
        });
    }

    /// 追加一条播放历史，超出上限时丢弃最旧记录。
    pub fn push_history(&mut self, entry: HistoryEntry) {
        if self.history.len() >= self.max_history {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }

    pub fn logs(&self) -> &VecDeque<LogEntry> {
        &self.logs
    }

    pub fn history(&self) -> &VecDeque<HistoryEntry> {
        &self.history
    }

    pub fn monitor_status(&self) -> &MonitorStatus {
        &self.monitor_status
    }

    pub fn set_monitor_status(&mut self, status: MonitorStatus) {
        self.monitor_status = status;
    }

    pub fn is_refresh_enabled(&self) -> bool {
        self.monitor_status.is_refresh_enabled()
    }

    pub fn is_logged_in(&self) -> bool {
        self.logged_in
    }

    pub fn set_logged_in(&mut self, logged_in: bool) {
        self.logged_in = logged_in;
    }

    /// 清空去重队列并记录与 legacy 一致的提示日志。
    pub fn refresh_monitor(&mut self, time_hms: impl Into<String>) {
        self.deduper.refresh();
        self.push_log(time_hms, REFRESH_LOG_MESSAGE);
    }

    /// 后台剪贴板监听入队：严格走 `LinkDeduper` 去重，防止轮询重复起播。
    pub fn enqueue_from_clipboard(&mut self, text: &str) -> Option<MatchedLink> {
        self.deduper.enqueue(text)
    }

    /// 用户手动触发剪贴板播放（「刷新监听」或窗口内粘贴）：绕过去重立即返回匹配结果，
    /// 同时将链接键记入 `deduper`，防止后台监听随即重复起播一次。
    pub fn enqueue_manual_clipboard(&mut self, text: &str) -> Option<MatchedLink> {
        let matched = match_link(text)?;
        let _ = self.deduper.enqueue(text);
        Some(matched)
    }

    /// `biliyt://` 冷启动或热唤起链接：
    /// 属于用户显式点击发起，绕过去重直接入队，同时写入 `deduper` 避免与剪贴板重复起播
    /// （冷启动时 `deduper` 为空，行为与 legacy `start_monitor` 一致）。
    pub fn enqueue_protocol_url(&mut self, url: &str) -> Option<MatchedLink> {
        let matched = match_link(url)?;
        let _ = self.deduper.enqueue(url);
        Some(matched)
    }

    /// 请求退出主程序（红线 13：仅标记退出以停止自身监听句柄，绝不杀 mpv）。
    pub fn request_exit(&mut self) {
        self.exit_requested = true;
    }

    pub fn is_exit_requested(&self) -> bool {
        self.exit_requested
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliyt_core::link::LinkKind;

    #[test]
    fn log_queue_is_bounded_and_drops_oldest() {
        let mut st = AppState::new(3, 2);
        st.push_log("00:00:01", "a");
        st.push_log("00:00:02", "b");
        st.push_log("00:00:03", "c");
        st.push_log("00:00:04", "d");
        let lines: Vec<String> = st.logs().iter().map(LogEntry::format_line).collect();
        assert_eq!(lines, vec!["[00:00:02] b", "[00:00:03] c", "[00:00:04] d"]);
    }

    #[test]
    fn history_format_matches_legacy_and_is_bounded() {
        let mut st = AppState::new(10, 2);
        for (i, title) in ["第一集", "第二集", "第三集"].iter().enumerate() {
            st.push_history(HistoryEntry {
                time: format!("12:0{i}"),
                platform: "B站".to_string(),
                vid: format!("BV1xx411c7m{i}"),
                title: (*title).to_string(),
                quality: "4K HDR".to_string(),
                audio: "杜比全景声".to_string(),
            });
        }
        assert_eq!(st.history().len(), 2);
        assert_eq!(
            st.history()[0].format_line(),
            "[12:01] B站 BV1xx411c7m1  第二集  |  4K HDR  杜比全景声"
        );
        assert_eq!(
            st.history()[1].format_line(),
            "[12:02] B站 BV1xx411c7m2  第三集  |  4K HDR  杜比全景声"
        );
    }

    #[test]
    fn monitor_status_text_and_refresh_button_rules() {
        let ns = MonitorStatus::NotStarted;
        assert!(!ns.is_refresh_enabled());

        let ls = MonitorStatus::Listening;
        assert!(ls.is_refresh_enabled());
        assert!(ls.status_bar_text().contains("正在监听剪贴板"));

        let wl = MonitorStatus::UnsupportedBackground {
            reason: "当前 Wayland 桌面环境基于安全限制未开放后台剪贴板协议，无法后台监听或全局读取剪贴板".to_string(),
        };
        assert!(wl.is_refresh_enabled());
        let text = wl.status_bar_text();
        assert!(text.contains("Wayland"));
        assert!(text.contains("Ctrl+V"));
        assert_eq!(text.matches("biliyt://").count(), 1);
        assert!(!text.contains("。。"));
        assert!(!text.contains("从剪贴板播放"));

        let wl_dot = MonitorStatus::UnsupportedBackground {
            reason: "Wayland 会话禁止全局读取剪贴板。".to_string(),
        };
        assert!(!wl_dot.status_bar_text().contains("。。"));

        let manual_err = format_clipboard_unsupported("读取剪贴板失败：", "无 data-control");
        assert_eq!(
            manual_err,
            "读取剪贴板失败：无 data-control。请在窗口内按 Ctrl+V 粘贴链接，或使用 biliyt:// 一键唤起。"
        );

        let failed = MonitorStatus::Failed {
            reason: "后端未接入".to_string(),
        };
        assert!(!failed.is_refresh_enabled());
        assert!(failed.status_bar_text().contains("后端未接入"));
    }

    #[test]
    fn dedup_refresh_manual_and_protocol_semantics() {
        let mut st = AppState::default();
        let url = "https://www.bilibili.com/video/BV1xx411c7mD";

        // 后台监听去重
        let first = st.enqueue_from_clipboard(url).unwrap();
        assert_eq!(first.kind, LinkKind::Bili);
        assert!(st.enqueue_from_clipboard(url).is_none());

        // 手动播放绕过去重
        assert!(st.enqueue_manual_clipboard(url).is_some());

        // 刷新监听清空去重并记 legacy 文案
        st.refresh_monitor("12:34:56");
        assert!(st.logs().back().unwrap().message.contains("已刷新监听"));
        assert!(st.enqueue_from_clipboard(url).is_some());

        // 协议唤起绕过去重且记入去重表防后台重复起播
        let yt = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        assert!(st.enqueue_protocol_url(yt).is_some());
        assert!(st.enqueue_from_clipboard(yt).is_none());
        assert!(st.enqueue_protocol_url(yt).is_some());
    }

    #[test]
    fn format_local_zoned_hms_hm_respects_timezone_offset() {
        use jiff::tz::{Offset, TimeZone};
        use jiff::Timestamp;

        // 2026-01-01 00:05:09 UTC == 2026-01-01 08:05:09 +08:00
        let ts = Timestamp::from_second(1_767_225_909).unwrap();
        let shanghai = TimeZone::fixed(Offset::from_seconds(8 * 3600).unwrap());
        let zoned = ts.to_zoned(shanghai);
        let (hms, hm) = format_zoned_hms_hm(&zoned);
        assert_eq!(hms, "08:05:09");
        assert_eq!(hm, "08:05");

        let (hms2, hm2) = format_hms_hm(23, 59, 1);
        assert_eq!(hms2, "23:59:01");
        assert_eq!(hm2, "23:59");
    }

    #[test]
    fn exit_request_only_sets_flag() {
        let mut st = AppState::default();
        assert!(!st.is_exit_requested());
        st.request_exit();
        assert!(st.is_exit_requested());
    }
}
