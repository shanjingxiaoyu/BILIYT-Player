//! 共享播放编排运行时：统一 B 站（BV/EP/SS/MD）与 YouTube 完整播放流程。
//!
//! 架构约定：
//! - 仅依赖 `biliyt-core`、`biliyt-net`、`biliyt-platform`（绝不引入 GUI 或宿主类型）；
//! - 会话级持有 `ThrottleCache`、`BiliClient`、WBI keys 缓存、已合并运行时配置与 `EpisodeController`；
//! - 宿主差异（一次性阻塞退出码 vs 长会话非阻塞事件、文案前缀/输出通道、是否允许空 SESSDATA、
//!   是否启用剧集监听）全部通过 [`SessionConfig`] 策略与 [`PlaybackSink`] 注入表达。
//!
//! 硬红线（抽取后全线保持）：
//! - 绝不生成 `--cookies-file`，绝不打印/回显 `SESSDATA` 明文；
//! - 代理 URL 脱敏后才进入日志事件；
//! - `LaunchMode::Blocking` 强制 `MpvLaunch.log_file = None`；`LaunchMode::NonBlocking`
//!   仅由宿主注入回调决定（Release 返回 `None`）；
//! - YouTube 限流缓存顺序：先查缓存 → 命中限流首发 android 且回退 `force_android` →
//!   命中不限流跳过探测 → 未命中才执行中段 Range 探测；正常路径 `yt-dlp` 只调用一次；
//! - 播新视频 / MD / YouTube 前清空旧剧集上下文；切集代次锁由 `EpisodeController` 持有；
//! - `Drop` 仅停止 IPC 监听线程，绝不杀正在播放的 mpv。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biliyt_core::api::pick_streams_from_result;
use biliyt_core::episode::Episode;
use biliyt_core::link::{LinkKind, MatchedLink};
use biliyt_core::mpv::{redact_proxy_url, MpvLaunch, MpvMode};
use biliyt_core::throttle::{plan_probe_range_from_fmt, ProxyKey, ThrottleCache};
use biliyt_core::yt::{build_ytdl_format, pick_yt_streams, YtPickResult};
use biliyt_net::{
    BiliClient, BiliClientConfig, BiliNetError, CancelToken, MpvProcess, YtProbeClient,
    YtProbeConfig, YtdlpConfig, YtdlpError, YtdlpRunner,
};
use biliyt_platform::{
    evict_previous_mpv, format_evict_warning, format_pipe_ready_warning, wait_pipe_ready, Clock,
    CoordinatorTimeouts, EpisodeController, EpisodeSnapshot, HardwareProbe, HardwareProbeReport,
    MediaPause, MpvIpc, ProcessGuard, ResolvedEpisodeStream, Sessdata, SwitchOutcome, SystemClock,
    SystemProxy, WorkerHandle,
};

use crate::config_merge::prepare_runtime_config_dir;
use crate::deps::platform_mpv_conf_name;
use crate::env_store::{
    discover_mpv_executable, resolve_config_dir, resolve_ipc_path, resolve_lua_script_for_config,
    resolve_mpv_source_config_dir_with, resolve_ytdlp_executable, validate_loopback_base_url,
};
use crate::probe::{apply_max_height_override, resolve_device_probe};
use crate::proxy::{can_connect_tcp, resolve_playback_proxy};

const ANDROID_CLIENT_ARGS: [&str; 2] = ["--extractor-args", "youtube:player_client=android"];

/// mpv spawn 成功后幂等暂停后端的默认延迟补发间隔。
pub const DEFAULT_MEDIA_REPAUSE_DELAY: Duration = Duration::from_secs(1);
/// 补发睡眠切片长度（退出时可尽快响应取消信号）。
const REPAUSE_SLEEP_SLICE: Duration = Duration::from_millis(50);

/// 共享的「油猴脚本已同步暂停页面」只升不降标志。
///
/// 供播放队列请求合并使用：剪贴板兜底请求（false）先入队时，后到的协议请求（true）
/// 在被合并的同时调用 [`PagePausedFlag::mark_paused`] 把同一条在途请求的标志升为真。
#[derive(Debug, Clone, Default)]
pub struct PagePausedFlag(Arc<AtomicBool>);

impl PagePausedFlag {
    pub fn new(initial: bool) -> Self {
        Self(Arc::new(AtomicBool::new(initial)))
    }

