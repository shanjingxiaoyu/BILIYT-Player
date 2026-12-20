//! 真实播放引擎：把 `biliyt-cli/src/play.rs` 的取流编排改写为 GUI 会话级事件形态。
//!
//! > **过渡形态说明（迁移债登记，见 T09 报告 §4.4）**：
//! > 本模块暂时依赖 `biliyt-cli` 的库接口（`config_merge::prepare_runtime_config_dir`、
//! > `deps::platform_mpv_conf_name`、`env_store` 的路径/可执行文件发现与 loopback 校验、
//! > `probe` 的设备探测与覆盖）。当前 `biliyt-cli` 兼任共享运行时，等 T10/T13 平台后端
//! > 落地后，需连同 `play.rs` 与本模块的播放编排一起抽到 `biliyt-runtime` 或接回平台 trait；
//! > 本单不假装已消除该重复。
//!
//! 对照来源：
//! - 整体流程：`rust/crates/biliyt-cli/src/play.rs`（T08 已修复限流缓存顺序，严格沿用）
//! - 剧集/历史/鉴权语义：`legacy/bili_yt_player.pyw` 的 `_setup_episodes` / `_play_dash` /
//!   `_play_bili_id` / `_play_yt`
//! - 协调器契约：`biliyt-platform::controller`（T09 冻结）
//!
//! 硬红线：
//! - 凭证绝不落盘：SESSDATA 只通过 `core` 组装 `--http-header-fields`，绝无 `--cookies-file`，
//!   不打印、不回显任何 `SESSDATA` 明文。
//! - 日志开关接线：`MpvLaunch.log_file` 仅取 `DevLogger::mpv_log_file()`（Release 为 `None`，红线 22）。
//! - 起播不阻塞：`MpvProcess::spawn` 后立即把进程交给监控线程 `wait()`，30s 内异常退出回投日志。
//! - 绝不自写平台杀进程代码：清退旧 mpv 仅在 `process_guard` + `mpv_ipc` 同时在场时走
//!   `biliyt_platform::evict_previous_mpv`，否则跳过并记一条日志。

use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biliyt_cli::config_merge::prepare_runtime_config_dir;
use biliyt_cli::deps::platform_mpv_conf_name;
use biliyt_cli::env_store::{
    discover_mpv_executable, resolve_config_dir, resolve_ipc_path, resolve_lua_script_for_config,
    resolve_ytdlp_executable, validate_loopback_base_url,
};
use biliyt_cli::probe::{
    apply_max_height_override, is_fallback_display_source, probe_device, ProbeReport,
};
use biliyt_core::api::pick_streams_from_result;
use biliyt_core::episode::Episode;
use biliyt_core::link::{LinkKind, MatchedLink};
use biliyt_core::mpv::{redact_proxy_url, MpvLaunch, MpvMode};
use biliyt_core::proxy::{pick_env_proxy, probe_ports_with, resolve as resolve_proxy_core};
use biliyt_core::throttle::{plan_probe_range_from_fmt, ProxyKey, ThrottleCache};
use biliyt_core::yt::{build_ytdl_format, pick_yt_streams, YtPickResult};
use biliyt_net::{
    BiliClient, BiliClientConfig, BiliNetError, MpvProcess, YtProbeClient, YtProbeConfig,
    YtdlpError, YtdlpRunner,
};
use biliyt_platform::{
    evict_previous_mpv, format_evict_warning, format_pipe_ready_warning, resolve_proxy_with,
    wait_pipe_ready, Clock, CoordinatorTimeouts, EpisodeController, EpisodeSnapshot,
    HardwareProbeReport, ResolvedEpisodeStream, Sessdata, SwitchOutcome, SystemClock, WorkerHandle,
};

use crate::app::SessdataVerifier;
use crate::dev_log::DevLogger;
use crate::engine::{EngineEvent, PlaybackEngine};
use crate::platform_bundle::PlatformBundle;
use crate::state::{current_local_hms_hm, HistoryEntry};

const ANDROID_CLIENT_ARGS: [&str; 2] = ["--extractor-args", "youtube:player_client=android"];

/// 构造基于 `BiliClient::init_session` 的生产态登录态验证器（惰性创建客户端，仅在扫码成功后调用）。
pub fn build_bili_sessdata_verifier(api_base: Option<String>) -> SessdataVerifier {
    Arc::new(move |sessdata: &Sessdata| {
        if sessdata.is_empty() {
            return Err("SESSDATA 为空".to_string());
        }
        let mut cfg = BiliClientConfig::default();
        if let Some(base) = api_base.as_deref().filter(|s| !s.trim().is_empty()) {
            cfg.base_url = validate_loopback_base_url(base, "BILIYT_API_BASE")?;
        }
        let client = BiliClient::new(cfg).map_err(|e| e.to_string())?;
        client
            .init_session(sessdata.expose())
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

/// 可注入的环境变量读取函数类型（隔离宿主代理环境以便确定性测试）。
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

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
    /// 显式源配置目录覆盖（`None` 时走 CLI `resolve_config_dir(None)` 兜底；
    /// `bundle.config_dir` 是用户数据目录如 `~/.config/BiliYTPlayer`，不放 `mpv-common.conf`）。
    pub source_config_dir: Option<PathBuf>,
    /// 显式运行时合并配置输出目录覆盖（测试隔离用）。
    pub runtime_config_dir_override: Option<PathBuf>,
    /// 显式 IPC 端点覆盖（`None` 时优先 `bundle.mpv_ipc.endpoint()`，否则 CLI 默认）。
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
    pub probe_override: Option<ProbeReport>,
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
        }
    }
}

