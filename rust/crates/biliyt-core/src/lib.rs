//! BiliYTPlayer core 纯逻辑层（零 OS / 网络 / GUI 依赖）。
//!
//! 阶段 1A + 1B 完整纯逻辑模块：
//! - [`api`]：B 站 API 响应解析（nav/view/season/media/playurl/剧集列表）
//! - [`episode`]：切集状态机（代次 gen 防串集）
//! - [`link`]：剪贴板文本链接识别（BV / YouTube / EP / SS / MD + 分 P）、去重队列与 `biliyt://` 协议解析
//! - [`pick`]：B 站 DASH 选流（码率优先、编码权重决胜、杜比/FLAC 音频优先级）
//! - [`proxy`]：代理 URL 分类与 mpv/yt-dlp 分发
//! - [`qr`]：扫码登录状态机（网络抽 trait）
//! - [`wbi`]：B 站 WBI 动态签名（mixin key / enc_wbi）
//! - [`yt`]：YouTube GPU 硬解分类、设备画像、7 元组视频/原声非 DRC 音频选流、字幕提取与动态 `--ytdl-format`
//! - [`throttle`]：YouTube CDN 限流判定（仅 403 限流、仅 2xx 缓存、<4MB/缺大小/416/5xx/0 不缓存）与 TTL 缓存
//! - [`mpv`]：mpv 3 模式启动参数（B 站直链 / YT 直链头清洗 / YT 回退）、IPC 切流命令与早期报错行过滤

pub mod api;
pub mod episode;
pub mod link;
pub mod mpv;
pub mod pick;
pub mod proxy;
pub mod qr;
pub mod throttle;
pub mod wbi;
pub mod yt;