    /// 置为真（只升不降）。
    pub fn mark_paused(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Linux 上把系统装的 `mpv-mpris` 插件显式挂到这次 mpv 启动上，好让媒体键、
/// GNOME/KDE 的媒体控件和 `playerctl` 能控它。
///
/// 非 Linux 是空操作，Windows 的命令行一个字不变。没装插件也什么都不做，
/// 不记日志——它是可选增强，每次起播刷一句「没装」纯属噪音，安装提示放在
/// `install.sh` 和 README 里。暂停浏览器的那条线（包括 mpv spawn 后的延迟补发）
/// 不用担心会暂停到自己：`is_browser_mpris_name` 只认浏览器名字，
/// `org.mpris.MediaPlayer2.mpv` 明确被排除（`linux_backend.rs` 有单测钉着）。
#[cfg(target_os = "linux")]
fn attach_mpris_plugin(launch: &mut MpvLaunch) {
    if let Some(path) = biliyt_platform::linux::discover_mpris_plugin() {
        let path = path.to_string_lossy().into_owned();
        if !launch.extra_scripts.contains(&path) {
            launch.extra_scripts.push(path);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn attach_mpris_plugin(_launch: &mut MpvLaunch) {}

/// 可注入的环境变量读取函数类型（供测试隔离宿主环境）。
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// 可选 mpv 日志文件路径供应函数（仅非阻塞宿主使用，Release 须返回 `None`）。
pub type MpvLogFileProvider = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// mpv 启动模式：CLI 为阻塞等待并透传退出码，GUI 为清退旧实例 + 非阻塞起播 + 后台监控。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    Blocking,
    NonBlocking,
}

/// 播放历史记录（不含本地时间戳，由宿主按需补全展示时间）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackHistoryRecord {
    pub platform: String,
    pub vid: String,
    pub title: String,
    pub quality: String,
    pub audio: String,
}

/// 已准备好的运行时 mpv 配置目录与脚本路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRuntimeConfig {
    pub dir: PathBuf,
    pub lua_script: Option<String>,
}

/// 同步播放流程事件（由宿主 [`PlaybackSink`] 决定格式化文案与输出通道）。
#[derive(Debug, Clone, PartialEq)]
pub enum PlaybackEvent {
    MissingMpv,
    ConfigPrepareFailed(String),
    ConfigPrepared {
        dir: PathBuf,
        used_existing_mpv_conf: bool,
        platform_conf_name: &'static str,
    },
    EmptySessdata {
        will_continue: bool,
    },
    InvalidApiBase(String),
    BiliClientError(String),
    BiliAuthError(String),
    BiliNetworkError(String),
    BiliError(String),
    BiliResolved {
        title: String,
        bvid: String,
        cid: i64,
    },
    MediaNoEpisodes,
    EpisodesUnsupportedByHost,
    EpisodesLoaded {
        count: usize,
        current_one_based: usize,
    },
    EpisodesFetchFailed(String),
    MissingIpcForEpisodes,
    BiliMissingVideoUrl,
    BiliStreamsPicked {
        vdesc: String,
        adesc: String,
    },
    MissingYtdlp,
    HardwareProbeFailed(String),
    DisplayProbeFallback {
        display_source: String,
    },
    DeviceProfileReady {
        summary: String,
    },
    ProxyWarning(String),
    ProxyResolved {
        mpv_proxy_redacted: Option<String>,
        ytdlp_proxy_redacted: Option<String>,
        has_any_proxy: bool,
    },
    YtUsingCachedAndroid,
    YtFetchingInfo,
    YtBotCheckFallback {
        message: String,
    },
    YtFetchFailedFallback {
        error: String,
    },
    YtPickFallback {
        reason: String,
    },
    YtThrottledSwitchingAndroid {
        status: u16,
    },
    YtAndroidPickFallback {
        reason: String,
    },
    YtAndroidFetchFailedFallback {
        error: String,
    },
    YtProbeDone {
        status: u16,
    },
    YtStreamsPicked {
        vdesc: String,
        adesc: String,
        sub_count: usize,
    },
    History(PlaybackHistoryRecord),
    EvictWarning(String),
    MissingEvictBackend,
    MpvSpawnFailed(String),
    MpvStarted {
        pid: u32,
    },
    PipeReadyWarning(String),
    MpvEarlyExit {
        code_str: String,
        elapsed_secs: f64,
        summary: String,
    },
    MpvWaitFailed(String),
    Cancelled,
    MediaPauseLog(String),
}

/// 后台线程（mpv 监控线程 / IPC 切集监听线程 / 媒体暂停补发线程）回投的异步事件。
#[derive(Debug, Clone, PartialEq)]
pub enum AsyncPlaybackEvent {
    IpcLog(String),
    MediaPauseLog(String),
    MpvEarlyExit {
        code_str: String,
        elapsed_secs: f64,
        summary: String,
    },
    MpvWaitFailed(String),
    History(PlaybackHistoryRecord),
}

/// 播 B 站前宿主按需加载 `SESSDATA` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessdataLoadOutcome {
    /// 继续沿用会话内已有凭据（GUI 默认）。
    UseExisting,
    /// 使用本次加载到的新凭据覆盖会话凭据（CLI 每次 `play` 读 `.env`）。
    Loaded(Sessdata),
    /// 加载失败，宿主已输出错误并要求中止本次播放。
    Abort,
}

/// 宿主事件接收与钩子接口。
pub trait PlaybackSink {
    /// 接收同步播放流程事件。
    fn on_event(&mut self, event: PlaybackEvent);

    /// 可选：在播放 B 站视频前按需加载登录态。
    fn load_sessdata_for_bili(&mut self) -> SessdataLoadOutcome {
        SessdataLoadOutcome::UseExisting
    }

    /// 可选：提供给后台线程（mpv 监控与 IPC 切集监听）使用的异步事件发射器。
    fn async_emitter(&self) -> Option<Arc<dyn Fn(AsyncPlaybackEvent) + Send + Sync>> {
        None
    }
}

/// 共享播放会话配置（仅认平台 trait 对象、路径覆盖与策略字段）。
pub struct SessionConfig {
    pub system_proxy: Option<Arc<dyn SystemProxy>>,
    pub hardware: Option<Arc<dyn HardwareProbe>>,
    pub process_guard: Option<Arc<dyn ProcessGuard>>,
    pub mpv_ipc: Option<Arc<dyn MpvIpc>>,
    pub media_pause: Option<Arc<dyn MediaPause>>,
    pub bili_api_base: Option<String>,
    pub bili_api_base_label: &'static str,
    pub mpv_path: Option<PathBuf>,
    pub ytdlp_path: Option<PathBuf>,
    pub source_config_dir: Option<PathBuf>,
    pub runtime_config_dir_override: Option<PathBuf>,
    pub ipc_path: Option<String>,
    pub lua_script: Option<PathBuf>,
    pub proxy_override: Option<String>,
    pub no_proxy: bool,
    pub max_height: Option<u32>,
    pub launch_mode: LaunchMode,
    pub allow_empty_sessdata: bool,
    pub enable_episodes: bool,
    pub mpv_log_file: Option<MpvLogFileProvider>,
    pub clock: Arc<dyn Clock>,
    pub timeouts: CoordinatorTimeouts,
    pub now_secs: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub yt_probe_timeout: Duration,
    pub force_probe_fallback: bool,
    pub initial_sessdata: Sessdata,
    pub get_env: EnvLookup,
    pub probe_override: Option<HardwareProbeReport>,
    /// 协作式取消令牌（GUI 退出时中止 yt-dlp 进程树、跳过回退起播与补发暂停；CLI 不传）。
    pub cancel_token: Option<CancelToken>,
    /// 幂等暂停后端在 mpv spawn 后延迟补发的等待时长（默认 1 秒，测试可调小）。
    pub media_repause_delay: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            system_proxy: None,
            hardware: None,
            process_guard: None,
            mpv_ipc: None,
            media_pause: None,
            bili_api_base: None,
            bili_api_base_label: "BILIYT_API_BASE",
            mpv_path: None,
            ytdlp_path: None,
            source_config_dir: None,
            runtime_config_dir_override: None,
            ipc_path: None,
            lua_script: None,
            proxy_override: None,
            no_proxy: false,
            max_height: None,
            launch_mode: LaunchMode::Blocking,
            allow_empty_sessdata: true,
            enable_episodes: false,
            mpv_log_file: None,
            clock: Arc::new(SystemClock::new()),
            timeouts: CoordinatorTimeouts::default(),
            now_secs: Arc::new(system_now_secs),
            yt_probe_timeout: Duration::from_secs(15),
            force_probe_fallback: false,
            initial_sessdata: Sessdata::empty(),
            get_env: Arc::new(|k| std::env::var(k).ok()),
            probe_override: None,
            cancel_token: None,
            media_repause_delay: DEFAULT_MEDIA_REPAUSE_DELAY,
        }
    }
}

