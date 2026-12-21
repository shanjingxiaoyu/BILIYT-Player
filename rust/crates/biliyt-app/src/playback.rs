//! 真实播放引擎：基于共享运行时 [`biliyt_runtime::playback::PlaybackSession`] 的 GUI 事件适配层。
//!
//! 职责边界：
//! - 所有 B 站 / YouTube 取流、选流、限流缓存、配置合并、代理与设备画像解析、
//!   清退旧 mpv、管道就绪校验与剧集协调器均由 `biliyt-runtime` 单份实现；
//! - 本模块仅负责将 `PlatformBundle` / `DevLogger` 装配进 [`SessionConfig`]，
//!   并把 `PlaybackEvent` / `AsyncPlaybackEvent` 格式化为 GUI [`EngineEvent`]（含本地时间戳与重绘唤醒）。
//!
//! 硬红线（全线保持）：
//! - 绝不生成 `--cookies-file`，不打印、不回显任何 `SESSDATA` 明文；
//! - `MpvLaunch.log_file` 仅取 `DevLogger::mpv_log_file()`（Release 为 `None`，红线 22）；
//! - 退出/Drop 仅停止 IPC 监听线程，绝不杀正在播放的 mpv（红线 13）。

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

use biliyt_core::link::MatchedLink;
use biliyt_net::CancelToken;
use biliyt_platform::{
    Clock, CoordinatorTimeouts, EpisodeSnapshot, HardwareProbeReport, Sessdata, SystemClock,
};
use biliyt_runtime::playback::{
    system_now_secs, verify_bili_sessdata, AsyncPlaybackEvent, LaunchMode, PagePausedFlag,
    PlaybackEvent, PlaybackHistoryRecord, PlaybackSession, PlaybackSink, SessionConfig,
    DEFAULT_MEDIA_REPAUSE_DELAY,
};

pub use biliyt_runtime::env_store::resolve_mpv_source_config_dir;
pub use biliyt_runtime::playback::EnvLookup;

use crate::app::SessdataVerifier;
use crate::dev_log::DevLogger;
use crate::engine::{EngineEvent, PlaybackEngine};
use crate::platform_bundle::PlatformBundle;
use crate::state::{current_local_hms_hm, HistoryEntry};

/// 构造基于 `BiliClient::init_session` 的生产态登录态验证器（惰性创建客户端，仅在扫码成功后调用）。
pub fn build_bili_sessdata_verifier(api_base: Option<String>) -> SessdataVerifier {
    Arc::new(move |sessdata: &Sessdata| verify_bili_sessdata(sessdata, api_base.as_deref()))
}

/// 真实播放引擎的可注入配置（生产走 `production`，测试可注入 loopback、假脚本与假时钟）。
pub struct PlaybackConfig {
    pub bundle: PlatformBundle,
    pub logger: DevLogger,
    /// B 站 API 基础地址覆盖（生产为 `None`，测试注入 loopback）。
    pub bili_api_base: Option<String>,
    /// 显式 mpv 可执行文件覆盖（生产为 `None` 走自动发现）。
    pub mpv_path: Option<PathBuf>,
    /// 显式 yt-dlp 可执行文件覆盖（生产为 `None` 走自动发现）。
    pub ytdlp_path: Option<PathBuf>,
    /// 显式源配置目录覆盖（`None` 时走 `biliyt-runtime` 兜底；
    /// `bundle.config_dir` 是用户数据目录如 `~/.config/BiliYTPlayer`，不放 `mpv-common.conf`）。
    pub source_config_dir: Option<PathBuf>,
    /// 显式运行时合并配置输出目录覆盖（测试隔离用）。
    pub runtime_config_dir_override: Option<PathBuf>,
    /// 显式 IPC 端点覆盖（`None` 时优先 `bundle.mpv_ipc.endpoint()`，否则默认）。
    pub ipc_path: Option<String>,
    /// 显式 `bili-ipc.lua` 路径覆盖。
    pub lua_script: Option<PathBuf>,
    /// 显式代理 URL 覆盖。
    pub proxy_override: Option<String>,
    /// 强制禁用代理（直连）。
    pub no_proxy: bool,
    /// 手动覆盖 YouTube 选流短边上限。
    pub max_height: Option<u32>,
    /// 协调器单调时钟（测试可注入假时钟零真实等待）。
    pub clock: Arc<dyn Clock>,
    /// 协调器超时参数。
    pub timeouts: CoordinatorTimeouts,
    /// 当前 Unix 秒数供应函数（供 `ThrottleCache` 过期判定）。
    pub now_secs: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// YouTube 中段探测超时。
    pub yt_probe_timeout: Duration,
    /// 是否跳过硬件探测使用默认画像。
    pub force_probe_fallback: bool,
    /// 初始登录态（一般由 GUI 初始化或测试注入）。
    pub initial_sessdata: Sessdata,
    /// 环境变量读取函数（代理回退路径可测）。
    pub get_env: EnvLookup,
    /// 可选设备画像覆盖（测试避免受宿主显示器/GPU 影响）。
    pub probe_override: Option<HardwareProbeReport>,
    /// 协作式取消令牌（GUI 与播放工作线程共享，用于退出时中止 yt-dlp 进程树与延迟补发）。
    pub cancel_token: Option<CancelToken>,
    /// 幂等暂停后端在 mpv spawn 后的延迟补发等待时长（默认 1 秒）。
    pub media_repause_delay: Duration,
}

