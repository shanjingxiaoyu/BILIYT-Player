//! 版本号、应用名与窗口标题的唯一来源（对照 `legacy/version.py` 与红线 16）。
//!
//! 窗口标题、GUI 标题标签、单实例标识与托盘提示一律引用本模块常量，
//! 禁止在其他源码里硬编码标题字符串。

/// 从 `Cargo.toml` 继承的唯一版本号。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 应用中文名称。
pub const APP_NAME: &str = "剪贴板直连播放器";

/// 主窗口标题（格式对齐 legacy：`剪贴板直连播放器 v{VERSION} — B站 / YouTube`）。
pub const WINDOW_TITLE: &str = concat!(
    "剪贴板直连播放器 v",
    env!("CARGO_PKG_VERSION"),
    " — B站 / YouTube"
);

/// 扫码登录模态窗标题。
pub const QR_WINDOW_TITLE: &str = "B 站扫码登录";

/// 单实例标识（与窗口标题保持同一常量，红线 16）。
pub const SINGLE_INSTANCE_ID: &str = WINDOW_TITLE;

/// 托盘悬停提示（与窗口标题保持同一常量）。
pub const TRAY_TOOLTIP: &str = WINDOW_TITLE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_title_contains_version_and_matches_legacy_format() {
        assert!(!VERSION.is_empty());
        assert!(WINDOW_TITLE.contains(VERSION));
        assert!(WINDOW_TITLE.contains(APP_NAME));
        assert_eq!(
            WINDOW_TITLE,
            format!("{APP_NAME} v{VERSION} — B站 / YouTube")
        );
    }

    #[test]
    fn identifiers_share_window_title() {
        assert_eq!(SINGLE_INSTANCE_ID, WINDOW_TITLE);
        assert_eq!(TRAY_TOOLTIP, WINDOW_TITLE);
    }
}
