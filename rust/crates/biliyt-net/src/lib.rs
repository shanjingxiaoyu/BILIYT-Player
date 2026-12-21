//! `biliyt-net`：BiliYTPlayer 网络与子进程交互层（同步阻塞模型 + 最小线程排空）。
//!
//! 模块职责：
//! - [`bili`]：B 站 API 客户端（显式 `.no_proxy()` + `rustls` 直连，绕过系统代理探测延迟）
//! - [`qr`]：B 站扫码登录 [`biliyt_core::qr::QrTransport`] 实现
//! - [`yt_probe`]：YouTube CDN 中段 Range 限流探测客户端（proxy / 直连显式可配）
//! - [`ytdlp`]：`yt-dlp -J` 子进程运行器（可执行路径可注入、超时控制、bot-check 检测）
//! - [`mpv_proc`]：mpv 子进程启动与 stdout/stderr 合并排空（禁用 `--log-file`，复用 core 报错过滤）

pub mod bili;
mod http_util;
pub mod mpv_proc;
pub mod qr;
pub mod yt_probe;
pub mod ytdlp;

pub use bili::{BiliClient, BiliClientConfig, BiliNetError};
pub use mpv_proc::{MpvExit, MpvProcess, MpvSpawnError};
pub use qr::{BiliQrConfig, BiliQrTransport};
pub use yt_probe::{YtProbeClient, YtProbeConfig, YtProbeError};
pub use ytdlp::{
    discover_ytdlp_executable, discover_ytdlp_in, CancelToken, YtdlpConfig, YtdlpError, YtdlpRunner,
};
