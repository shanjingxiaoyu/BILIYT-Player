//! `biliyt-runtime`：BiliYTPlayer 共享播放运行时（供 `biliyt-cli` 与 `biliyt-app` 共用）。
//!
//! # 架构定位与依赖方向
//!
//! 播放编排同时依赖三类下层能力：
//! - `biliyt-core`：链接识别、B 站 / YouTube 选流、限流缓存、代理纯规则与 mpv 参数组装；
//! - `biliyt-net`：基于 `reqwest` 的 B 站 API / 限流探测客户端与 `yt-dlp` / `mpv` 子进程封装；
//! - `biliyt-platform`：平台抽象 trait（硬件探测、系统代理、IPC、进程守卫、媒体暂停）、
//!   `.env` 凭据原子读写与剧集切集 / 清退协调器。
//!
//! 若将编排放进 `biliyt-platform`，会把 `reqwest` 等网络栈拖进平台 trait 层；
//! 若放进 `biliyt-cli`，则会造成 `biliyt-app` 反向依赖无头 CLI 入口。
//! 因此独立为 `biliyt-runtime`，保持严格无环的依赖方向：
//!
//! ```text
//! biliyt-core  ←  biliyt-net / biliyt-platform  ←  biliyt-runtime  ←  biliyt-cli / biliyt-app
//! ```
//!
//! 本 crate 绝不引入 GUI 框架（如 `egui` / `eframe`）或宿主特有类型；
//! CLI（一次性阻塞会话、退出码、stdout/stderr 分流）与 App（长会话缓存、非阻塞起播、
//! 剧集监听、历史事件）的差异全部通过配置策略与回调/sink 注入表达。

pub mod config_check;
pub mod config_merge;
pub mod deps;
pub mod env_store;
pub mod playback;
pub mod probe;
pub mod proxy;