impl PlaybackConfig {
    /// 构造生产默认配置。
    pub fn production(bundle: PlatformBundle, logger: DevLogger) -> Self {
        Self {
            bundle,
            logger,
            bili_api_base: None,
            mpv_path: None,
            ytdlp_path: None,
            source_config_dir: None,
            runtime_config_dir_override: None,
            ipc_path: None,
            lua_script: None,
            proxy_override: None,
            no_proxy: false,
            max_height: None,
            clock: Arc::new(SystemClock::new()),
            timeouts: CoordinatorTimeouts::default(),
            now_secs: Arc::new(system_now_secs),
            yt_probe_timeout: Duration::from_secs(15),
            force_probe_fallback: false,
            initial_sessdata: Sessdata::empty(),
            get_env: Arc::new(|k| std::env::var(k).ok()),
            probe_override: None,
            cancel_token: Some(CancelToken::new()),
            media_repause_delay: DEFAULT_MEDIA_REPAUSE_DELAY,
        }
    }

    fn into_session_config(self) -> (SessionConfig, DevLogger, Option<CancelToken>) {
        let logger = self.logger;
        let logger_for_mpv = logger.clone();
        let cancel_token = self.cancel_token;
        let session_cfg = SessionConfig {
            system_proxy: self.bundle.system_proxy,
            hardware: self.bundle.hardware,
            process_guard: self.bundle.process_guard,
            mpv_ipc: self.bundle.mpv_ipc,
            media_pause: self.bundle.media_pause,
            bili_api_base: self.bili_api_base,
            bili_api_base_label: "BILIYT_API_BASE",
            mpv_path: self.mpv_path,
            ytdlp_path: self.ytdlp_path,
            source_config_dir: self.source_config_dir,
            runtime_config_dir_override: self.runtime_config_dir_override,
            ipc_path: self.ipc_path,
            lua_script: self.lua_script,
            proxy_override: self.proxy_override,
            no_proxy: self.no_proxy,
            max_height: self.max_height,
            launch_mode: LaunchMode::NonBlocking,
            allow_empty_sessdata: false,
            enable_episodes: true,
            mpv_log_file: Some(Arc::new(move || logger_for_mpv.mpv_log_file())),
            clock: self.clock,
            timeouts: self.timeouts,
            now_secs: self.now_secs,
            yt_probe_timeout: self.yt_probe_timeout,
            force_probe_fallback: self.force_probe_fallback,
            initial_sessdata: self.initial_sessdata,
            get_env: self.get_env,
            probe_override: self.probe_override,
            cancel_token: cancel_token.clone(),
            media_repause_delay: self.media_repause_delay,
        };
        (session_cfg, logger, cancel_token)
    }
}