/// 使用 `BiliClient::init_session` 校验登录态 `SESSDATA`（供扫码登录后验证复用）。
pub fn verify_bili_sessdata(sessdata: &Sessdata, api_base: Option<&str>) -> Result<(), String> {
    if sessdata.is_empty() {
        return Err("SESSDATA 为空".to_string());
    }
    let mut cfg = BiliClientConfig::default();
    if let Some(base) = api_base.filter(|s| !s.trim().is_empty()) {
        cfg.base_url = validate_loopback_base_url(base, "BILIYT_API_BASE")?;
    }
    let client = BiliClient::new(cfg).map_err(|e| e.to_string())?;
    client
        .init_session(sessdata.expose())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[derive(Clone)]
struct EpisodeCtx {
    client: Arc<BiliClient>,
    sessdata: Sessdata,
    img_key: Option<String>,
    sub_key: Option<String>,
    pgc: bool,
}

struct PendingEpisodes {
    episodes: Vec<Episode>,
    index: usize,
    ctx: EpisodeCtx,
}

struct TrackedMpv {
    pid: u32,
    /// 下一次起播主动清退前先置 `true`，避免旧监控线程把主动清退误报成异常早期退出。
    evicted: Arc<AtomicBool>,
}

enum EpSource {
    Bili(String),
    Season { is_ep: bool, id: i64 },
}

/// 共享播放会话（CLI 一次性使用，App 长生命周期复用缓存与剧集协调器）。
pub struct PlaybackSession {
    config: SessionConfig,
    throttle_cache: ThrottleCache,
    bili_client: Option<Arc<BiliClient>>,
    sessdata: Sessdata,
    wbi_keys: Option<(String, String)>,
    prepared_config: Option<PreparedRuntimeConfig>,
    current_mpv: Option<TrackedMpv>,
    missing_evict_backend_logged: bool,
    missing_ipc_episode_logged: bool,
    episode_controller: Option<Arc<EpisodeController<EpisodeCtx>>>,
    ipc_monitor_handle: Option<WorkerHandle>,
    session_dropped: Arc<AtomicBool>,
    repause_handles: Vec<thread::JoinHandle<()>>,
}

impl PlaybackSession {
    pub fn new(config: SessionConfig) -> Self {
        let initial_sessdata = config.initial_sessdata.clone();
        Self {
            config,
            throttle_cache: ThrottleCache::new(),
            bili_client: None,
            sessdata: initial_sessdata,
            wbi_keys: None,
            prepared_config: None,
            current_mpv: None,
            missing_evict_backend_logged: false,
            missing_ipc_episode_logged: false,
            episode_controller: None,
            ipc_monitor_handle: None,
            session_dropped: Arc::new(AtomicBool::new(false)),
            repause_handles: Vec::new(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.config
            .cancel_token
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }

    /// 读取当前剧集协调器快照（未启用剧集或无 `mpv_ipc` 后端时返回 `None`）。
    pub fn episode_snapshot(&self) -> Option<EpisodeSnapshot> {
        self.episode_controller.as_ref().map(|c| c.snapshot())
    }

    /// 查看当前会话是否已缓存 WBI keys。
    pub fn has_cached_wbi_keys(&self) -> bool {
        self.wbi_keys.is_some()
    }

    /// 访问会话内的限流缓存（供 CLI `play_youtube_with_cache` 注入/复用外部缓存）。
    pub fn throttle_cache_mut(&mut self) -> &mut ThrottleCache {
        &mut self.throttle_cache
    }

    /// 热更新 `SESSDATA`：作废已缓存的 WBI keys，并同步刷新切集上下文。
    pub fn update_sessdata(&mut self, sessdata: &Sessdata) {
        self.sessdata = sessdata.clone();
        self.wbi_keys = None;
        if let Some(ctrl) = self.episode_controller.as_ref() {
            ctrl.update_ctx(|ctx| {
                ctx.sessdata = sessdata.clone();
                ctx.img_key = None;
                ctx.sub_key = None;
            });
        }
    }

    /// 清空当前剧集上下文（播新视频 / MD / YouTube 前必调，红线 20）。
    fn clear_episodes(&self) {
        if let Some(ctrl) = self.episode_controller.as_ref() {
            ctrl.clear_episodes();
        }
    }

    /// 按需创建 `EpisodeController` 并**只启动一次** IPC 事件监听线程（非幂等契约）。
    fn ensure_episode_controller(&mut self, sink: &dyn PlaybackSink) {
        if !self.config.enable_episodes || self.episode_controller.is_some() {
            return;
        }
        let Some(ipc) = self.config.mpv_ipc.clone() else {
            return;
        };

        let resolver = |ep: &Episode, ctx_opt: Option<&EpisodeCtx>| {
            let Some(ctx) = ctx_opt else {
                return Err("缺少剧集播放上下文".to_string());
            };
            let sd = ctx.sessdata.expose();
            let playurl_json = if ctx.pgc {
                ctx.client.get_playurl_pgc(sd, &ep.bvid, ep.cid)
            } else {
                let (img_key, sub_key) = match (&ctx.img_key, &ctx.sub_key) {
                    (Some(i), Some(s)) => (i.clone(), s.clone()),
                    _ => ctx.client.init_session(sd).map_err(|e| e.to_string())?,
                };
                ctx.client
                    .get_playurl(sd, &ep.bvid, ep.cid, &img_key, &sub_key)
            }
            .map_err(|e| e.to_string())?;

            let picked = pick_streams_from_result(&playurl_json).map_err(|e| e.to_string())?;
            let Some(video_url) = picked.video_url.filter(|s| !s.is_empty()) else {
                return Err("选流结果缺少可用视频地址".to_string());
            };
            let audio_desc = if picked.adesc.is_empty() {
                None
            } else {
                Some(picked.adesc)
            };
            Ok(ResolvedEpisodeStream {
                video_url,
                audio_url: picked.audio_url,
                video_desc: picked.vdesc,
                audio_desc,
            })
        };

        let controller = Arc::new(EpisodeController::new(
            ipc,
            Arc::clone(&self.config.clock),
            Arc::new(resolver),
            self.config.timeouts.clone(),
        ));

        let async_tx = sink.async_emitter();
        let handle = controller.start_ipc_monitor(move |outcome| {
            if let Some(emit) = async_tx.as_ref() {
                emit_switch_outcome(outcome, emit.as_ref());
            }
        });

        self.episode_controller = Some(controller);
        self.ipc_monitor_handle = Some(handle);
    }

    /// 准备并缓存 mpv 运行时配置目录（整个会话只合并一次）。
    pub fn ensure_prepared_config(
        &mut self,
        sink: &mut dyn PlaybackSink,
    ) -> Option<PreparedRuntimeConfig> {
        self.ensure_prepared_config_with_fallback(sink, || resolve_config_dir(None))
    }

    /// 使用自定义兜底源配置目录准备并缓存 mpv 运行时配置（便于单测验证空用户目录不误用）。
    pub fn ensure_prepared_config_with_fallback(
        &mut self,
        sink: &mut dyn PlaybackSink,
        fallback_dir: impl FnOnce() -> PathBuf,
    ) -> Option<PreparedRuntimeConfig> {
        if let Some(cached) = self.prepared_config.clone() {
            return Some(cached);
        }

        let source_dir = resolve_mpv_source_config_dir_with(
            self.config.source_config_dir.as_deref(),
            fallback_dir,
        );
        let platform_conf_name = platform_mpv_conf_name();
        let prepared = match prepare_runtime_config_dir(
            &source_dir,
            platform_conf_name,
            self.config.runtime_config_dir_override.as_deref(),
        ) {
            Ok(p) => p,
            Err(err) => {
                sink.on_event(PlaybackEvent::ConfigPrepareFailed(err));
                return None;
            }
        };

        sink.on_event(PlaybackEvent::ConfigPrepared {
            dir: prepared.dir.clone(),
            used_existing_mpv_conf: prepared.used_existing_mpv_conf,
            platform_conf_name,
        });

        let lua_script = resolve_lua_script_for_config(
            self.config.lua_script.as_deref(),
            &prepared.dir,
            &source_dir,
            prepared.used_existing_mpv_conf,
        )
        .map(|p| p.to_string_lossy().into_owned());

        let result = PreparedRuntimeConfig {
            dir: prepared.dir,
            lua_script,
        };
        self.prepared_config = Some(result.clone());
        Some(result)
    }

    /// 按统一优先级解析 IPC 端点：显式 > `mpv_ipc.endpoint()` > CLI 默认（环境变量 / PID socket）。
    pub fn resolve_ipc(&self) -> String {
        if let Some(explicit) = self.config.ipc_path.as_deref().filter(|s| !s.is_empty()) {
            return explicit.to_string();
        }
        if let Some(ipc) = self.config.mpv_ipc.as_ref() {
            return ipc.endpoint().to_string();
        }
        resolve_ipc_path(None)
    }

    /// 按统一优先级解析设备画像：显式覆盖 > 注入的 `HardwareProbe` > 平台默认探测。
    pub fn resolve_device_probe(&self, sink: &mut dyn PlaybackSink) -> HardwareProbeReport {
        resolve_device_probe(
            self.config.probe_override.as_ref(),
            self.config.hardware.as_deref(),
            self.config.force_probe_fallback,
            |err| sink.on_event(PlaybackEvent::HardwareProbeFailed(err.to_string())),
        )
    }

    /// 执行一条已识别链接的完整播放编排（无页面已暂停标志），返回退出码语义（`0` 成功，非零失败/mpv 透传码）。
    pub fn play(&mut self, link: &MatchedLink, sink: &mut dyn PlaybackSink) -> i32 {
        self.play_with_page_paused(link, &PagePausedFlag::new(false), sink)
    }

    /// 执行一条已识别链接的完整播放编排，携带只升不降的 `page_paused` 标志（绝不写入会话字段）。
    pub fn play_with_page_paused(
        &mut self,
        link: &MatchedLink,
        page_paused: &PagePausedFlag,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        self.ensure_episode_controller(sink);

        let Some(mpv_exe) = discover_mpv_executable(self.config.mpv_path.as_deref()) else {
            sink.on_event(PlaybackEvent::MissingMpv);
            return 1;
        };

        let Some(prepared_cfg) = self.ensure_prepared_config(sink) else {
            return 1;
        };
        let ipc = self.resolve_ipc();

        match link.kind {
            LinkKind::Youtube => self.play_youtube_prepared_with_page_paused(
                &mpv_exe,
                &prepared_cfg.dir,
                ipc,
                prepared_cfg.lua_script,
                &link.id,
                page_paused,
                sink,
            ),
            LinkKind::Bili | LinkKind::Episode | LinkKind::Season | LinkKind::Media => self
                .play_bili_prepared(
                    &mpv_exe,
                    &prepared_cfg.dir,
                    ipc,
                    prepared_cfg.lua_script,
                    link,
                    page_paused,
                    sink,
                ),
        }
    }

    fn ensure_bili_client(&mut self, sink: &mut dyn PlaybackSink) -> Option<Arc<BiliClient>> {
        if let Some(client) = self.bili_client.clone() {
            return Some(client);
        }
        let mut cfg = BiliClientConfig::default();
        if let Some(base) = self
            .config
            .bili_api_base
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            match validate_loopback_base_url(base, self.config.bili_api_base_label) {
                Ok(valid) => cfg.base_url = valid,
                Err(msg) => {
                    sink.on_event(PlaybackEvent::InvalidApiBase(msg));
                    return None;
                }
            }
        }
        match BiliClient::new(cfg) {
            Ok(c) => {
                let arc = Arc::new(c);
                self.bili_client = Some(Arc::clone(&arc));
                Some(arc)
            }
            Err(err) => {
                sink.on_event(PlaybackEvent::BiliClientError(err.to_string()));
                None
            }
        }
    }

    fn ensure_bili_session(
        &mut self,
        sink: &mut dyn PlaybackSink,
    ) -> Option<(Arc<BiliClient>, String, String)> {
        let client = self.ensure_bili_client(sink)?;
        if let Some((img, sub)) = self.wbi_keys.clone() {
            return Some((client, img, sub));
        }
        match client.init_session(self.sessdata.expose()) {
            Ok((img, sub)) => {
                self.wbi_keys = Some((img.clone(), sub.clone()));
                Some((client, img, sub))
            }
            Err(BiliNetError::Api(err)) => {
                sink.on_event(PlaybackEvent::BiliAuthError(err.to_string()));
                None
            }
            Err(err) => {
                sink.on_event(PlaybackEvent::BiliNetworkError(err.to_string()));
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn play_bili_prepared(
        &mut self,
        mpv_exe: &Path,
        config_dir: &Path,
        ipc: String,
        lua_script: Option<String>,
        link: &MatchedLink,
        page_paused: &PagePausedFlag,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        // 播任何新 B 站视频前先清旧剧集上下文（红线 20）
        self.clear_episodes();

        match sink.load_sessdata_for_bili() {
            SessdataLoadOutcome::Loaded(loaded) => {
                self.sessdata = loaded;
            }
            SessdataLoadOutcome::UseExisting => {}
            SessdataLoadOutcome::Abort => return 1,
        }

        if self.sessdata.is_empty() {
            let will_continue = self.config.allow_empty_sessdata;
            sink.on_event(PlaybackEvent::EmptySessdata { will_continue });
            if !will_continue {
                return 1;
            }
        }

        let Some((client, img_key, sub_key)) = self.ensure_bili_session(sink) else {
            return 1;
        };
        let sd = self.sessdata.expose().to_string();

        // 1) 按类型解析 BV / EP / SS / MD
        let (bvid, cid, title, is_pgc, platform, vid_label, ep_source) = match link.kind {
            LinkKind::Bili => {
                let p = link.page.unwrap_or(1);
                match client.get_cid_and_title(&sd, &link.id, p) {
                    Ok((cid, title)) => (
                        link.id.clone(),
                        cid,
                        title,
                        false,
                        "B站",
                        format!("{}_p{p}", link.id),
                        Some(EpSource::Bili(link.id.clone())),
                    ),
                    Err(err) => {
                        sink.on_event(PlaybackEvent::BiliError(err.to_string()));
                        return 1;
                    }
                }
            }
            LinkKind::Episode => {
                let Ok(ep_id) = link.id.parse::<i64>() else {
                    sink.on_event(PlaybackEvent::BiliError(format!("无效 EP ID: {}", link.id)));
                    return 1;
                };
                match client.resolve_episode(&sd, ep_id) {
                    Ok((bv, cid, title)) => (
                        bv,
                        cid,
                        title,
                        true,
                        "番剧",
                        format!("ep{ep_id}"),
                        Some(EpSource::Season {
                            is_ep: true,
                            id: ep_id,
                        }),
                    ),
                    Err(err) => {
                        sink.on_event(PlaybackEvent::BiliError(err.to_string()));
                        return 1;
                    }
                }
            }
            LinkKind::Season => {
                let Ok(ss_id) = link.id.parse::<i64>() else {
                    sink.on_event(PlaybackEvent::BiliError(format!("无效 SS ID: {}", link.id)));
                    return 1;
                };
                match client.resolve_ss(&sd, ss_id) {
                    Ok((bv, cid, title)) => (
                        bv,
                        cid,
                        title,
                        true,
                        "番剧合集",
                        format!("ss{ss_id}"),
                        Some(EpSource::Season {
                            is_ep: false,
                            id: ss_id,
                        }),
                    ),
                    Err(err) => {
                        sink.on_event(PlaybackEvent::BiliError(err.to_string()));
                        return 1;
                    }
                }
            }
            LinkKind::Media => {
                let Ok(md_id) = link.id.parse::<i64>() else {
                    sink.on_event(PlaybackEvent::BiliError(format!("无效 MD ID: {}", link.id)));
                    return 1;
                };
                match client.resolve_md(&sd, md_id) {
                    Ok((bv, cid, title)) => {
                        (bv, cid, title, true, "媒体详情", format!("md{md_id}"), None)
                    }
                    Err(err) => {
                        sink.on_event(PlaybackEvent::BiliError(err.to_string()));
                        return 1;
                    }
                }
            }
            LinkKind::Youtube => return 1,
        };

        sink.on_event(PlaybackEvent::BiliResolved {
            title: title.clone(),
            bvid: bvid.clone(),
            cid,
        });

        // 2) 剧集列表：先暂存到局部 pending，待取流与选流全部成功后再按启动模式生效；
        //    任何失败路径都保持 clear_episodes() 后的空上下文，且不发 EpisodesLoaded。
        let pending_episodes = match ep_source {
            None => {
                sink.on_event(PlaybackEvent::MediaNoEpisodes);
                None
            }
            Some(src) => {
                if !self.config.enable_episodes {
                    sink.on_event(PlaybackEvent::EpisodesUnsupportedByHost);
                    None
                } else if self.episode_controller.is_some() {
                    let eps_res = match src {
                        EpSource::Bili(bv) => client.fetch_episode_list_bili(&sd, &bv),
                        EpSource::Season { is_ep, id } => {
                            client.fetch_episode_list_season(&sd, is_ep, id)
                        }
                    };
                    match eps_res {
                        Ok(eps) => {
                            let idx = eps.iter().position(|e| e.cid == cid).unwrap_or(0);
                            let ctx = EpisodeCtx {
                                client: Arc::clone(&client),
                                sessdata: self.sessdata.clone(),
                                img_key: Some(img_key.clone()),
                                sub_key: Some(sub_key.clone()),
                                pgc: is_pgc,
                            };
                            Some(PendingEpisodes {
                                episodes: eps,
                                index: idx,
                                ctx,
                            })
                        }
                        Err(err) => {
                            sink.on_event(PlaybackEvent::EpisodesFetchFailed(err.to_string()));
                            None
                        }
                    }
                } else {
                    if !self.missing_ipc_episode_logged {
                        self.missing_ipc_episode_logged = true;
                        sink.on_event(PlaybackEvent::MissingIpcForEpisodes);
                    }
                    None
                }
            }
        };

        // 3) playurl（番剧走 PGC API）
        let playurl_res = if is_pgc {
            client.get_playurl_pgc(&sd, &bvid, cid)
        } else {
            client.get_playurl(&sd, &bvid, cid, &img_key, &sub_key)
        };
        let result_json = match playurl_res {
            Ok(v) => v,
            Err(err) => {
                sink.on_event(PlaybackEvent::BiliError(err.to_string()));
                return 1;
            }
        };

        // 4) core 选流 + 历史 + 起播
        let picked = match pick_streams_from_result(&result_json) {
            Ok(p) => p,
            Err(err) => {
                sink.on_event(PlaybackEvent::BiliError(err.to_string()));
                return 1;
            }
        };
        let Some(video_url) = picked.video_url.filter(|s| !s.is_empty()) else {
            sink.on_event(PlaybackEvent::BiliMissingVideoUrl);
            return 1;
        };

        if self.is_cancelled() {
            sink.on_event(PlaybackEvent::Cancelled);
            return 1;
        }

        sink.on_event(PlaybackEvent::BiliStreamsPicked {
            vdesc: picked.vdesc.clone(),
            adesc: picked.adesc.clone(),
        });

        let audio_for_history = if picked.adesc.is_empty() {
            "普通音频".to_string()
        } else {
            picked.adesc
        };
        sink.on_event(PlaybackEvent::History(PlaybackHistoryRecord {
            platform: platform.to_string(),
            vid: vid_label,
            title: title.clone(),
            quality: picked.vdesc,
            audio: audio_for_history,
        }));

        let launch = MpvLaunch {
            player: mpv_exe.to_string_lossy().into_owned(),
            url: video_url,
            title,
            config_dir: config_dir.to_string_lossy().into_owned(),
            ipc,
            log_file: None,
            lua_script,
            extra_scripts: Vec::new(),
            mode: MpvMode::BiliDirect {
                sessdata: sd,
                audio_url: picked.audio_url,
            },
        };
        self.launch_mpv_with_episodes(mpv_exe, launch, pending_episodes, page_paused, sink)
    }

    /// 使用已准备好的 `mpv_exe` / `config_dir` / `ipc` / `lua_script` 执行 YouTube 播放编排
    /// （供完整 `play` 流程与 CLI `play_youtube_with_cache` 共同复用，确保零重复实现）。
    pub fn play_youtube_prepared(
        &mut self,
        mpv_exe: &Path,
        config_dir: &Path,
        ipc: String,
        lua_script: Option<String>,
        yt_id: &str,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        self.play_youtube_prepared_with_page_paused(
            mpv_exe,
            config_dir,
            ipc,
            lua_script,
            yt_id,
            &PagePausedFlag::new(false),
            sink,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn play_youtube_prepared_with_page_paused(
        &mut self,
        mpv_exe: &Path,
        config_dir: &Path,
        ipc: String,
        lua_script: Option<String>,
        yt_id: &str,
        page_paused: &PagePausedFlag,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        // 红线 20：播 YouTube 前必须清空上一部 B 站视频的剧集上下文
        self.clear_episodes();

        let Some(ytdlp_exe) = resolve_ytdlp_executable(self.config.ytdlp_path.as_deref()) else {
            sink.on_event(PlaybackEvent::MissingYtdlp);
            return 1;
        };

        let page_url = format!("https://www.youtube.com/watch?v={yt_id}");
        let probe = self.resolve_device_probe(sink);
        let mut profile = probe.profile;
        if probe.display_is_fallback {
            sink.on_event(PlaybackEvent::DisplayProbeFallback {
                display_source: probe.display_source,
            });
        }
        if let Some(max_h) = self.config.max_height {
            apply_max_height_override(&mut profile, max_h);
        }
        let ytdl_fmt = build_ytdl_format(&profile);
        sink.on_event(PlaybackEvent::DeviceProfileReady {
            summary: profile.summary.clone(),
        });

        let proxy_res = resolve_playback_proxy(
            self.config.no_proxy,
            self.config.proxy_override.as_deref(),
            self.config.system_proxy.as_deref(),
            |k| (self.config.get_env)(k),
            can_connect_tcp,
        );
        for warn in proxy_res.warnings {
            sink.on_event(PlaybackEvent::ProxyWarning(warn));
        }
        let mpv_proxy = proxy_res.mpv_proxy;
        let ytdlp_proxy = proxy_res.ytdlp_proxy;

        let mpv_proxy_redacted = mpv_proxy.as_deref().map(redact_proxy_url);
        let ytdlp_proxy_redacted = if ytdlp_proxy != mpv_proxy {
            ytdlp_proxy.as_deref().map(redact_proxy_url)
        } else {
            None
        };
        sink.on_event(PlaybackEvent::ProxyResolved {
            mpv_proxy_redacted,
            ytdlp_proxy_redacted,
            has_any_proxy: mpv_proxy.is_some() || ytdlp_proxy.is_some(),
        });

        let mut ytdlp_cfg = YtdlpConfig::new(&ytdlp_exe);
        ytdlp_cfg.cancel_token = self.config.cancel_token.clone();
        let runner = YtdlpRunner::with_config(ytdlp_cfg);
        let proxy_key = ProxyKey::new(ytdlp_proxy.as_deref(), mpv_proxy.as_deref());
        let fallback_launch = |title: String, force_android: bool| MpvLaunch {
            player: mpv_exe.to_string_lossy().into_owned(),
            url: page_url.clone(),
            title,
            config_dir: config_dir.to_string_lossy().into_owned(),
            ipc: ipc.clone(),
            log_file: None,
            lua_script: lua_script.clone(),
            extra_scripts: Vec::new(),
            mode: MpvMode::YoutubeYtdl {
                ytdlp_path: ytdlp_exe.to_string_lossy().into_owned(),
                ytdl_format: ytdl_fmt.clone(),
                http_proxy: mpv_proxy.clone(),
                ytdlp_proxy: ytdlp_proxy.clone(),
                force_android,
            },
        };

        // T08 红线顺序：先查限流缓存 → 命中限流首发 android 且回退 force_android → 命中不限流跳过探测 → 未命中才探测
        let now = (self.config.now_secs)();
        let cached_throttled = self.throttle_cache.lookup(&proxy_key, now);
        let force_android_init = cached_throttled == Some(true);
        let first_extra: &[&str] = if force_android_init {
            sink.on_event(PlaybackEvent::YtUsingCachedAndroid);
            &ANDROID_CLIENT_ARGS
        } else {
            sink.on_event(PlaybackEvent::YtFetchingInfo);
            &[]
        };

        let info = match runner.fetch_json(&page_url, ytdlp_proxy.as_deref(), first_extra) {
            Ok(v) => v,
            Err(YtdlpError::Cancelled) => {
                sink.on_event(PlaybackEvent::Cancelled);
                return 1;
            }
            Err(YtdlpError::BotCheck { message }) => {
                sink.on_event(PlaybackEvent::YtBotCheckFallback { message });
                return self.launch_mpv(
                    mpv_exe,
                    fallback_launch(page_url.clone(), force_android_init),
                    page_paused,
                    sink,
                );
            }
            Err(err) => {
                sink.on_event(PlaybackEvent::YtFetchFailedFallback {
                    error: err.to_string(),
                });
                return self.launch_mpv(
                    mpv_exe,
                    fallback_launch(page_url.clone(), force_android_init),
                    page_paused,
                    sink,
                );
            }
        };

        let mut picked = match pick_yt_streams(&info, &profile) {
            YtPickResult::FallbackYtdl { reason, title } => {
                sink.on_event(PlaybackEvent::YtPickFallback { reason });
                let t = if title.is_empty() {
                    page_url.clone()
                } else {
                    title
                };
                return self.launch_mpv(
                    mpv_exe,
                    fallback_launch(t, force_android_init),
                    page_paused,
                    sink,
                );
            }
            YtPickResult::Direct(p) => *p,
        };

        // 仅缓存未命中时执行中段 Range 探测并写入会话级 ThrottleCache
        if cached_throttled.is_none() {
            if let Some(range) = plan_probe_range_from_fmt(&picked.video_fmt) {
                let probe_cfg = YtProbeConfig {
                    proxy: mpv_proxy.clone(),
                    timeout: self.config.yt_probe_timeout,
                };
                if let Ok(probe_client) = YtProbeClient::new(probe_cfg) {
                    let (status, decision) = probe_client.probe_and_record(
                        &mut self.throttle_cache,
                        proxy_key,
                        &range,
                        &picked.http_headers,
                        (self.config.now_secs)(),
                    );
                    if decision.is_throttled() {
                        sink.on_event(PlaybackEvent::YtThrottledSwitchingAndroid { status });
                        match runner.fetch_json(
                            &page_url,
                            ytdlp_proxy.as_deref(),
                            &ANDROID_CLIENT_ARGS,
                        ) {
                            Ok(info2) => match pick_yt_streams(&info2, &profile) {
                                YtPickResult::Direct(p2) => {
                                    picked = *p2;
                                }
                                YtPickResult::FallbackYtdl { reason, title } => {
                                    sink.on_event(PlaybackEvent::YtAndroidPickFallback { reason });
                                    let t = if title.is_empty() {
                                        picked.title.clone()
                                    } else {
                                        title
                                    };
                                    return self.launch_mpv(
                                        mpv_exe,
                                        fallback_launch(t, true),
                                        page_paused,
                                        sink,
                                    );
                                }
                            },
                            Err(YtdlpError::Cancelled) => {
                                sink.on_event(PlaybackEvent::Cancelled);
                                return 1;
                            }
                            Err(err) => {
                                sink.on_event(PlaybackEvent::YtAndroidFetchFailedFallback {
                                    error: err.to_string(),
                                });
                                return self.launch_mpv(
                                    mpv_exe,
                                    fallback_launch(picked.title.clone(), true),
                                    page_paused,
                                    sink,
                                );
                            }
                        }
                    } else if status != 0 {
                        sink.on_event(PlaybackEvent::YtProbeDone { status });
                    }
                }
            }
        }

        if self.is_cancelled() {
            sink.on_event(PlaybackEvent::Cancelled);
            return 1;
        }

        let title = if picked.title.is_empty() {
            page_url.clone()
        } else {
            picked.title
        };
        sink.on_event(PlaybackEvent::YtStreamsPicked {
            vdesc: picked.vdesc.clone(),
            adesc: picked.adesc.clone(),
            sub_count: picked.sub_urls.len(),
        });
        sink.on_event(PlaybackEvent::History(PlaybackHistoryRecord {
            platform: "YouTube".to_string(),
            vid: yt_id.to_string(),
            title: title.clone(),
            quality: picked.vdesc,
            audio: picked.adesc,
        }));

        let launch = MpvLaunch {
            player: mpv_exe.to_string_lossy().into_owned(),
            url: picked.video_url,
            title,
            config_dir: config_dir.to_string_lossy().into_owned(),
            ipc,
            log_file: None,
            lua_script,
            extra_scripts: Vec::new(),
            mode: MpvMode::YoutubeDirect {
                http_proxy: mpv_proxy,
                http_headers: picked.http_headers,
                audio_url: picked.audio_url,
                sub_urls: picked.sub_urls,
            },
        };
        self.launch_mpv(mpv_exe, launch, page_paused, sink)
    }

    fn apply_pending_episodes(&self, pending: Option<PendingEpisodes>) -> Option<(usize, usize)> {
        let pending = pending?;
        let ctrl = self.episode_controller.as_ref()?;
        let count = pending.episodes.len();
        let current_one_based = pending.index + 1;
        ctrl.set_episodes(pending.episodes, pending.index as i64, Some(pending.ctx));
        Some((count, current_one_based))
    }

    fn launch_mpv(
        &mut self,
        mpv_exe: &Path,
        launch: MpvLaunch,
        page_paused: &PagePausedFlag,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        self.launch_mpv_with_episodes(mpv_exe, launch, None, page_paused, sink)
    }

    fn launch_mpv_with_episodes(
        &mut self,
        mpv_exe: &Path,
        mut launch: MpvLaunch,
        pending_episodes: Option<PendingEpisodes>,
        page_paused: &PagePausedFlag,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        if self.is_cancelled() {
            sink.on_event(PlaybackEvent::Cancelled);
            return 1;
        }
        attach_mpris_plugin(&mut launch);
        match self.config.launch_mode {
            LaunchMode::Blocking => self.launch_mpv_blocking(launch, pending_episodes, sink),
            LaunchMode::NonBlocking => {
                self.launch_mpv_non_blocking(mpv_exe, launch, pending_episodes, page_paused, sink);
                0
            }
        }
    }

    fn launch_mpv_blocking(
        &self,
        mut launch: MpvLaunch,
        pending_episodes: Option<PendingEpisodes>,
        sink: &mut dyn PlaybackSink,
    ) -> i32 {
        // 红线兜底：阻塞模式强制静默，绝不传 --log-file
        launch.log_file = None;

        // 阻塞模式无后台监听线程，spawn 前写入剧集；若 spawn 失败则回滚清空。
        let applied_ep_info = self.apply_pending_episodes(pending_episodes);
        let proc = match MpvProcess::spawn(&launch) {
            Ok(p) => p,
            Err(err) => {
                if applied_ep_info.is_some() {
                    self.clear_episodes();
                }
                sink.on_event(PlaybackEvent::MpvSpawnFailed(err.to_string()));
                return 1;
            }
        };
        if let Some((count, current_one_based)) = applied_ep_info {
            sink.on_event(PlaybackEvent::EpisodesLoaded {
                count,
                current_one_based,
            });
        }
        sink.on_event(PlaybackEvent::MpvStarted { pid: proc.pid() });
        match proc.wait() {
            Ok(exit) => {
                if let Some(report) = exit.early_exit {
                    sink.on_event(PlaybackEvent::MpvEarlyExit {
                        code_str: report.code_str,
                        elapsed_secs: exit.elapsed_secs,
                        summary: report.summary,
                    });
                }
                if exit.exit_code == 0 {
                    0
                } else {
                    exit.exit_code.clamp(1, 255) as i32
                }
            }
            Err(err) => {
                sink.on_event(PlaybackEvent::MpvWaitFailed(err.to_string()));
                1
            }
        }
    }

    fn launch_mpv_non_blocking(
        &mut self,
        mpv_exe: &Path,
        mut launch: MpvLaunch,
        pending_episodes: Option<PendingEpisodes>,
        page_paused: &PagePausedFlag,
        sink: &mut dyn PlaybackSink,
    ) {
        // 日志开关接线：Release 为 None，仅开发态或显式开启时填 Some（红线 22）
        launch.log_file = self
            .config
            .mpv_log_file
            .as_ref()
            .and_then(|f| f())
            .map(|p| p.to_string_lossy().into_owned());

        // 1. 清退前先摘除跟踪引用并标记为「主动清退」（防监控线程误报）
        let tracked_pid = self.current_mpv.take().map(|t| {
            t.evicted.store(true, Ordering::Release);
            t.pid
        });

        match (
            self.config.process_guard.as_ref(),
            self.config.mpv_ipc.as_ref(),
        ) {
            (Some(guard), Some(ipc)) => {
                let expected = fs::canonicalize(mpv_exe).unwrap_or_else(|_| mpv_exe.to_path_buf());
                let report = evict_previous_mpv(
                    &**ipc,
                    &**guard,
                    &expected,
                    tracked_pid,
                    &*self.config.clock,
                    &self.config.timeouts,
                );
                for w in &report.warnings {
                    sink.on_event(PlaybackEvent::EvictWarning(w.clone()));
                }
                if let Some(warn) = format_evict_warning(&report) {
                    sink.on_event(PlaybackEvent::EvictWarning(warn));
                }
            }
            _ => {
                if !self.missing_evict_backend_logged {
                    self.missing_evict_backend_logged = true;
                    sink.on_event(PlaybackEvent::MissingEvictBackend);
                }
            }
        }

        // 2. 尝试暂停浏览器媒体并记录结果（不再静默）
        //    脚本已同步暂停页面且后端非幂等（如 Windows 切换键）时跳过，避免把已暂停视频重新播起来；
        //    幂等后端（如 Linux MPRIS）照常首发并延迟补发。
        if let Some(pause) = self.config.media_pause.as_ref() {
            if page_paused.is_paused() && !pause.is_idempotent() {
                sink.on_event(PlaybackEvent::MediaPauseLog(
                    "[*] 暂停浏览器媒体：脚本已暂停页面，跳过系统媒体键（切换键可能把视频重新播起来）。"
                        .to_string(),
                ));
            } else {
                let report = pause.pause_browser_media();
                sink.on_event(PlaybackEvent::MediaPauseLog(report.format_log(false)));
            }
        }

        // 3. 在旧 mpv 清退完成之后、新 mpv spawn 之前生效剧集列表；
        //    避免清退窗口内旧 mpv 监听线程按新列表错位切集。若 spawn 失败则回滚清空。
        let applied_ep_info = self.apply_pending_episodes(pending_episodes);
        let proc = match MpvProcess::spawn(&launch) {
            Ok(p) => p,
            Err(err) => {
                if applied_ep_info.is_some() {
                    self.clear_episodes();
                }
                sink.on_event(PlaybackEvent::MpvSpawnFailed(err.to_string()));
                return;
            }
        };
        if let Some((count, current_one_based)) = applied_ep_info {
            sink.on_event(PlaybackEvent::EpisodesLoaded {
                count,
                current_one_based,
            });
        }
        let pid = proc.pid();
        let evicted = Arc::new(AtomicBool::new(false));
        self.current_mpv = Some(TrackedMpv {
            pid,
            evicted: Arc::clone(&evicted),
        });
        sink.on_event(PlaybackEvent::MpvStarted { pid });

        // 4. 起播后验证 IPC 管道就绪（未就绪必须警告，红线 13）
        if let Some(ipc) = self.config.mpv_ipc.as_ref() {
            let ready = wait_pipe_ready(&**ipc, &*self.config.clock, &self.config.timeouts);
            if let Some(warn) = format_pipe_ready_warning(&ready) {
                sink.on_event(PlaybackEvent::PipeReadyWarning(warn));
            }
        }

        // 5. 若暂停后端声明幂等，延迟补发一次 Pause（防页面脚本恢复或控制器晚到）
        self.repause_handles.retain(|h| !h.is_finished());
        if !self.is_cancelled() {
            if let Some(pause) = self
                .config
                .media_pause
                .as_ref()
                .filter(|p| p.is_idempotent())
                .cloned()
            {
                let cancel = self.config.cancel_token.clone();
                let session_dropped = Arc::clone(&self.session_dropped);
                let delay = self.config.media_repause_delay;
                let async_tx = sink.async_emitter();
                if let Ok(handle) = thread::Builder::new()
                    .name("biliyt-media-repause".to_string())
                    .spawn(move || {
                        if sleep_interruptible(delay, cancel.as_ref(), &session_dropped) {
                            return;
                        }
                        let report = pause.pause_browser_media();
                        if let Some(emit) = async_tx.as_ref() {
                            emit(AsyncPlaybackEvent::MediaPauseLog(report.format_log(true)));
                        }
                    })
                {
                    self.repause_handles.push(handle);
                }
            }
        }

        // 6. 把 MpvProcess 移交监控线程 wait()，30 秒内非零异常退出回投异步事件（红线 22）
        let async_tx = sink.async_emitter();
        let _ = thread::Builder::new()
            .name("biliyt-mpv-monitor".to_string())
            .spawn(move || match proc.wait() {
                Ok(exit) => {
                    if !evicted.load(Ordering::Acquire) {
                        if let Some(report) = exit.early_exit {
                            if let Some(emit) = async_tx.as_ref() {
                                emit(AsyncPlaybackEvent::MpvEarlyExit {
                                    code_str: report.code_str,
                                    elapsed_secs: exit.elapsed_secs,
                                    summary: report.summary,
                                });
                            }
                        }
                    }
                }
                Err(err) => {
                    if !evicted.load(Ordering::Acquire) {
                        if let Some(emit) = async_tx.as_ref() {
                            emit(AsyncPlaybackEvent::MpvWaitFailed(err.to_string()));
                        }
                    }
                }
            });
    }
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        // 通知延迟补发线程立刻收工并 join；仅停止自身线程，绝不杀正在播放的 mpv（红线 13）
        self.session_dropped.store(true, Ordering::Release);
        if let Some(handle) = self.ipc_monitor_handle.take() {
            handle.stop();
        }
        for handle in self.repause_handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// 分片睡眠，可在取消令牌置位或会话销毁时快速退出（返回 `true` 表示被中断）。
fn sleep_interruptible(
    total: Duration,
    cancel: Option<&CancelToken>,
    session_dropped: &AtomicBool,
) -> bool {
    let mut remaining = total;
    while !remaining.is_zero() {
        if cancel.is_some_and(CancelToken::is_cancelled) || session_dropped.load(Ordering::Acquire)
        {
            return true;
        }
        let step = remaining.min(REPAUSE_SLEEP_SLICE);
        thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    cancel.is_some_and(CancelToken::is_cancelled) || session_dropped.load(Ordering::Acquire)
}

fn emit_switch_outcome(outcome: SwitchOutcome, emit: &dyn Fn(AsyncPlaybackEvent)) {
    match outcome {
        SwitchOutcome::Switched {
            target_index,
            episode,
            video_desc,
            audio_desc,
            audio_attached,
            ..
        } => {
            let audio_label = audio_desc.unwrap_or_else(|| "普通音频".to_string());
            let attach_note = if audio_attached {
                "（已挂独立音轨）"
            } else {
                ""
            };
            emit(AsyncPlaybackEvent::IpcLog(format!(
                "[+] 已切到第 {} 集：{} | {} | {}{attach_note}",
                target_index + 1,
                episode.title,
                video_desc,
                audio_label
            )));
            emit(AsyncPlaybackEvent::History(PlaybackHistoryRecord {
                platform: "B站剧集".to_string(),
                vid: episode.bvid,
                title: episode.title,
                quality: video_desc,
                audio: audio_label,
            }));
        }
        SwitchOutcome::BusyIgnored => {
            emit(AsyncPlaybackEvent::IpcLog(
                "  [*] 切集进行中，已忽略重复操作。".to_string(),
            ));
        }
        SwitchOutcome::NoContext => {}
        SwitchOutcome::AtEdge { direction } => {
            let edge = if direction < 0 { "开头" } else { "末尾" };
            emit(AsyncPlaybackEvent::IpcLog(format!(
                "  [*] 已到{edge}，不切换。"
            )));
        }
        SwitchOutcome::Stale { .. } => {
            emit(AsyncPlaybackEvent::IpcLog(
                "  [*] 切集途中已切换新视频，旧请求已作废。".to_string(),
            ));
        }
        SwitchOutcome::ResolveFailed { episode, reason } => {
            emit(AsyncPlaybackEvent::IpcLog(format!(
                "  [!] 切集取流失败 ({}): {reason}",
                episode.title
            )));
        }
        SwitchOutcome::NoPlayableStream { episode } => {
            emit(AsyncPlaybackEvent::IpcLog(format!(
                "  [!] 切集未提取到可用视频流 ({})",
                episode.title
            )));
        }
        SwitchOutcome::IpcFailed { episode, reason } => {
            emit(AsyncPlaybackEvent::IpcLog(format!(
                "  [!] 切集 IPC 发送失败 ({}): {reason}",
                episode.title
            )));
        }
    }
}

pub fn system_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