#[derive(Clone)]
struct EpisodeCtx {
    client: Arc<BiliClient>,
    sessdata: Sessdata,
    img_key: Option<String>,
    sub_key: Option<String>,
    pgc: bool,
}

#[derive(Clone)]
struct PreparedRuntimeConfig {
    dir: PathBuf,
    lua_script: Option<String>,
}

struct TrackedMpv {
    pid: u32,
    /// 下一次起播主动清退前先置 `true`，避免旧监控线程把主动清退误报成异常早期退出。
    evicted: Arc<AtomicBool>,
}

/// 真实播放引擎（由 `PlaybackWorker` 串行独占持有）。
pub struct RealPlaybackEngine {
    config: PlaybackConfig,
    wake: Arc<dyn Fn() + Send + Sync>,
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
}

impl RealPlaybackEngine {
    pub fn new(config: PlaybackConfig, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let initial_sessdata = config.initial_sessdata.clone();
        Self {
            config,
            wake: Arc::new(wake),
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
        }
    }

    /// 读取当前剧集协调器快照（无 `mpv_ipc` 后端时返回 `None`）。
    pub fn episode_snapshot(&self) -> Option<EpisodeSnapshot> {
        self.episode_controller.as_ref().map(|c| c.snapshot())
    }

    /// 供测试或诊断查看当前会话是否已缓存 WBI keys。
    pub fn has_cached_wbi_keys(&self) -> bool {
        self.wbi_keys.is_some()
    }

    /// 清空当前剧集上下文（播 MD 或 YouTube 前必调，红线 20）。
    fn clear_episodes(&self) {
        if let Some(ctrl) = self.episode_controller.as_ref() {
            ctrl.clear_episodes();
        }
    }