struct AppPlaybackSink<'a> {
    events: &'a Sender<EngineEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    logger: DevLogger,
}

impl<'a> AppPlaybackSink<'a> {
    fn emit_log(&self, msg: impl Into<String>) {
        let s = msg.into();
        self.logger.log("PLAY", &s);
        let _ = self.events.send(EngineEvent::Log(s));
        (self.wake)();
    }

    fn emit_history(&self, rec: PlaybackHistoryRecord) {
        let (_, hm) = current_local_hms_hm();
        let _ = self.events.send(EngineEvent::History(HistoryEntry {
            time: hm,
            platform: rec.platform,
            vid: rec.vid,
            title: rec.title,
            quality: rec.quality,
            audio: rec.audio,
        }));
        (self.wake)();
    }
}

impl PlaybackSink for AppPlaybackSink<'_> {
    fn on_event(&mut self, event: PlaybackEvent) {
        match event {
            PlaybackEvent::MissingMpv => {
                self.emit_log(
                    "[!] 未找到 mpv 可执行文件（检查 BILIYT_MPV_PATH、exe 同级 mpv-portable/ 或 PATH）。",
                );
            }
            PlaybackEvent::ConfigPrepareFailed(err) => {
                self.emit_log(format!("[!] 准备 mpv 运行时配置失败: {err}"));
            }
            PlaybackEvent::ConfigPrepared {
                dir,
                used_existing_mpv_conf,
                platform_conf_name,
            } => {
                if used_existing_mpv_conf {
                    self.emit_log(format!(
                        "[*] 检测到已有 mpv.conf，沿用配置目录: {}",
                        dir.display()
                    ));
                } else {
                    self.emit_log(format!(
                        "[*] 已合并 mpv-common.conf + {platform_conf_name} → {}/mpv.conf",
                        dir.display()
                    ));
                }
            }
            PlaybackEvent::EmptySessdata { .. } => {
                self.emit_log(
                    "[!] 当前未登录 B 站（缺少 SESSDATA），请先点击「重新登录」完成扫码。",
                );
            }
            PlaybackEvent::InvalidApiBase(msg) => {
                self.emit_log(format!("[!] {msg}"));
            }
            PlaybackEvent::BiliClientError(err) => {
                self.emit_log(format!("[!] 创建 B 站客户端失败: {err}"));
            }
            PlaybackEvent::BiliAuthError(err) => {
                self.emit_log(format!(
                    "[!] B 站登录态无效或已过期，请点击「重新登录」重新扫码（{err}）。"
                ));
            }
            PlaybackEvent::BiliNetworkError(err) => {
                self.emit_log(format!("[!] B 站 API 网络异常，登录态已保留: {err}"));
            }
            PlaybackEvent::BiliError(err) => {
                self.emit_log(format!("  [!] {err}"));
            }
            PlaybackEvent::BiliResolved { title, bvid, .. } => {
                self.emit_log(format!("  [+] {title} (BV={bvid})"));
            }
            PlaybackEvent::MediaNoEpisodes => {
                self.emit_log("  [*] 媒体详情页无 season id，不支持切集连播。");
            }
            PlaybackEvent::EpisodesUnsupportedByHost => {}
            PlaybackEvent::EpisodesLoaded {
                count,
                current_one_based,
            } => {
                self.emit_log(format!(
                    "  [*] 剧集列表 {count} 集，当前第 {current_one_based} 集（关掉主窗口后 mpv 会继续播，但切集和自动连播就没人接了）"
                ));
            }
            PlaybackEvent::EpisodesFetchFailed(err) => {
                self.emit_log(format!("  [!] 剧集列表获取失败，自动连播不可用: {err}"));
            }
            PlaybackEvent::MissingIpcForEpisodes => {
                self.emit_log(
                    "  [*] 未接入 mpv IPC 后端，已跳过剧集列表拉取（切集/自动连播不可用）。",
                );
            }
            PlaybackEvent::BiliMissingVideoUrl => {
                self.emit_log("  [!] 未提取到可播放的视频流地址");
            }
            PlaybackEvent::BiliStreamsPicked { vdesc, adesc } => {
                let audio_label = if adesc.is_empty() {
                    "普通音频"
                } else {
                    adesc.as_str()
                };
                self.emit_log(format!("  [+] 选流: {vdesc} | {audio_label}"));
            }
            PlaybackEvent::MissingYtdlp => {
                self.emit_log(
                    "  [!] 未找到 yt-dlp 可执行文件（检查 BILIYT_YTDLP_PATH、exe 同级 mpv-portable/、~/.local/bin/yt-dlp 或 PATH）",
                );
            }
            PlaybackEvent::HardwareProbeFailed(err) => {
                self.emit_log(format!("  [!] 平台硬件探测失败 ({err})，回退默认画像。"));
            }
            PlaybackEvent::DisplayProbeFallback { display_source } => {
                self.emit_log(format!(
                    "  [*] 显示器探测回退 ({display_source})，使用默认选流画像。"
                ));
            }
            PlaybackEvent::DeviceProfileReady { summary } => {
                self.emit_log(format!("  [*] 设备适配: {summary}"));
            }
            PlaybackEvent::ProxyWarning(warn) => {
                self.emit_log(format!("  [!] {warn}"));
            }
            PlaybackEvent::ProxyResolved {
                mpv_proxy_redacted,
                ytdlp_proxy_redacted,
                ..
            } => {
                if let Some(p) = mpv_proxy_redacted {
                    self.emit_log(format!("  [→] mpv 代理: {p}"));
                }
                if let Some(p) = ytdlp_proxy_redacted {
                    self.emit_log(format!("  [→] yt-dlp 代理: {p}"));
                }
            }
            PlaybackEvent::YtUsingCachedAndroid => {
                self.emit_log("  [*] 当前代理处于限流缓存期，使用 android client 解析…");
            }
            PlaybackEvent::YtFetchingInfo => {
                self.emit_log("  [*] 正在解析 YouTube 流信息并按设备配比…");
            }
            PlaybackEvent::YtBotCheckFallback { message } => {
                self.emit_log(format!(
                    "  [!] 建议更换干净代理节点：当前节点触发 YouTube 人机验证 ({message})，回退 ytdl_hook。"
                ));
            }
            PlaybackEvent::YtFetchFailedFallback { error } => {
                self.emit_log(format!(
                    "  [!] yt-dlp 预解析失败 ({error})，回退 ytdl_hook。"
                ));
            }
            PlaybackEvent::YtPickFallback { reason } => {
                self.emit_log(format!("  [*] {reason}"));
            }
            PlaybackEvent::YtThrottledSwitchingAndroid { status } => {
                self.emit_log(format!(
                    "  [!] 检测到 YouTube CDN 限流(HTTP {status})，切换 android client 重新配比…"
                ));
            }
            PlaybackEvent::YtAndroidPickFallback { reason } => {
                self.emit_log(format!("  [*] android client 回退 ytdl_hook: {reason}"));
            }
            PlaybackEvent::YtAndroidFetchFailedFallback { error } => {
                self.emit_log(format!(
                    "  [!] android client 预解析失败 ({error})，回退 ytdl_hook(android)。"
                ));
            }
            PlaybackEvent::YtProbeDone { status } => {
                self.emit_log(format!("  [*] 限流探测完成 (HTTP {status})。"));
            }
            PlaybackEvent::YtStreamsPicked {
                vdesc,
                adesc,
                sub_count,
            } => {
                let sub_hint = if sub_count == 0 {
                    String::new()
                } else {
                    format!(" | 字幕×{sub_count}")
                };
                self.emit_log(format!("  [+] 选流配比: {vdesc} | {adesc}{sub_hint}"));
            }
            PlaybackEvent::History(rec) => {
                self.emit_history(rec);
            }
            PlaybackEvent::EvictWarning(w) => {
                self.emit_log(format!("[!] {w}"));
            }
            PlaybackEvent::MissingEvictBackend => {
                self.emit_log("[*] 进程管理或 mpv IPC 后端未接入，已跳过旧 mpv 清退。");
            }
            PlaybackEvent::MpvSpawnFailed(err) => {
                self.emit_log(format!("[!] {err}"));
            }
            PlaybackEvent::MpvStarted { pid } => {
                self.emit_log(format!("[*] 已启动 mpv (pid={pid})"));
            }
            PlaybackEvent::PipeReadyWarning(warn) => {
                self.emit_log(format!("[!] {warn}"));
            }
            PlaybackEvent::MpvEarlyExit {
                code_str,
                elapsed_secs,
                summary,
            } => {
                self.emit_log(format!(
                    "[!] mpv 早期退出 (code={code_str}, elapsed={elapsed_secs:.1}s): {summary}"
                ));
            }
            PlaybackEvent::MpvWaitFailed(err) => {
                self.emit_log(format!("[!] 等待 mpv 退出失败: {err}"));
            }
            PlaybackEvent::Cancelled => {
                self.emit_log("[*] 已取消本次播放请求。");
            }
            PlaybackEvent::MediaPauseLog(msg) => {
                self.emit_log(msg);
            }
        }
    }

    fn async_emitter(&self) -> Option<Arc<dyn Fn(AsyncPlaybackEvent) + Send + Sync>> {
        let tx = self.events.clone();
        let wake = Arc::clone(&self.wake);
        let logger = self.logger.clone();
        Some(Arc::new(move |ev| {
            match ev {
                AsyncPlaybackEvent::IpcLog(msg) => {
                    logger.log("IPC", &msg);
                    let _ = tx.send(EngineEvent::Log(msg));
                }
                AsyncPlaybackEvent::MediaPauseLog(msg) => {
                    logger.log("PAUSE", &msg);
                    let _ = tx.send(EngineEvent::Log(msg));
                }
                AsyncPlaybackEvent::MpvEarlyExit {
                    code_str,
                    elapsed_secs,
                    summary,
                } => {
                    let msg = format!(
                        "[!] mpv 早期退出 (code={code_str}, elapsed={elapsed_secs:.1}s): {summary}"
                    );
                    logger.log("MPV", &msg);
                    let _ = tx.send(EngineEvent::Log(msg));
                }
                AsyncPlaybackEvent::MpvWaitFailed(err) => {
                    let msg = format!("[!] 等待 mpv 退出失败: {err}");
                    logger.log("MPV", &msg);
                    let _ = tx.send(EngineEvent::Log(msg));
                }
                AsyncPlaybackEvent::History(rec) => {
                    let (_, hm) = current_local_hms_hm();
                    let _ = tx.send(EngineEvent::History(HistoryEntry {
                        time: hm,
                        platform: rec.platform,
                        vid: rec.vid,
                        title: rec.title,
                        quality: rec.quality,
                        audio: rec.audio,
                    }));
                }
            }
            wake();
        }))
    }
}

