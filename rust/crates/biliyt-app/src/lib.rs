//! `biliyt-app`：BiliYTPlayer egui 桌面 GUI 壳。
//!
//! 职责边界：
//! - 纯逻辑模块（[`version`]、[`dev_log`]、[`state`]、[`tray_hook`]、[`engine`]、[`platform_bundle`]）
//!   均不依赖窗口即可测试；
//! - [`fonts`] 运行时加载系统中文字体，不静态编入大字体；
//! - [`qr_dialog`] 提供二维码矩阵绘制、后台线程状态机与模态窗；
//! - [`app`] 组装 480×420 主窗口，退出时只停自身监听句柄，绝不杀 mpv；
//! - [`playback`] 实现真实播放引擎（基于共享运行时 `biliyt-runtime` 的 GUI 事件适配层）。

pub mod app;
pub mod dev_log;
pub mod engine;
pub mod fonts;
pub mod platform_bundle;
pub mod playback;
pub mod qr_dialog;
pub mod state;
pub mod tray;
pub mod tray_hook;
pub mod version;