    /// 按需创建 `EpisodeController` 并**只启动一次** IPC 事件监听线程（T09 非幂等契约）。
    fn ensure_episode_controller(&mut self, events: &Sender<EngineEvent>) {
        if self.episode_controller.is_some() {
            return;
        }
        let Some(ipc) = self.config.bundle.mpv_ipc.clone() else {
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

        let tx = events.clone();
        let wake = Arc::clone(&self.wake);
        let logger = self.config.logger.clone();
        let handle = controller.start_ipc_monitor(move |outcome| {
            handle_switch_outcome(outcome, &tx, &logger);
            wake();
        });

        self.episode_controller = Some(controller);
        self.ipc_monitor_handle = Some(handle);
    }

    fn emit_log(&self, events: &Sender<EngineEvent>, msg: impl Into<String>) {
        let s = msg.into();
        self.config.logger.log("PLAY", &s);
        let _ = events.send(EngineEvent::Log(s));
        (self.wake)();
    }

    fn emit_history(
        &self,
        events: &Sender<EngineEvent>,
        platform: &str,
        vid: &str,
        title: &str,
        quality: &str,
        audio: &str,
    ) {
        let (_, hm) = current_local_hms_hm();
        let _ = events.send(EngineEvent::History(HistoryEntry {
            time: hm,
            platform: platform.to_string(),
            vid: vid.to_string(),
            title: title.to_string(),
            quality: quality.to_string(),
            audio: audio.to_string(),
        }));
        (self.wake)();
    }

    /// 准备并缓存 mpv 运行时配置目录（整个会话只合并一次）。
    fn ensure_prepared_config(
        &mut self,
        events: &Sender<EngineEvent>,
    ) -> Option<PreparedRuntimeConfig> {
        self.ensure_prepared_config_with_fallback(events, || resolve_config_dir(None))
    }

    fn ensure_prepared_config_with_fallback(
        &mut self,
        events: &Sender<EngineEvent>,
        fallback_dir: impl FnOnce() -> PathBuf,
    ) -> Option<PreparedRuntimeConfig> {
        if let Some(cached) = self.prepared_config.clone() {
            return Some(cached);
        }

        // 仅认显式 source_config_dir 与 CLI resolve_config_dir(None) 兜底：
        // bundle.config_dir 是用户数据目录（放 .env 与开发日志），不含 mpv-common.conf。
        let source_dir = resolve_mpv_source_config_dir_with(
            self.config.source_config_dir.as_deref(),
            fallback_dir,
        );

        let prepared = match prepare_runtime_config_dir(
            &source_dir,
            platform_mpv_conf_name(),
            self.config.runtime_config_dir_override.as_deref(),
        ) {
            Ok(p) => p,
            Err(err) => {
                self.emit_log(events, format!("[!] 准备 mpv 运行时配置失败: {err}"));
                return None;
            }
        };

        if prepared.used_existing_mpv_conf {
            self.emit_log(
                events,
                format!(
                    "[*] 检测到已有 mpv.conf，沿用配置目录: {}",
                    prepared.dir.display()
                ),
            );
        } else {
            self.emit_log(
                events,
                format!(
                    "[*] 已合并 mpv-common.conf + {} → {}/mpv.conf",
                    platform_mpv_conf_name(),
                    prepared.dir.display()
                ),
            );
        }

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

    fn resolve_ipc(&self) -> String {
        if let Some(explicit) = self.config.ipc_path.as_deref().filter(|s| !s.is_empty()) {
            return explicit.to_string();
        }
        if let Some(ipc) = self.config.bundle.mpv_ipc.as_ref() {
            return ipc.endpoint().to_string();
        }
        resolve_ipc_path(None)
    }

    fn ensure_bili_client(&mut self, events: &Sender<EngineEvent>) -> Option<Arc<BiliClient>> {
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
            match validate_loopback_base_url(base, "BILIYT_API_BASE") {
                Ok(valid) => cfg.base_url = valid,
                Err(msg) => {
                    self.emit_log(events, format!("[!] {msg}"));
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
                self.emit_log(events, format!("[!] 创建 B 站客户端失败: {err}"));
                None
            }
        }
    }

    /// 复用或初始化 WBI keys（登录态更新时缓存已失效）。
    /// - 鉴权无效（`BiliNetError::Api`）明确提示重新登录，但不删 `.env`；
    /// - 网络异常明确提示登录态已保留。
    fn ensure_bili_session(
        &mut self,
        events: &Sender<EngineEvent>,
    ) -> Option<(Arc<BiliClient>, String, String)> {
        let client = self.ensure_bili_client(events)?;
        if let Some((img, sub)) = self.wbi_keys.clone() {
            return Some((client, img, sub));
        }
        match client.init_session(self.sessdata.expose()) {
            Ok((img, sub)) => {
                self.wbi_keys = Some((img.clone(), sub.clone()));
                Some((client, img, sub))
            }
            Err(BiliNetError::Api(err)) => {
                self.emit_log(
                    events,
                    format!("[!] B 站登录态无效或已过期，请点击「重新登录」重新扫码（{err}）。"),
                );
                None
            }
            Err(err) => {
                self.emit_log(
                    events,
                    format!("[!] B 站 API 网络异常，登录态已保留: {err}"),
                );
                None
            }
        }
    }

    /// 清退旧 mpv、暂停浏览器媒体、非阻塞起播、管道就绪校验并挂早期退出监控。
    fn launch_mpv_non_blocking(
        &mut self,
        mpv_exe: &Path,
        mut launch: MpvLaunch,
        events: &Sender<EngineEvent>,
    ) {
        // 日志开关接线：Release 为 None，仅开发态或显式开启时填 Some（红线 22）
        launch.log_file = self
            .config
            .logger
            .mpv_log_file()
            .map(|p| p.to_string_lossy().into_owned());

        // 1. 清退前先摘除跟踪引用并标记为「主动清退」（防监控线程误报）
        let tracked_pid = self.current_mpv.take().map(|t| {
            t.evicted.store(true, Ordering::Release);
            t.pid
        });

        match (
            self.config.bundle.process_guard.as_ref(),
            self.config.bundle.mpv_ipc.as_ref(),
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
                    self.emit_log(events, format!("[!] {w}"));
                }
                if let Some(warn) = format_evict_warning(&report) {
                    self.emit_log(events, format!("[!] {warn}"));
                }
            }
            _ => {
                if !self.missing_evict_backend_logged {
                    self.missing_evict_backend_logged = true;
                    self.emit_log(
                        events,
                        "[*] 进程管理或 mpv IPC 后端未接入，已跳过旧 mpv 清退。",
                    );
                }
            }
        }

        // 2. 尝试暂停浏览器媒体（失败静默）
        if let Some(pause) = self.config.bundle.media_pause.as_ref() {
            let _ = pause.pause_browser_media();
        }

        // 3. 启动 mpv（不阻塞等待退出）
        let proc = match MpvProcess::spawn(&launch) {
            Ok(p) => p,
            Err(err) => {
                self.emit_log(events, format!("[!] {err}"));
                return;
            }
        };
        let pid = proc.pid();
        let evicted = Arc::new(AtomicBool::new(false));
        self.current_mpv = Some(TrackedMpv {
            pid,
            evicted: Arc::clone(&evicted),
        });
        self.emit_log(events, format!("[*] 已启动 mpv (pid={pid})"));

        // 4. 起播后验证 IPC 管道就绪（未就绪必须警告，红线 13）
        if let Some(ipc) = self.config.bundle.mpv_ipc.as_ref() {
            let ready = wait_pipe_ready(&**ipc, &*self.config.clock, &self.config.timeouts);
            if let Some(warn) = format_pipe_ready_warning(&ready) {
                self.emit_log(events, format!("[!] {warn}"));
            }
        }

        // 5. 把 MpvProcess 移交监控线程 wait()，30 秒内非零异常退出回投 GUI 日志（红线 22）
        let tx = events.clone();
        let wake = Arc::clone(&self.wake);
        let logger = self.config.logger.clone();
        let _ = thread::Builder::new()
            .name("biliyt-mpv-monitor".to_string())
            .spawn(move || match proc.wait() {
                Ok(exit) => {
                    if !evicted.load(Ordering::Acquire) {
                        if let Some(report) = exit.early_exit {
                            let msg = format!(
                                "[!] mpv 早期退出 (code={}, elapsed={:.1}s): {}",
                                report.code_str, exit.elapsed_secs, report.summary
                            );
                            logger.log("MPV", &msg);
                            let _ = tx.send(EngineEvent::Log(msg));
                            wake();
                        }
                    }
                }
                Err(err) => {
                    if !evicted.load(Ordering::Acquire) {
                        let msg = format!("[!] 等待 mpv 退出失败: {err}");
                        logger.log("MPV", &msg);
                        let _ = tx.send(EngineEvent::Log(msg));
                        wake();
                    }
                }
            });
    }