/// 真实播放引擎（由 `PlaybackWorker` 串行独占持有，内部委托共享 [`PlaybackSession`]）。
pub struct RealPlaybackEngine {
    session: PlaybackSession,
    logger: DevLogger,
    wake: Arc<dyn Fn() + Send + Sync>,
    cancel_token: Option<CancelToken>,
}

impl RealPlaybackEngine {
    pub fn new(config: PlaybackConfig, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (session_cfg, logger, cancel_token) = config.into_session_config();
        Self {
            session: PlaybackSession::new(session_cfg),
            logger,
            wake: Arc::new(wake),
            cancel_token,
        }
    }

    /// 读取当前剧集协调器快照（无 `mpv_ipc` 后端时返回 `None`）。
    pub fn episode_snapshot(&self) -> Option<EpisodeSnapshot> {
        self.session.episode_snapshot()
    }

    /// 供测试或诊断查看当前会话是否已缓存 WBI keys。
    pub fn has_cached_wbi_keys(&self) -> bool {
        self.session.has_cached_wbi_keys()
    }

    fn make_sink<'a>(&self, events: &'a Sender<EngineEvent>) -> AppPlaybackSink<'a> {
        AppPlaybackSink {
            events,
            wake: Arc::clone(&self.wake),
            logger: self.logger.clone(),
        }
    }

    #[cfg(test)]
    fn ensure_prepared_config_with_fallback(
        &mut self,
        events: &Sender<EngineEvent>,
        fallback_dir: impl FnOnce() -> PathBuf,
    ) -> Option<biliyt_runtime::playback::PreparedRuntimeConfig> {
        let mut sink = self.make_sink(events);
        self.session
            .ensure_prepared_config_with_fallback(&mut sink, fallback_dir)
    }

    #[cfg(test)]
    fn resolve_device_probe(&self, events: &Sender<EngineEvent>) -> HardwareProbeReport {
        let mut sink = self.make_sink(events);
        self.session.resolve_device_probe(&mut sink)
    }
}

