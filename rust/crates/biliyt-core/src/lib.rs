//! BiliYTPlayer core 纯逻辑层（零 OS / 网络 / GUI 依赖）。
//!
//! 阶段 1A：迁入旧 core 6 个直接复用模块与 B 站选流：
//! - [`api`]：B 站 API 响应解析（nav/view/season/media/playurl/剧集列表）
//! - [`episode`]：切集状态机（代次 gen 防串集）
//! - [`link`]：剪贴板文本链接识别（BV / YouTube / EP / SS / MD + 分 P）、去重队列与 `biliyt://` 协议解析
//! - [`pick`]：B 站 DASH 选流（码率优先、编码权重决胜、杜比/FLAC 音频优先级）
//! - [`proxy`]：代理 URL 分类与 mpv/yt-dlp 分发
//! - [`qr`]：扫码登录状态机（网络抽 trait）
//! - [`wbi`]：B 站 WBI 动态签名（mixin key / enc_wbi）
//! - [`mpv`]：mpv B 站启动参数与 IPC 切流命令拼装（YouTube 分支留待 T05）
//! - [`throttle`]：YouTube 限流判定占位（留待 T05 补齐）

pub mod api;
pub mod episode;
pub mod link;
pub mod mpv;
pub mod pick;
pub mod proxy;
pub mod qr;
pub mod throttle;
pub mod wbi;