    fn play_bili(
        &mut self,
        mpv_exe: &Path,
        cfg: &PreparedRuntimeConfig,
        ipc: String,
        link: &MatchedLink,
        events: &Sender<EngineEvent>,
    ) {
        // 播任何新 B 站视频前先清旧剧集上下文（对齐 legacy P0-1）
        self.clear_episodes();

        if self.sessdata.is_empty() {
            self.emit_log(
                events,
                "[!] 当前未登录 B 站（缺少 SESSDATA），请先点击「重新登录」完成扫码。",
            );
            return;
        }

        let Some((client, img_key, sub_key)) = self.ensure_bili_session(events) else {
            return;
        };
        let sd = self.sessdata.expose().to_string();

        // 1) 按类型解析 BV / EP / SS / MD（对照 biliyt-cli/src/play.rs）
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
                        self.emit_log(events, format!("  [!] {err}"));
                        return;
                    }
                }
            }
            LinkKind::Episode => {
                let Ok(ep_id) = link.id.parse::<i64>() else {
                    self.emit_log(events, format!("  [!] 无效 EP ID: {}", link.id));
                    return;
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
                        self.emit_log(events, format!("  [!] {err}"));
                        return;
                    }
                }
            }
            LinkKind::Season => {
                let Ok(ss_id) = link.id.parse::<i64>() else {
                    self.emit_log(events, format!("  [!] 无效 SS ID: {}", link.id));
                    return;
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
                        self.emit_log(events, format!("  [!] {err}"));
                        return;
                    }
                }
            }
            LinkKind::Media => {
                let Ok(md_id) = link.id.parse::<i64>() else {
                    self.emit_log(events, format!("  [!] 无效 MD ID: {}", link.id));
                    return;
                };
                match client.resolve_md(&sd, md_id) {
                    Ok((bv, cid, title)) => {
                        (bv, cid, title, true, "媒体详情", format!("md{md_id}"), None)
                    }
                    Err(err) => {
                        self.emit_log(events, format!("  [!] {err}"));
                        return;
                    }
                }
            }
            LinkKind::Youtube => return,
        };

        self.emit_log(events, format!("  [+] {title} (BV={bvid})"));

        // 2) 剧集列表（有 mpv_ipc 时拉取并注入 EpisodeController；无后端则跳过省请求并明说）
        match ep_source {
            None => {
                self.emit_log(events, "  [*] 媒体详情页无 season id，不支持切集连播。");
            }
            Some(src) => {
                if let Some(ctrl) = self.episode_controller.as_ref() {
                    let eps_res = match src {
                        EpSource::Bili(bv) => client.fetch_episode_list_bili(&sd, &bv),
                        EpSource::Season { is_ep, id } => {
                            client.fetch_episode_list_season(&sd, is_ep, id)
                        }
                    };
                    match eps_res {
                        Ok(eps) => {
                            let idx = eps.iter().position(|e| e.cid == cid).unwrap_or(0);
                            let len = eps.len();
                            let ctx = EpisodeCtx {
                                client: Arc::clone(&client),
                                sessdata: self.sessdata.clone(),
                                img_key: Some(img_key.clone()),
                                sub_key: Some(sub_key.clone()),
                                pgc: is_pgc,
                            };
                            ctrl.set_episodes(eps, idx as i64, Some(ctx));
                            self.emit_log(
                                events,
                                format!("  [*] 剧集列表 {len} 集，当前第 {} 集", idx + 1),
                            );
                        }
                        Err(err) => {
                            self.emit_log(
                                events,
                                format!("  [!] 剧集列表获取失败，自动连播不可用: {err}"),
                            );
                        }
                    }
                } else if !self.missing_ipc_episode_logged {
                    self.missing_ipc_episode_logged = true;
                    self.emit_log(
                        events,
                        "  [*] 未接入 mpv IPC 后端，已跳过剧集列表拉取（切集/自动连播不可用）。",
                    );
                }
            }
        }

        // 3) playurl（番剧走 PGC API）
        let playurl_res = if is_pgc {
            client.get_playurl_pgc(&sd, &bvid, cid)
        } else {
            client.get_playurl(&sd, &bvid, cid, &img_key, &sub_key)
        };
        let result_json = match playurl_res {
            Ok(v) => v,
            Err(err) => {
                self.emit_log(events, format!("  [!] {err}"));
                return;
            }
        };

        // 4) core 选流 + 记历史 + 非阻塞起播
        let picked = match pick_streams_from_result(&result_json) {
            Ok(p) => p,
            Err(err) => {
                self.emit_log(events, format!("  [!] {err}"));
                return;
            }
        };
        let Some(video_url) = picked.video_url.filter(|s| !s.is_empty()) else {
            self.emit_log(events, "  [!] 未提取到可播放的视频流地址");
            return;
        };
        let audio_label = if picked.adesc.is_empty() {
            "普通音频".to_string()
        } else {
            picked.adesc.clone()
        };
        self.emit_log(
            events,
            format!("  [+] 选流: {} | {}", picked.vdesc, audio_label),
        );
        self.emit_history(
            events,
            platform,
            &vid_label,
            &title,
            &picked.vdesc,
            &audio_label,
        );

        let launch = MpvLaunch {
            player: mpv_exe.to_string_lossy().into_owned(),
            url: video_url,
            title,
            config_dir: cfg.dir.to_string_lossy().into_owned(),
            ipc,
            log_file: None,
            lua_script: cfg.lua_script.clone(),
            mode: MpvMode::BiliDirect {
                sessdata: sd,
                audio_url: picked.audio_url,
            },
        };
        self.launch_mpv_non_blocking(mpv_exe, launch, events);
    }

    fn resolve_youtube_proxy(
        &self,
        events: &Sender<EngineEvent>,
    ) -> (Option<String>, Option<String>) {
        let disable = self.config.no_proxy
            || (self.config.get_env)("BILIYT_NO_PROXY")
                .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
                .unwrap_or(false);
        if disable {
            return (None, None);
        }

        if let Some(explicit) = self
            .config
            .proxy_override
            .clone()
            .or_else(|| (self.config.get_env)("BILIYT_PROXY"))
            .filter(|s| !s.trim().is_empty())
        {
            return resolve_proxy_core(Some(explicit), |host| {
                probe_ports_with(host, can_connect_tcp)
            });
        }

        if let Some(sys) = self.config.bundle.system_proxy.as_ref() {
            let resolved =
                resolve_proxy_with(&**sys, |k| (self.config.get_env)(k), can_connect_tcp);
            for warn in resolved.warnings {
                self.emit_log(events, format!("  [!] {warn}"));
            }
            return (resolved.mpv_proxy, resolved.ytdlp_proxy);
        }

        let env_raw = pick_env_proxy(|k| (self.config.get_env)(k));
        resolve_proxy_core(env_raw, |host| probe_ports_with(host, can_connect_tcp))
    }

    fn resolve_device_probe(&self, events: &Sender<EngineEvent>) -> ProbeReport {
        if let Some(override_rep) = self.config.probe_override.clone() {
            return override_rep;
        }
        if let Some(hw) = self.config.bundle.hardware.as_ref() {
            match hw.probe(self.config.force_probe_fallback) {
                Ok(report) => return adapt_hardware_probe_report(report),
                Err(err) => {
                    self.emit_log(
                        events,
                        format!("  [!] 平台硬件探测失败 ({err})，回退默认画像。"),
                    );
                    return adapt_hardware_probe_report(HardwareProbeReport::fallback(
                        err.to_string(),
                    ));
                }
            }
        }
        probe_device(self.config.force_probe_fallback)
    }

    fn play_youtube(
        &mut self,
        mpv_exe: &Path,
        cfg: &PreparedRuntimeConfig,
        ipc: String,
        yt_id: &str,
        events: &Sender<EngineEvent>,
    ) {
        // 红线 20：播 YouTube 前必须清空上一部 B 站视频的剧集上下文
        self.clear_episodes();

        let Some(ytdlp_exe) = resolve_ytdlp_executable(self.config.ytdlp_path.as_deref()) else {
            self.emit_log(
                events,
                "  [!] 未找到 yt-dlp 可执行文件（检查 BILIYT_YTDLP_PATH、exe 同级 mpv-portable/、~/.local/bin/yt-dlp 或 PATH）",
            );
            return;
        };

        let page_url = format!("https://www.youtube.com/watch?v={yt_id}");
        let probe = self.resolve_device_probe(events);
        let mut profile = probe.profile.clone();
        if probe.is_display_fallback() {
            self.emit_log(
                events,
                format!(
                    "  [*] 显示器探测回退 ({})，使用默认选流画像。",
                    probe.display_source
                ),
            );
        }
        if let Some(max_h) = self.config.max_height {
            apply_max_height_override(&mut profile, max_h);
        }
        let ytdl_fmt = build_ytdl_format(&profile);
        self.emit_log(events, format!("  [*] 设备适配: {}", profile.summary));

        let (mpv_proxy, ytdlp_proxy) = self.resolve_youtube_proxy(events);
        if let Some(p) = &mpv_proxy {
            self.emit_log(events, format!("  [→] mpv 代理: {}", redact_proxy_url(p)));
        }
        if let Some(p) = &ytdlp_proxy {
            if ytdlp_proxy != mpv_proxy {
                self.emit_log(
                    events,
                    format!("  [→] yt-dlp 代理: {}", redact_proxy_url(p)),
                );
            }
        }

        let runner = YtdlpRunner::new(&ytdlp_exe);
        let proxy_key = ProxyKey::new(ytdlp_proxy.as_deref(), mpv_proxy.as_deref());
        let fallback_launch = |title: String, force_android: bool| MpvLaunch {
            player: mpv_exe.to_string_lossy().into_owned(),
            url: page_url.clone(),
            title,
            config_dir: cfg.dir.to_string_lossy().into_owned(),
            ipc: ipc.clone(),
            log_file: None,
            lua_script: cfg.lua_script.clone(),
            mode: MpvMode::YoutubeYtdl {
                ytdlp_path: ytdlp_exe.to_string_lossy().into_owned(),
                ytdl_format: ytdl_fmt.clone(),
                http_proxy: mpv_proxy.clone(),
                ytdlp_proxy: ytdlp_proxy.clone(),
                force_android,
            },
        };

        // 严格沿用 T08 修复顺序：先查会话级限流缓存
        let now = (self.config.now_secs)();
        let cached_throttled = self.throttle_cache.lookup(&proxy_key, now);
        let force_android_init = cached_throttled == Some(true);
        let first_extra: &[&str] = if force_android_init {
            self.emit_log(
                events,
                "  [*] 当前代理处于限流缓存期，使用 android client 解析…",
            );
            &ANDROID_CLIENT_ARGS
        } else {
            self.emit_log(events, "  [*] 正在解析 YouTube 流信息并按设备配比…");
            &[]
        };

        let info = match runner.fetch_json(&page_url, ytdlp_proxy.as_deref(), first_extra) {
            Ok(v) => v,
            Err(YtdlpError::BotCheck { message }) => {
                self.emit_log(
                    events,
                    format!(
                        "  [!] 建议更换干净代理节点：当前节点触发 YouTube 人机验证 ({message})，回退 ytdl_hook。"
                    ),
                );
                let launch = fallback_launch(page_url.clone(), force_android_init);
                self.launch_mpv_non_blocking(mpv_exe, launch, events);
                return;
            }
            Err(err) => {
                self.emit_log(
                    events,
                    format!("  [!] yt-dlp 预解析失败 ({err})，回退 ytdl_hook。"),
                );
                let launch = fallback_launch(page_url.clone(), force_android_init);
                self.launch_mpv_non_blocking(mpv_exe, launch, events);
                return;
            }
        };

        let mut picked = match pick_yt_streams(&info, &profile) {
            YtPickResult::FallbackYtdl { reason, title } => {
                self.emit_log(events, format!("  [*] {reason}"));
                let t = if title.is_empty() {
                    page_url.clone()
                } else {
                    title
                };
                let launch = fallback_launch(t, force_android_init);
                self.launch_mpv_non_blocking(mpv_exe, launch, events);
                return;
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
                        self.emit_log(
                            events,
                            format!(
                                "  [!] 检测到 YouTube CDN 限流(HTTP {status})，切换 android client 重新配比…"
                            ),
                        );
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
                                    self.emit_log(
                                        events,
                                        format!("  [*] android client 回退 ytdl_hook: {reason}"),
                                    );
                                    let t = if title.is_empty() {
                                        picked.title.clone()
                                    } else {
                                        title
                                    };
                                    let launch = fallback_launch(t, true);
                                    self.launch_mpv_non_blocking(mpv_exe, launch, events);
                                    return;
                                }
                            },
                            Err(err) => {
                                self.emit_log(
                                    events,
                                    format!(
                                        "  [!] android client 预解析失败 ({err})，回退 ytdl_hook(android)。"
                                    ),
                                );
                                let launch = fallback_launch(picked.title.clone(), true);
                                self.launch_mpv_non_blocking(mpv_exe, launch, events);
                                return;
                            }
                        }
                    } else if status != 0 {
                        self.emit_log(events, format!("  [*] 限流探测完成 (HTTP {status})。"));
                    }
                }
            }
        }

        let sub_hint = if picked.sub_urls.is_empty() {
            String::new()
        } else {
            format!(" | 字幕×{}", picked.sub_urls.len())
        };
        let title = if picked.title.is_empty() {
            page_url.clone()
        } else {
            picked.title
        };
        self.emit_log(
            events,
            format!(
                "  [+] 选流配比: {} | {}{}",
                picked.vdesc, picked.adesc, sub_hint
            ),
        );
        self.emit_history(
            events,
            "YouTube",
            yt_id,
            &title,
            &picked.vdesc,
            &picked.adesc,
        );

        let launch = MpvLaunch {
            player: mpv_exe.to_string_lossy().into_owned(),
            url: picked.video_url,
            title,
            config_dir: cfg.dir.to_string_lossy().into_owned(),
            ipc,
            log_file: None,
            lua_script: cfg.lua_script.clone(),
            mode: MpvMode::YoutubeDirect {
                http_proxy: mpv_proxy,
                http_headers: picked.http_headers,
                audio_url: picked.audio_url,
                sub_urls: picked.sub_urls,
            },
        };
        self.launch_mpv_non_blocking(mpv_exe, launch, events);
    }
}