impl PlaybackEngine for RealPlaybackEngine {
    fn play(&mut self, link: &MatchedLink, events: &Sender<EngineEvent>) {
        let mut sink = self.make_sink(events);
        let _ = self.session.play(link, &mut sink);
    }

    fn play_with_page_paused(
        &mut self,
        link: &MatchedLink,
        page_paused: &PagePausedFlag,
        events: &Sender<EngineEvent>,
    ) {
        let mut sink = self.make_sink(events);
        let _ = self
            .session
            .play_with_page_paused(link, page_paused, &mut sink);
    }

    fn update_sessdata(&mut self, sessdata: &Sessdata) {
        self.session.update_sessdata(sessdata);
    }

    fn cancel_token(&self) -> Option<CancelToken> {
        self.cancel_token.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::mpsc;

    use biliyt_core::yt::DeviceProfile;
    use biliyt_platform::{HardwareProbe, PlatformError, PlatformResult};
    use biliyt_runtime::env_store::resolve_config_dir;

    struct FakeHardwareProbe {
        result: Result<HardwareProbeReport, String>,
    }

    impl HardwareProbe for FakeHardwareProbe {
        fn probe(&self, _force_fallback: bool) -> PlatformResult<HardwareProbeReport> {
            self.result.clone().map_err(PlatformError::Other)
        }
    }

    #[test]
    fn config_dir_pointing_to_empty_user_dir_still_uses_fallback_mpv_source() {
        let unique = format!(
            "biliyt-empty-user-cfg-{}-{}",
            std::process::id(),
            system_now_secs() as u64
        );
        let empty_user_dir = std::env::temp_dir().join(&unique);
        let runtime_out = std::env::temp_dir().join(format!("{unique}-runtime"));
        fs::create_dir_all(&empty_user_dir).unwrap();

        let bundle = PlatformBundle {
            config_dir: Some(empty_user_dir.clone()),
            ..PlatformBundle::unavailable()
        };
        let mut cfg = PlaybackConfig::production(bundle, DevLogger::disabled());
        cfg.source_config_dir = None;
        cfg.runtime_config_dir_override = Some(runtime_out.clone());

        // 1) 确认 mpv 配置源只走 resolve_config_dir(None) 兜底，绝不取空的 bundle.config_dir
        let resolved_source = resolve_mpv_source_config_dir(cfg.source_config_dir.as_deref());
        assert_eq!(resolved_source, resolve_config_dir(None));
        assert_ne!(resolved_source, empty_user_dir);

        // 2) 用真实仓库 rust/config 作为兜底目录，验证 bundle.config_dir 指向空目录时合并仍成功
        let repo_rust_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config");
        assert!(repo_rust_config.join("mpv-common.conf").is_file());
        let mut engine = RealPlaybackEngine::new(cfg, || {});
        let (tx, rx) = mpsc::channel();
        let prepared =
            engine.ensure_prepared_config_with_fallback(&tx, || repo_rust_config.clone());
        assert!(
            prepared.is_some(),
            "ensure_prepared_config failed when bundle.config_dir was empty: {:?}",
            rx.try_iter().collect::<Vec<_>>()
        );
        assert!(prepared.unwrap().dir.join("mpv.conf").is_file());

        let _ = fs::remove_dir_all(&empty_user_dir);
        let _ = fs::remove_dir_all(&runtime_out);
    }

    #[test]
    fn hardware_probe_resolution_respects_boolean_contract_and_priority() {
        // 1) display_is_fallback=true 且文案不含关键词 -> 直接认布尔契约，不靠文案猜
        let fb_backend = Arc::new(FakeHardwareProbe {
            result: Ok(HardwareProbeReport {
                profile: DeviceProfile::from_hardware(1920, 1080, 60, Vec::new()),
                display_source: "custom-no-display".to_string(),
                gpu_source: "none".to_string(),
                display_is_fallback: true,
                notes: vec!["no display".to_string()],
            }),
        });
        let engine_fb = RealPlaybackEngine::new(
            PlaybackConfig::production(
                PlatformBundle {
                    hardware: Some(fb_backend),
                    ..PlatformBundle::unavailable()
                },
                DevLogger::disabled(),
            ),
            || {},
        );
        let (tx, _rx) = mpsc::channel();
        let fb_rep = engine_fb.resolve_device_probe(&tx);
        assert!(fb_rep.display_is_fallback);

        // 2) display_is_fallback=false 但文案含「默认」（例如 Linux DRM 的「刷新率默认 60Hz」）
        // -> 保持 display_is_fallback == false，不误判回退，且保留原始 display_source 文案
        let hw_backend = Arc::new(FakeHardwareProbe {
            result: Ok(HardwareProbeReport {
                profile: DeviceProfile::from_hardware(
                    3840,
                    2160,
                    120,
                    vec!["NVIDIA RTX 4090".into()],
                ),
                display_source: "drm:card0-DP-1/modes（刷新率默认 60Hz）".to_string(),
                gpu_source: "lspci".to_string(),
                display_is_fallback: false,
                notes: Vec::new(),
            }),
        });
        let bundle_with_hw = PlatformBundle {
            hardware: Some(hw_backend),
            ..PlatformBundle::unavailable()
        };
        let cfg_hw = PlaybackConfig::production(bundle_with_hw.clone(), DevLogger::disabled());
        let engine_hw = RealPlaybackEngine::new(cfg_hw, || {});
        let rep = engine_hw.resolve_device_probe(&tx);
        assert!(!rep.display_is_fallback);
        assert_eq!(
            rep.display_source,
            "drm:card0-DP-1/modes（刷新率默认 60Hz）"
        );
        assert_eq!(
            (
                rep.profile.width,
                rep.profile.height,
                rep.profile.refresh_hz
            ),
            (3840, 2160, 120)
        );

        // 3) 优先级：probe_override 优先于 bundle.hardware
        let mut cfg_override = PlaybackConfig::production(bundle_with_hw, DevLogger::disabled());
        cfg_override.probe_override = Some(HardwareProbeReport {
            profile: DeviceProfile::from_hardware(1280, 720, 60, Vec::new()),
            display_source: "test-override".to_string(),
            gpu_source: "test-override".to_string(),
            display_is_fallback: false,
            notes: Vec::new(),
        });
        let engine_override = RealPlaybackEngine::new(cfg_override, || {});
        let rep_override = engine_override.resolve_device_probe(&tx);
        assert!(!rep_override.display_is_fallback);
        assert_eq!(
            (rep_override.profile.width, rep_override.profile.height),
            (1280, 720)
        );

        // 4) bundle.hardware 报错时安全降级为回退态并记录日志
        let bundle_err = PlatformBundle {
            hardware: Some(Arc::new(FakeHardwareProbe {
                result: Err("drm read failed".to_string()),
            })),
            ..PlatformBundle::unavailable()
        };
        let engine_err = RealPlaybackEngine::new(
            PlaybackConfig::production(bundle_err, DevLogger::disabled()),
            || {},
        );
        let (tx_err, rx_err) = mpsc::channel();
        let rep_err = engine_err.resolve_device_probe(&tx_err);
        assert!(rep_err.display_is_fallback);
        assert!(rx_err
            .try_iter()
            .any(|ev| matches!(ev, EngineEvent::Log(s) if s.contains("drm read failed"))));
    }
}