impl PlaybackEngine for RealPlaybackEngine {
    fn play(&mut self, link: &MatchedLink, events: &Sender<EngineEvent>) {
        // 首次有 mpv_ipc 后端时启动 IPC 监听（全局仅启动一次）
        self.ensure_episode_controller(events);

        let Some(mpv_exe) = discover_mpv_executable(self.config.mpv_path.as_deref()) else {
            self.emit_log(
                events,
                "[!] 未找到 mpv 可执行文件（检查 BILIYT_MPV_PATH、exe 同级 mpv-portable/ 或 PATH）。",
            );
            return;
        };

        let Some(prepared_cfg) = self.ensure_prepared_config(events) else {
            return;
        };
        let ipc = self.resolve_ipc();

        match link.kind {
            LinkKind::Youtube => self.play_youtube(&mpv_exe, &prepared_cfg, ipc, &link.id, events),
            LinkKind::Bili | LinkKind::Episode | LinkKind::Season | LinkKind::Media => {
                self.play_bili(&mpv_exe, &prepared_cfg, ipc, link, events)
            }
        }
    }

    fn update_sessdata(&mut self, sessdata: &Sessdata) {
        self.sessdata = sessdata.clone();
        // 登录态切换后作废缓存的 WBI keys，并同步更新切集上下文（清除旧密钥待下次取流重拉）
        self.wbi_keys = None;
        if let Some(ctrl) = self.episode_controller.as_ref() {
            ctrl.update_ctx(|ctx| {
                ctx.sessdata = sessdata.clone();
                ctx.img_key = None;
                ctx.sub_key = None;
            });
        }
    }
}

impl Drop for RealPlaybackEngine {
    fn drop(&mut self) {
        // 仅停止自身 IPC 监听线程，绝不杀正在播放的 mpv（红线 13）
        if let Some(handle) = self.ipc_monitor_handle.take() {
            handle.stop();
        }
    }
}

enum EpSource {
    Bili(String),
    Season { is_ep: bool, id: i64 },
}

fn handle_switch_outcome(outcome: SwitchOutcome, tx: &Sender<EngineEvent>, logger: &DevLogger) {
    let emit_log = |msg: String| {
        logger.log("IPC", &msg);
        let _ = tx.send(EngineEvent::Log(msg));
    };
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
            emit_log(format!(
                "[+] 已切到第 {} 集：{} | {} | {}{attach_note}",
                target_index + 1,
                episode.title,
                video_desc,
                audio_label
            ));
            let (_, hm) = current_local_hms_hm();
            let _ = tx.send(EngineEvent::History(HistoryEntry {
                time: hm,
                platform: "B站剧集".to_string(),
                vid: episode.bvid,
                title: episode.title,
                quality: video_desc,
                audio: audio_label,
            }));
        }
        SwitchOutcome::BusyIgnored => {
            emit_log("  [*] 切集进行中，已忽略重复操作。".to_string());
        }
        SwitchOutcome::NoContext => {}
        SwitchOutcome::AtEdge { direction } => {
            let edge = if direction < 0 { "开头" } else { "末尾" };
            emit_log(format!("  [*] 已到{edge}，不切换。"));
        }
        SwitchOutcome::Stale { .. } => {
            emit_log("  [*] 切集途中已切换新视频，旧请求已作废。".to_string());
        }
        SwitchOutcome::ResolveFailed { episode, reason } => {
            emit_log(format!("  [!] 切集取流失败 ({}): {reason}", episode.title));
        }
        SwitchOutcome::NoPlayableStream { episode } => {
            emit_log(format!("  [!] 切集未提取到可用视频流 ({})", episode.title));
        }
        SwitchOutcome::IpcFailed { episode, reason } => {
            emit_log(format!(
                "  [!] 切集 IPC 发送失败 ({}): {reason}",
                episode.title
            ));
        }
    }
}

/// 解析 mpv 配置源目录：仅认显式 `source_config_dir` 与 `resolve_config_dir(None)` 兜底，
/// 绝不误用用户数据目录 `bundle.config_dir`（那里只放 `.env` 和开发日志，不含 `mpv-common.conf`）。
pub fn resolve_mpv_source_config_dir(source_config_dir: Option<&Path>) -> PathBuf {
    resolve_mpv_source_config_dir_with(source_config_dir, || resolve_config_dir(None))
}

fn resolve_mpv_source_config_dir_with(
    source_config_dir: Option<&Path>,
    fallback: impl FnOnce() -> PathBuf,
) -> PathBuf {
    source_config_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(fallback)
}

/// 将平台层 [`HardwareProbeReport`] 适配为 CLI 过渡类型 [`ProbeReport`]。
///
/// 严格以 `report.display_is_fallback` 布尔契约为准，确保 `ProbeReport::is_display_fallback()`
/// 在真探测与回退态两种情况下都判定准确，不靠后端文案碰运气：
/// - `display_is_fallback == true` 时确保 `display_source` 命中回退判定；
/// - `display_is_fallback == false` 时若文案偶然含触发词（如 DRM 的 `"刷新率默认 60Hz"`），
///   规避触发词使 `is_display_fallback()` 严格为 `false`。
pub fn adapt_hardware_probe_report(report: HardwareProbeReport) -> ProbeReport {
    let display_source = if report.display_is_fallback {
        if is_fallback_display_source(&report.display_source) {
            report.display_source
        } else if report.display_source.trim().is_empty() {
            "默认回退".to_string()
        } else {
            format!("默认回退 ({})", report.display_source)
        }
    } else if is_fallback_display_source(&report.display_source) {
        report
            .display_source
            .replace("默认", "按 60Hz 常规")
            .replace("未实现", "未提供")
            .replace("不支持", "未提供")
    } else {
        report.display_source
    };

    ProbeReport {
        profile: report.profile,
        display_source,
        gpu_source: report.gpu_source,
        notes: report.notes,
    }
}

fn system_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn can_connect_tcp(host: &str, port: u16) -> bool {
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use biliyt_core::yt::DeviceProfile;
    use biliyt_platform::{HardwareProbe, PlatformError, PlatformResult};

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
    fn hardware_probe_adaptation_respects_boolean_contract_and_priority() {
        // 1) display_is_fallback=true 且文案不含关键词 -> 适配后 is_display_fallback() 必为 true
        let fb_raw = HardwareProbeReport {
            profile: DeviceProfile::from_hardware(1920, 1080, 60, Vec::new()),
            display_source: "custom-no-display".to_string(),
            gpu_source: "none".to_string(),
            display_is_fallback: true,
            notes: vec!["no display".to_string()],
        };
        let fb_adapted = adapt_hardware_probe_report(fb_raw);
        assert!(fb_adapted.is_display_fallback());

        // 2) display_is_fallback=false 但文案含「默认」（例如 Linux DRM 的「刷新率默认 60Hz」）
        // -> 适配后 is_display_fallback() 必为 false，不靠文案碰运气误判回退
        let drm_real = HardwareProbeReport {
            profile: DeviceProfile::from_hardware(2560, 1440, 60, vec!["Intel".to_string()]),
            display_source: "drm:card1-eDP-1/modes（刷新率默认 60Hz）".to_string(),
            gpu_source: "lspci".to_string(),
            display_is_fallback: false,
            notes: Vec::new(),
        };
        let drm_adapted = adapt_hardware_probe_report(drm_real);
        assert!(!drm_adapted.is_display_fallback());
        assert_eq!(drm_adapted.profile.width, 2560);
        assert_eq!(drm_adapted.profile.height, 1440);

        // 3) 优先级：bundle.hardware 优先于 CLI probe_device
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
        let (tx, _rx) = mpsc::channel();
        let rep = engine_hw.resolve_device_probe(&tx);
        assert!(!rep.is_display_fallback());
        assert_eq!(
            (
                rep.profile.width,
                rep.profile.height,
                rep.profile.refresh_hz
            ),
            (3840, 2160, 120)
        );

        // 4) 优先级：probe_override 优先于 bundle.hardware
        let mut cfg_override = PlaybackConfig::production(bundle_with_hw, DevLogger::disabled());
        cfg_override.probe_override = Some(ProbeReport {
            profile: DeviceProfile::from_hardware(1280, 720, 60, Vec::new()),
            display_source: "test-override".to_string(),
            gpu_source: "test-override".to_string(),
            notes: Vec::new(),
        });
        let engine_override = RealPlaybackEngine::new(cfg_override, || {});
        let rep_override = engine_override.resolve_device_probe(&tx);
        assert_eq!(
            (rep_override.profile.width, rep_override.profile.height),
            (1280, 720)
        );

        // 5) bundle.hardware 报错时安全降级为回退态并记录日志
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
        assert!(rep_err.is_display_fallback());
        assert!(rx_err
            .try_iter()
            .any(|ev| matches!(ev, EngineEvent::Log(s) if s.contains("drm read failed"))));
    }
}
