//! egui 主窗口壳与平台/引擎/托盘/扫码接线（对齐 legacy 480×420 布局）。
//!
//! 线程规则（红线 12）：主线程只负责绘制 UI 与排空 channel；
//! 所有后台线程（剪贴板监听、单实例热唤起、播放工作线程、扫码轮询）
//! 只往 channel 投纯数据并调用 `ctx.request_repaint()`。
//!
//! 退出规则（红线 13）：关闭主程序只停止自己的监听句柄与工作线程，绝不杀 mpv。

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use biliyt_core::link::MatchedLink;
use biliyt_core::qr::QrTransport;
use biliyt_platform::{
    resolve_env_path_from_env, ActivationMessage, ClipboardWatch, DepCheckRequest, DepChecker,
    DepsReport, PlatformError, PlatformResult, ProtocolRegistrationStatus, Sessdata,
    SingleInstanceListener,
};
use eframe::egui::{
    self, Color32, CornerRadius, Margin, RichText, ScrollArea, Stroke, ViewportBuilder,
    ViewportCommand,
};

use crate::dev_log::DevLogger;
use crate::engine::{EngineEvent, PlaybackEngine, PlaybackWorker};
use crate::fonts;
use crate::platform_bundle::{ClipboardStartResult, PlatformBundle};
use crate::qr_dialog::{show_qr_modal, QrAction, QrDialogState, QrLoginMode, QrTimings};
use crate::state::{current_local_hms_hm, format_clipboard_unsupported, AppState, MonitorStatus};
use crate::tray::{
    decide_close_action, hide_window_message, is_wayland_session, minimize_window_message,
    should_restore_on_tray_lost, tray_lost_restore_message, CloseDecision, MinimizeTracker,
    TrayHandle,
};
use crate::tray_hook::{TrayCommand, TrayHook};
use crate::version;

/// 主窗口固定宽度（对齐 legacy 480×420）。
pub const WINDOW_WIDTH: f32 = 480.0;

/// 主窗口固定高度（对齐 legacy 480×420）。
pub const WINDOW_HEIGHT: f32 = 420.0;

/// 剪贴板后台轮询间隔（对齐 legacy 0.3s）。
pub const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// 延迟构造扫码网络传输对象的工厂（仅在用户触发扫码时调用，不在启动时触网）。
pub type QrTransportFactory =
    Arc<dyn Fn() -> Result<Box<dyn QrTransport + Send>, String> + Send + Sync>;

/// 扫码成功后、落盘与热替换前的凭据验证器（在后台线程执行，严禁阻塞 UI）。
/// 返回 `Ok(())` 才存盘并热更新引擎与切集上下文；返回 `Err(reason)` 保留原登录态。
pub type SessdataVerifier = Arc<dyn Fn(&Sessdata) -> Result<(), String> + Send + Sync>;

/// 启动时本地登录态检测决策（纯函数，可直接单元测试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupLoginAction {
    /// 已载入非空本地登录态。
    LoggedIn,
    /// 凭据存储在场且登录态为空：冷启动自动弹出 `ColdStart` 扫码模态窗。
    PromptColdStartQr,
    /// 凭据存储未接入（降级态）：不弹扫码窗，记录提示日志，避免一开窗就触网。
    StoreUnavailable,
    /// 凭据存储读取失败：不弹扫码窗，记录错误日志。
    LoadError(String),
}

/// 纯判定函数：根据 `credential_store` 是否在场及读取结果决定冷启动扫码策略（R3）。
pub fn decide_startup_login_action(
    has_credential_store: bool,
    load_result: Result<&Sessdata, &str>,
) -> StartupLoginAction {
    if !has_credential_store {
        return StartupLoginAction::StoreUnavailable;
    }
    match load_result {
        Ok(sd) if !sd.is_empty() => StartupLoginAction::LoggedIn,
        Ok(_) => StartupLoginAction::PromptColdStartQr,
        Err(err) => StartupLoginAction::LoadError(err.to_string()),
    }
}

/// 后台 `SESSDATA` 验证任务的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessdataVerifyOutcome {
    Verified(Sessdata),
    Rejected(String),
    Disconnected,
}

/// 后台登录态验证任务句柄（不持有任何 UI 状态，退出时直接丢弃 receiver 不阻塞）。
pub struct SessdataVerifyTask {
    rx: Option<Receiver<(Sessdata, Result<(), String>)>>,
}

impl SessdataVerifyTask {
    /// 启动后台验证线程并立即返回（绝不阻塞主线程）。
    pub fn spawn(
        sessdata: Sessdata,
        verifier: SessdataVerifier,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("biliyt-sessdata-verify".to_string())
            .spawn(move || {
                let res = verifier(&sessdata);
                let _ = tx.send((sessdata, res));
                wake();
            })
            .ok();
        Self { rx: Some(rx) }
    }

    /// 非阻塞轮询验证结果。
    pub fn poll(&mut self) -> Option<SessdataVerifyOutcome> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok((sd, Ok(()))) => {
                self.rx = None;
                Some(SessdataVerifyOutcome::Verified(sd))
            }
            Ok((_sd, Err(reason))) => {
                self.rx = None;
                Some(SessdataVerifyOutcome::Rejected(reason))
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                Some(SessdataVerifyOutcome::Disconnected)
            }
        }
    }

    /// 退出时放弃等待验证结果（不 join，绝不卡死退出）。
    pub fn cancel(&mut self) {
        self.rx = None;
    }
}

/// 将后台验证结果应用到状态机、凭据存储与播放引擎（R4 核心契约，可无窗单测）。
pub fn apply_verify_outcome(
    outcome: SessdataVerifyOutcome,
    state: &mut AppState,
    bundle: &PlatformBundle,
    worker: &PlaybackWorker,
    mut log: impl FnMut(&str),
) {
    match outcome {
        SessdataVerifyOutcome::Verified(sd) => {
            state.set_logged_in(true);
            if let Err(err) = bundle.save_sessdata(&sd) {
                log(&format!("[!] 保存登录态失败：{err}"));
            }
            worker.update_sessdata(sd);
            log("[+] 登录态验证通过，已保存并热更新。");
        }
        SessdataVerifyOutcome::Rejected(reason) => {
            log(&format!(
                "[!] 登录态验证失败，未保存且已保留原登录态：{reason}"
            ));
        }
        SessdataVerifyOutcome::Disconnected => {
            log("[!] 登录态验证线程意外结束，未保存且已保留原登录态。");
        }
    }
}

/// 后台依赖检查任务句柄（不阻塞首帧绘制，退出时丢弃 receiver 不 join）。
pub struct DepCheckTask {
    rx: Option<Receiver<PlatformResult<DepsReport>>>,
}

impl DepCheckTask {
    /// 启动后台依赖检查线程并立即返回（绝不阻塞窗口首帧）。
    pub fn spawn(
        checker: Arc<dyn DepChecker>,
        req: DepCheckRequest,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("biliyt-dep-check".to_string())
            .spawn(move || {
                let res = checker.check(&req);
                let _ = tx.send(res);
                wake();
            })
            .ok();
        Self { rx: Some(rx) }
    }

    /// 非阻塞轮询依赖检查结果。
    pub fn poll(&mut self) -> Option<PlatformResult<DepsReport>> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(res) => {
                self.rx = None;
                Some(res)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                None
            }
        }
    }

    /// 退出时放弃等待检查结果（不 join，绝不卡死退出）。
    pub fn cancel(&mut self) {
        self.rx = None;
    }
}

/// 将依赖检查报告格式化为 GUI 启动日志：
/// - 必需项缺失或过旧：逐条记醒目告警日志并附带 `remediation` 安装/升级命令；
/// - 必需项全部就绪：输出一条简短确认日志，不刷屏。
pub fn format_dep_check_logs(report: &DepsReport) -> Vec<String> {
    let mut lines = Vec::new();
    for item in report.items.iter().filter(|i| i.required && !i.ok) {
        match item
            .remediation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(rem) => lines.push(format!(
                "[!] 必需依赖异常（{}）：{} | 安装/升级：{rem}",
                item.label, item.detail
            )),
            None => lines.push(format!(
                "[!] 必需依赖异常（{}）：{}",
                item.label, item.detail
            )),
        }
    }
    if lines.is_empty() {
        lines.push("[+] 运行环境依赖检查通过（mpv / yt-dlp 就绪）。".to_string());
    }
    lines
}

/// 处理窗口内粘贴事件（`egui::Event::Paste`，Ctrl+V）：
/// - 扫码弹窗打开时不触发播放；
/// - 走与「从剪贴板播放」按钮完全一致的手动语义（`enqueue_manual_clipboard`，绕过去重）；
/// - 识别到链接返回入队列表并记日志，未识别到仅记一条日志不打扰。
pub fn handle_window_paste_texts(
    pasted_texts: &[String],
    qr_dialog_open: bool,
    state: &mut AppState,
    mut log: impl FnMut(&str),
) -> Vec<MatchedLink> {
    if qr_dialog_open {
        return Vec::new();
    }
    let mut links = Vec::new();
    for text in pasted_texts {
        if let Some(link) = state.enqueue_manual_clipboard(text) {
            log(&format!(
                "[*] 从窗口粘贴触发播放：{}:{}",
                link.kind.as_str(),
                link.id
            ));
            links.push(link);
        } else {
            log("[*] 粘贴内容中未识别到 B 站或 YouTube 链接。");
        }
    }
    links
}

struct BoxedQrTransport(Box<dyn QrTransport + Send>);

impl QrTransport for BoxedQrTransport {
    fn generate(&mut self) -> Result<(String, String), String> {
        self.0.generate()
    }

    fn poll(&mut self, qrcode_key: &str, cookie: &str) -> Result<(String, String), String> {
        self.0.poll(qrcode_key, cookie)
    }
}

/// 构造 `BiliYtApp` 所需的外部依赖与启动参数。
pub struct AppConfig {
    pub bundle: PlatformBundle,
    pub engine: Box<dyn PlaybackEngine>,
    pub initial_url: Option<String>,
    pub activation_listener: Option<SingleInstanceListener>,
    pub tray_hook: Option<TrayHook>,
    pub tray_handle: Option<TrayHandle>,
    pub qr_transport_factory: Option<QrTransportFactory>,
    /// 扫码成功后在后台线程验证 `SESSDATA` 的验证器（`None` 时跳过远端验证并告警）。
    pub sessdata_verifier: Option<SessdataVerifier>,
    pub logger: DevLogger,
    /// 为 `true` 时跳过自动启动监听/协议注册/代理检查（仅给 `examples/gui_demo.rs` 静态种子场景用）。
    pub skip_auto_init: bool,
}

/// BiliYTPlayer 主窗口应用对象。
pub struct BiliYtApp {
    pub state: AppState,
    pub qr_dialog: QrDialogState,
    bundle: PlatformBundle,
    worker: PlaybackWorker,
    clipboard_watch: Option<ClipboardWatch>,
    activation_listener: Option<SingleInstanceListener>,
    tray_hook: Option<TrayHook>,
    tray_handle: Option<TrayHandle>,
    prev_tray_active: bool,
    minimize_tracker: MinimizeTracker,
    qr_transport_factory: Option<QrTransportFactory>,
    sessdata_verifier: Option<SessdataVerifier>,
    pending_verify: Option<SessdataVerifyTask>,
    pending_dep_check: Option<DepCheckTask>,
    logger: DevLogger,
    clock_origin: Instant,
    shutdown_done: bool,
    egui_ctx: egui::Context,
}

/// 构造固定 480×420、不可缩放、`Glow` 后端的 `eframe::NativeOptions`。
pub fn default_native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(version::WINDOW_TITLE)
            .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
            .with_min_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
            .with_max_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
            .with_resizable(false)
            .with_maximize_button(false),
        renderer: eframe::Renderer::Glow,
        centered: true,
        ..Default::default()
    }
}

impl BiliYtApp {
    pub fn new(cc: &eframe::CreationContext<'_>, config: AppConfig) -> Self {
        let egui_ctx = cc.egui_ctx.clone();
        egui_ctx.set_visuals(build_light_visuals());

        let font_result = fonts::install_system_cjk_fonts(&egui_ctx);

        let wake_ctx = egui_ctx.clone();
        let worker = PlaybackWorker::spawn(config.engine, move || {
            wake_ctx.request_repaint();
        });

        let prev_tray_active = config
            .tray_handle
            .as_ref()
            .is_some_and(TrayHandle::is_active);
        let mut app = Self {
            state: AppState::default(),
            qr_dialog: QrDialogState::closed(),
            bundle: config.bundle,
            worker,
            clipboard_watch: None,
            activation_listener: config.activation_listener,
            tray_hook: config.tray_hook,
            tray_handle: config.tray_handle,
            prev_tray_active,
            minimize_tracker: MinimizeTracker::new(),
            qr_transport_factory: config.qr_transport_factory,
            sessdata_verifier: config.sessdata_verifier,
            pending_verify: None,
            pending_dep_check: None,
            logger: config.logger,
            clock_origin: Instant::now(),
            shutdown_done: false,
            egui_ctx,
        };

        if let Some(warning) = font_result.warning {
            app.log_msg(&warning);
        } else if let Some(name) = font_result.font_name {
            app.log_msg(&format!("[+] 已加载系统中文字体：{name}"));
        }

        if !config.skip_auto_init {
            app.init_runtime(config.initial_url);
        }

        app
    }

    fn init_runtime(&mut self, initial_url: Option<String>) {
        let missing = self.bundle.missing_capabilities();
        if !missing.is_empty() {
            self.log_msg(&format!(
                "[!] 尚未接入的平台能力：{}（当前以降级模式运行）",
                missing.join("、")
            ));
        }

        // 读取登录态并按 R3 决定是否冷启动自动弹出扫码窗口
        let has_store = self.bundle.credential_store.is_some();
        let load_res = self.bundle.load_sessdata();
        let action = match &load_res {
            Ok(sd) => decide_startup_login_action(has_store, Ok(sd)),
            Err(err) => {
                let msg = err.to_string();
                decide_startup_login_action(has_store, Err(&msg))
            }
        };
        match action {
            StartupLoginAction::LoggedIn => {
                if let Ok(sd) = load_res {
                    self.state.set_logged_in(true);
                    self.worker.update_sessdata(sd);
                    self.log_msg("[+] 已载入本地登录态。");
                }
            }
            StartupLoginAction::PromptColdStartQr => {
                self.state.set_logged_in(false);
                self.log_msg("[*] 未检测到本地登录态，正在打开冷启动扫码登录…");
                self.start_qr_login(QrLoginMode::ColdStart);
            }
            StartupLoginAction::StoreUnavailable => {
                self.state.set_logged_in(false);
                self.log_msg("[*] 未接入凭据存储（降级模式），已跳过冷启动自动扫码。");
            }
            StartupLoginAction::LoadError(err) => {
                self.state.set_logged_in(false);
                self.log_msg(&format!("[!] 读取本地登录态失败: {err}"));
            }
        }

        // 协议注册：失败只记日志，绝不阻断主窗口启动
        if self.bundle.protocol_registrar.is_some() {
            if let Ok(exe_path) = std::env::current_exe() {
                match self.bundle.ensure_protocol_registered(&exe_path, false) {
                    Ok(ProtocolRegistrationStatus::AlreadyCurrent) => {}
                    Ok(ProtocolRegistrationStatus::Registered { .. }) => {
                        self.log_msg("[+] 已更新 biliyt:// 协议注册。");
                    }
                    Ok(ProtocolRegistrationStatus::Skipped { reason }) => {
                        self.log_msg(&format!("[*] 已跳过协议注册：{reason}"));
                    }
                    Err(err) => {
                        self.log_msg(&format!("[!] biliyt:// 协议注册失败（不阻断启动）：{err}"));
                    }
                }
            }
        }

        // 代理检查：将 PAC / SOCKS / 读取失败告警直接透给用户
        if let Some(resolved) = self.bundle.resolve_proxy() {
            for warn in resolved.warnings {
                self.log_msg(&format!("[!] {warn}"));
            }
        }

        // 依赖检查：后台线程异步执行，绝不阻塞窗口首帧；.env 仅传路径查存在性
        if let Some(checker) = self.bundle.dep_checker.clone() {
            let env_path = resolve_env_path_from_env(None, self.bundle.config_dir.as_deref());
            let req = DepCheckRequest {
                env_path: Some(env_path),
                ..Default::default()
            };
            let wake_ctx = self.egui_ctx.clone();
            self.pending_dep_check = Some(DepCheckTask::spawn(checker, req, move || {
                wake_ctx.request_repaint();
            }));
        }

        // 剪贴板后台监听
        match self.bundle.start_clipboard_watch(CLIPBOARD_POLL_INTERVAL) {
            ClipboardStartResult::Started(watch) => {
                self.clipboard_watch = Some(watch);
                self.state.set_monitor_status(MonitorStatus::Listening);
                self.log_msg("[*] 监听中 — 复制 B 站 / YouTube 链接即可播放。");
            }
            ClipboardStartResult::Unsupported { reason } => {
                self.state
                    .set_monitor_status(MonitorStatus::UnsupportedBackground {
                        reason: reason.clone(),
                    });
                self.log_msg(&format!("[*] 不支持后台监听：{reason}"));
            }
            ClipboardStartResult::Failed { reason } => {
                self.state.set_monitor_status(MonitorStatus::Failed {
                    reason: reason.clone(),
                });
                self.log_msg(&format!("[!] 剪贴板监听启动失败：{reason}"));
            }
        }

        // 处理冷启动 biliyt:// 链接
        if let Some(url) = initial_url {
            if let Some(link) = self.state.enqueue_protocol_url(&url) {
                self.log_msg(&format!(
                    "[*] 收到协议唤起链接，已入队：{}:{}",
                    link.kind.as_str(),
                    link.id
                ));
                self.worker.enqueue(link);
            }
        }
    }

    fn log_msg(&mut self, msg: &str) {
        let (hms, _) = current_local_hms_hm();
        self.logger.log("UI", msg);
        self.state.push_log(hms, msg);
    }

    fn trigger_manual_clipboard_play(&mut self) {
        match self.bundle.read_clipboard_text() {
            Ok(text) => {
                if let Some(link) = self.state.enqueue_manual_clipboard(&text) {
                    self.log_msg(&format!(
                        "[*] 从剪贴板触发播放：{}:{}",
                        link.kind.as_str(),
                        link.id
                    ));
                    self.worker.enqueue(link);
                } else {
                    self.log_msg("[*] 剪贴板中未识别到 B 站或 YouTube 链接。");
                }
            }
            Err(PlatformError::Unsupported(reason)) => {
                self.log_msg(&format!(
                    "[!] {}",
                    format_clipboard_unsupported("读取剪贴板失败：", &reason)
                ));
            }
            Err(err) => {
                self.log_msg(&format!("[!] 读取剪贴板失败：{err}"));
            }
        }
    }

    fn trigger_refresh(&mut self) {
        let (hms, _) = current_local_hms_hm();
        self.state.refresh_monitor(hms);
    }

    fn start_qr_login(&mut self, mode: QrLoginMode) {
        let Some(factory) = self.qr_transport_factory.clone() else {
            self.qr_dialog
                .open_static_failed(mode, "当前版本未接入扫码网络传输");
            self.log_msg("[!] 无法打开扫码登录：未接入扫码网络传输。");
            return;
        };
        match factory() {
            Ok(transport) => {
                let wake_ctx = self.egui_ctx.clone();
                self.log_msg("[*] 正在打开扫码登录…");
                self.qr_dialog.spawn(
                    mode,
                    QrTimings::default(),
                    BoxedQrTransport(transport),
                    move || {
                        wake_ctx.request_repaint();
                    },
                );
            }
            Err(err) => {
                self.qr_dialog.open_static_failed(mode, err.clone());
                self.log_msg(&format!("[!] 初始化扫码客户端失败：{err}"));
            }
        }
    }

    fn handle_qr_action(&mut self, action: QrAction) {
        for msg in self.qr_dialog.take_logs() {
            self.log_msg(&msg);
        }
        match action {
            QrAction::None => {}
            QrAction::LoggedIn(sd) => {
                if let Some(verifier) = self.sessdata_verifier.clone() {
                    let wake_ctx = self.egui_ctx.clone();
                    self.log_msg("[*] 扫码成功，正在后台验证登录态…");
                    self.pending_verify =
                        Some(SessdataVerifyTask::spawn(sd, verifier, move || {
                            wake_ctx.request_repaint();
                        }));
                } else {
                    self.log_msg("[!] 未配置登录态验证器，跳过远端验证直接应用。");
                    let mut logs = Vec::new();
                    apply_verify_outcome(
                        SessdataVerifyOutcome::Verified(sd),
                        &mut self.state,
                        &self.bundle,
                        &self.worker,
                        |msg| logs.push(msg.to_string()),
                    );
                    for msg in logs {
                        self.log_msg(&msg);
                    }
                }
            }
            QrAction::ClosedKeepExisting => {
                self.log_msg("[*] 已取消重新登录，当前登录态保持不变。");
            }
            QrAction::RequestRetry => {
                let mode = self.qr_dialog.mode;
                self.start_qr_login(mode);
            }
            QrAction::QuitApp => {
                self.log_msg("[*] 未完成登录，正在退出。");
                self.request_quit();
            }
        }
    }

    fn show_main_window(&mut self, ctx: &egui::Context) {
        self.minimize_tracker.mark_restoring();
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        if let Some(tray) = self.tray_hook.as_ref() {
            tray.set_visible(true);
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.minimize_tracker.mark_hidden();
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        // Wayland has no client-side hide: winit set_visible is a no-op there
        // (verified in an isolated GNOME Shell 50 session, 2026-12-21: the
        // close button logged "minimized to tray" while the window stayed on
        // screen). Minimizing is the only way to get the window off screen.
        // X11/Windows already unmapped it above, so this is harmless there.
        // Restore is compositor-owned on Wayland: winit cannot unminimize
        // or focus a window there, so the tray show item cannot bring it
        // back. The user restores it from the dash or overview, where a
        // minimized window still appears (verified in the same session).
        ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        if let Some(tray) = self.tray_hook.as_ref() {
            tray.set_visible(false);
        }
    }

    fn drain_background_channels(&mut self, ctx: &egui::Context) {
        // 1. 剪贴板后台监听事件
        let mut cb_texts = Vec::new();
        let mut cb_disconnected = false;
        if let Some(watch) = self.clipboard_watch.as_ref() {
            loop {
                match watch.receiver.try_recv() {
                    Ok(ev) => cb_texts.push(ev.text),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        cb_disconnected = true;
                        break;
                    }
                }
            }
        }
        for text in cb_texts {
            if let Some(link) = self.state.enqueue_from_clipboard(&text) {
                self.worker.enqueue(link);
            }
        }
        if cb_disconnected {
            self.clipboard_watch = None;
            self.state.set_monitor_status(MonitorStatus::Failed {
                reason: "剪贴板监听线程已断开".to_string(),
            });
            self.log_msg("[!] 剪贴板监听线程意外结束。");
        }

        // 2. 单实例热唤起消息
        let mut activations = Vec::new();
        if let Some(listener) = self.activation_listener.as_ref() {
            while let Ok(msg) = listener.receiver.try_recv() {
                activations.push(msg);
            }
        }
        for msg in activations {
            match msg {
                ActivationMessage::ShowWindow => self.show_main_window(ctx),
                ActivationMessage::OpenUrl { url } => {
                    if let Some(link) = self.state.enqueue_protocol_url(&url) {
                        self.log_msg(&format!(
                            "[*] 收到外部唤起链接：{}:{}",
                            link.kind.as_str(),
                            link.id
                        ));
                        self.worker.enqueue(link);
                    }
                    self.show_main_window(ctx);
                }
            }
        }

        // 3. 播放引擎回投事件
        for ev in self.worker.drain_events() {
            match ev {
                EngineEvent::Log(msg) => self.log_msg(&msg),
                EngineEvent::History(entry) => self.state.push_history(entry),
            }
        }

        // 4. 托盘状态日志与命令接缝
        let tray_logs = self
            .tray_handle
            .as_ref()
            .map(TrayHandle::drain_status_logs)
            .unwrap_or_default();
        for msg in tray_logs {
            self.log_msg(&msg);
        }
        let tray_cmds = self
            .tray_hook
            .as_ref()
            .map(TrayHook::drain)
            .unwrap_or_default();
        for cmd in tray_cmds {
            match cmd {
                TrayCommand::ShowWindow => self.show_main_window(ctx),
                TrayCommand::HideWindow => {
                    self.hide_to_tray(ctx);
                    // 以前托盘点隐藏不记日志，用户看不出发生了什么，
                    // 更不知道 Wayland 下该去哪儿把窗口找回来。
                    self.log_msg(hide_window_message(is_wayland_session()));
                }
                TrayCommand::PlayFromClipboard => self.trigger_manual_clipboard_play(),
                TrayCommand::Relogin => {
                    self.show_main_window(ctx);
                    self.start_qr_login(QrLoginMode::Relogin);
                }
                TrayCommand::Quit => self.request_quit(),
            }
        }

        // 5. 扫码模态窗驱动
        if self.qr_dialog.is_open() {
            let now = self.clock_origin.elapsed();
            let act = self.qr_dialog.tick(now);
            self.handle_qr_action(act);
        }

        // 6. 后台登录态验证结果（R4：验证通过才落盘并热更新引擎与切集上下文）
        let verify_outcome = self
            .pending_verify
            .as_mut()
            .and_then(SessdataVerifyTask::poll);
        if let Some(outcome) = verify_outcome {
            self.pending_verify = None;
            let mut logs = Vec::new();
            apply_verify_outcome(
                outcome,
                &mut self.state,
                &self.bundle,
                &self.worker,
                |msg| logs.push(msg.to_string()),
            );
            for msg in logs {
                self.log_msg(&msg);
            }
        }

        // 7. 后台依赖检查结果
        let dep_outcome = self.pending_dep_check.as_mut().and_then(DepCheckTask::poll);
        if let Some(res) = dep_outcome {
            self.pending_dep_check = None;
            match res {
                Ok(report) => {
                    for line in format_dep_check_logs(&report) {
                        self.log_msg(&line);
                    }
                }
                Err(err) => {
                    self.log_msg(&format!("[!] 运行环境依赖检查失败：{err}"));
                }
            }
        }
    }

    fn request_quit(&mut self) {
        self.state.request_exit();
        self.shutdown_handles();
        self.egui_ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    /// 退出时显式停止本应用持有的所有监听与工作线程（绝不杀 mpv，红线 13）。
    pub fn shutdown_handles(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        self.qr_dialog.cancel_for_shutdown();
        if let Some(mut task) = self.pending_verify.take() {
            task.cancel();
        }
        if let Some(mut task) = self.pending_dep_check.take() {
            task.cancel();
        }
        if let Some(watch) = self.clipboard_watch.take() {
            watch.stop();
        }
        if let Some(listener) = self.activation_listener.take() {
            listener.stop();
        }
        if let Some(mut tray_handle) = self.tray_handle.take() {
            tray_handle.shutdown();
        }
        self.worker.stop();
    }
}

impl eframe::App for BiliYtApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_background_channels(ctx);

        let tray_active = self.tray_handle.as_ref().is_some_and(TrayHandle::is_active);
        let exiting = self.state.is_exit_requested();
        if should_restore_on_tray_lost(
            self.prev_tray_active,
            tray_active,
            self.minimize_tracker.is_hidden(),
            exiting,
        ) {
            self.show_main_window(ctx);
            self.log_msg(tray_lost_restore_message(is_wayland_session()));
        }
        self.prev_tray_active = tray_active;
        if ctx.input(|i| i.viewport().close_requested())
            && decide_close_action(tray_active, exiting) == CloseDecision::HideToTray
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
            self.log_msg(hide_window_message(is_wayland_session()));
        }
        let minimized = ctx.input(|i| i.viewport().minimized);
        if self
            .minimize_tracker
            .observe(minimized, tray_active, exiting)
        {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            self.hide_to_tray(ctx);
            self.log_msg(minimize_window_message(is_wayland_session()));
        }

        // 窗口内粘贴（Ctrl+V -> egui::Event::Paste）：GNOME Wayland 无后台剪贴板时的主手动入口
        let pasted: Vec<String> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|ev| match ev {
                    egui::Event::Paste(text) => Some(text.clone()),
                    _ => None,
                })
                .collect()
        });
        if !pasted.is_empty() {
            let mut logs = Vec::new();
            let links = handle_window_paste_texts(
                &pasted,
                self.qr_dialog.is_open(),
                &mut self.state,
                |msg| logs.push(msg.to_string()),
            );
            for msg in logs {
                self.log_msg(&msg);
            }
            for link in links {
                self.worker.enqueue(link);
            }
        }

        if self.qr_dialog.is_open()
            || self.pending_verify.is_some()
            || self.pending_dep_check.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.clipboard_watch.is_some()
            || self.activation_listener.is_some()
            || self.tray_hook.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // 底部按钮栏固定到底部，避免长状态文案把它顶出 480×420 视口。
        egui::Panel::bottom("biliyt_button_bar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(243, 244, 246))
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show_separator_line(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("从剪贴板播放").clicked() {
                        self.trigger_manual_clipboard_play();
                    }
                    let refresh_enabled = self.state.is_refresh_enabled();
                    if ui
                        .add_enabled(refresh_enabled, egui::Button::new("刷新监听"))
                        .clicked()
                    {
                        self.trigger_refresh();
                    }
                    if ui.button("重新登录").clicked() {
                        self.start_qr_login(QrLoginMode::Relogin);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("退出").clicked() {
                            self.request_quit();
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(246, 247, 249))
                    .inner_margin(Margin::symmetric(12, 10)),
            )
            .show(ui, |ui| {
                // 标题
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(version::WINDOW_TITLE)
                            .size(15.0)
                            .strong()
                            .color(Color32::from_rgb(28, 32, 38)),
                    );
                });
                ui.add_space(6.0);

                // 监听状态栏（不支持后台监听时明确提示原因与替代引导）
                let (bg, border, fg) = status_colors(self.state.monitor_status());
                egui::Frame::new()
                    .fill(bg)
                    .stroke(Stroke::new(1.0, border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                RichText::new(self.state.monitor_status().status_bar_text())
                                    .size(11.5)
                                    .color(fg),
                            )
                            .wrap(),
                        );
                    });
                ui.add_space(8.0);

                // 根据剩余空间分配「状态」与「播放历史」高度（显式扣除两个标题与 Frame 内边距），
                // 保证 480×420 内日志区和历史区都不溢出、不压到底部按钮栏。
                let avail = ui.available_height();
                let item_gap = ui.spacing().item_spacing.y;
                let frame_pad = 12.0; // inner_margin(6) * 2
                let section_labels = 18.0 * 2.0 + 2.0 * 2.0 + 8.0 + item_gap * 4.0;
                let content_budget = (avail - section_labels - frame_pad * 2.0).max(80.0);
                let log_height = (content_budget * 0.52).floor().max(70.0);
                let hist_height = (content_budget - log_height).floor().max(64.0);

                // 状态日志区
                ui.label(
                    RichText::new("状态")
                        .size(12.0)
                        .strong()
                        .color(Color32::from_rgb(55, 62, 72)),
                );
                ui.add_space(2.0);
                egui::Frame::new()
                    .fill(Color32::from_rgb(252, 252, 253))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(218, 222, 228)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height(log_height);
                        ScrollArea::vertical()
                            .id_salt("biliyt_status_log")
                            .auto_shrink([false, false])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for entry in self.state.logs() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(entry.format_line())
                                                .monospace()
                                                .size(11.0)
                                                .color(Color32::from_rgb(42, 46, 52)),
                                        )
                                        .wrap(),
                                    );
                                }
                            });
                    });

                ui.add_space(8.0);

                // 播放历史区
                ui.label(
                    RichText::new("播放历史")
                        .size(12.0)
                        .strong()
                        .color(Color32::from_rgb(55, 62, 72)),
                );
                ui.add_space(2.0);
                egui::Frame::new()
                    .fill(Color32::from_rgb(252, 252, 253))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(218, 222, 228)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height(hist_height);
                        ScrollArea::vertical()
                            .id_salt("biliyt_history_log")
                            .auto_shrink([false, false])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if self.state.history().is_empty() {
                                    ui.label(
                                        RichText::new("（暂无播放记录）")
                                            .size(11.0)
                                            .color(Color32::from_rgb(140, 146, 156)),
                                    );
                                } else {
                                    for entry in self.state.history() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(entry.format_line())
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(42, 46, 52)),
                                            )
                                            .wrap(),
                                        );
                                    }
                                }
                            });
                    });
            });

        // 扫码模态窗
        if self.qr_dialog.is_open() {
            let now = self.clock_origin.elapsed();
            let act = show_qr_modal(&ctx, &mut self.qr_dialog, now);
            self.handle_qr_action(act);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown_handles();
    }
}

fn status_colors(status: &MonitorStatus) -> (Color32, Color32, Color32) {
    match status {
        MonitorStatus::Listening => (
            Color32::from_rgb(232, 246, 236),
            Color32::from_rgb(180, 222, 192),
            Color32::from_rgb(24, 102, 46),
        ),
        MonitorStatus::UnsupportedBackground { .. } => (
            Color32::from_rgb(255, 245, 222),
            Color32::from_rgb(235, 200, 130),
            Color32::from_rgb(138, 78, 0),
        ),
        MonitorStatus::Failed { .. } => (
            Color32::from_rgb(255, 235, 235),
            Color32::from_rgb(235, 180, 180),
            Color32::from_rgb(160, 32, 24),
        ),
        MonitorStatus::NotStarted => (
            Color32::from_rgb(236, 239, 244),
            Color32::from_rgb(210, 215, 224),
            Color32::from_rgb(76, 84, 96),
        ),
    }
}

fn build_light_visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::light();
    visuals.window_fill = Color32::WHITE;
    visuals.panel_fill = Color32::from_rgb(246, 247, 249);
    visuals
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::PlaybackEngine;
    use biliyt_core::link::MatchedLink;
    use biliyt_platform::{CredentialStore, PlatformResult};
    use std::sync::mpsc::Sender;
    use std::sync::Mutex;

    struct FakeCredStore {
        saved: Mutex<Vec<String>>,
    }

    impl FakeCredStore {
        fn new() -> Self {
            Self {
                saved: Mutex::new(Vec::new()),
            }
        }
    }

    impl CredentialStore for FakeCredStore {
        fn load_sessdata(&self) -> PlatformResult<Sessdata> {
            Ok(self
                .saved
                .lock()
                .unwrap()
                .last()
                .map(|s| Sessdata::new(s.clone()))
                .unwrap_or_else(Sessdata::empty))
        }

        fn save_sessdata(&self, sessdata: &Sessdata) -> PlatformResult<()> {
            self.saved
                .lock()
                .unwrap()
                .push(sessdata.expose().to_string());
            Ok(())
        }
    }

    struct RecordingSessdataEngine {
        updates: Arc<Mutex<Vec<String>>>,
    }

    impl PlaybackEngine for RecordingSessdataEngine {
        fn play(&mut self, _link: &MatchedLink, _events: &Sender<EngineEvent>) {}

        fn update_sessdata(&mut self, sessdata: &Sessdata) {
            self.updates
                .lock()
                .unwrap()
                .push(sessdata.expose().to_string());
        }
    }

    #[test]
    fn startup_login_action_matrix() {
        let empty = Sessdata::empty();
        let present = Sessdata::new("FAKE_TOKEN");

        // store 不在场（降级态）绝不自动弹扫码
        assert_eq!(
            decide_startup_login_action(false, Ok(&empty)),
            StartupLoginAction::StoreUnavailable
        );
        assert_eq!(
            decide_startup_login_action(false, Ok(&present)),
            StartupLoginAction::StoreUnavailable
        );
        assert_eq!(
            decide_startup_login_action(false, Err("boom")),
            StartupLoginAction::StoreUnavailable
        );

        // store 在场且为空 → 自动弹出 ColdStart 扫码
        assert_eq!(
            decide_startup_login_action(true, Ok(&empty)),
            StartupLoginAction::PromptColdStartQr
        );

        // store 在场且非空 → 直接进入已登录态
        assert_eq!(
            decide_startup_login_action(true, Ok(&present)),
            StartupLoginAction::LoggedIn
        );

        // store 读取报错 → 记录错误，不弹扫码
        assert_eq!(
            decide_startup_login_action(true, Err("disk err")),
            StartupLoginAction::LoadError("disk err".to_string())
        );
    }

    #[test]
    fn sessdata_verify_runs_in_background_and_gates_save_and_engine_update() {
        let store = Arc::new(FakeCredStore::new());
        let bundle = PlatformBundle {
            credential_store: Some(store.clone()),
            ..PlatformBundle::unavailable()
        };
        let updates = Arc::new(Mutex::new(Vec::new()));
        let mut worker = PlaybackWorker::spawn(
            Box::new(RecordingSessdataEngine {
                updates: Arc::clone(&updates),
            }),
            || {},
        );
        let mut state = AppState::default();
        state.set_logged_in(true);
        let mut logs = Vec::new();

        // 1. 失败验证器（且阻塞一下确认 spawn 不卡主线程）
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let fail_verifier: SessdataVerifier = Arc::new(move |_sd| {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
            Err("SESSDATA 已失效".to_string())
        });
        let t0 = Instant::now();
        let mut task = SessdataVerifyTask::spawn(Sessdata::new("BAD_NEW"), fail_verifier, || {});
        assert!(t0.elapsed() < Duration::from_millis(200));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(task.poll(), None);
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        let outcome = loop {
            if let Some(o) = task.poll() {
                break o;
            }
            assert!(Instant::now() < deadline, "verify task timed out");
            thread::sleep(Duration::from_millis(5));
        };
        apply_verify_outcome(outcome, &mut state, &bundle, &worker, |m| {
            logs.push(m.to_string())
        });
        worker.stop();
        assert!(store.saved.lock().unwrap().is_empty());
        assert!(updates.lock().unwrap().is_empty());
        assert!(state.is_logged_in());
        assert!(logs.iter().any(|l| l.contains("保留原登录态")));

        // 2. 成功验证器：存盘 + 更新引擎 + 更新状态
        let updates2 = Arc::new(Mutex::new(Vec::new()));
        let mut worker2 = PlaybackWorker::spawn(
            Box::new(RecordingSessdataEngine {
                updates: Arc::clone(&updates2),
            }),
            || {},
        );
        state.set_logged_in(false);
        logs.clear();
        let ok_verifier: SessdataVerifier = Arc::new(|sd| {
            if sd.expose() == "GOOD_TOKEN" {
                Ok(())
            } else {
                Err("unexpected".to_string())
            }
        });
        let mut task2 = SessdataVerifyTask::spawn(Sessdata::new("GOOD_TOKEN"), ok_verifier, || {});
        let deadline = Instant::now() + Duration::from_secs(2);
        let outcome2 = loop {
            if let Some(o) = task2.poll() {
                break o;
            }
            assert!(Instant::now() < deadline, "verify task 2 timed out");
            thread::sleep(Duration::from_millis(5));
        };
        apply_verify_outcome(outcome2, &mut state, &bundle, &worker2, |m| {
            logs.push(m.to_string())
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while updates2.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        worker2.stop();
        assert_eq!(*store.saved.lock().unwrap(), vec!["GOOD_TOKEN".to_string()]);
        assert_eq!(*updates2.lock().unwrap(), vec!["GOOD_TOKEN".to_string()]);
        assert!(state.is_logged_in());
        assert!(logs.iter().any(|l| l.contains("验证通过")));
    }

    #[test]
    fn window_paste_enqueues_manual_bypasses_dedup_and_blocks_during_qr_modal() {
        let mut state = AppState::default();
        let mut logs = Vec::new();
        let url = "https://www.bilibili.com/video/BV1xx411c7mD".to_string();

        // 1) 正常粘贴识别到 B 站链接
        let links1 =
            handle_window_paste_texts(std::slice::from_ref(&url), false, &mut state, |m| {
                logs.push(m.to_string())
            });
        assert_eq!(links1.len(), 1);
        assert_eq!(links1[0].id, "BV1xx411c7mD");
        assert!(logs.iter().any(|l| l.contains("从窗口粘贴触发播放")));

        // 2) 手动语义绕过去重：连续粘贴同一链接仍触发播放
        let links2 =
            handle_window_paste_texts(std::slice::from_ref(&url), false, &mut state, |m| {
                logs.push(m.to_string())
            });
        assert_eq!(links2.len(), 1);
        assert_eq!(links2[0].id, "BV1xx411c7mD");

        // 3) 粘贴普通非链接文本：不触发播放，只记一条提示日志
        logs.clear();
        let links3 = handle_window_paste_texts(
            &["hello world no link here".to_string()],
            false,
            &mut state,
            |m| logs.push(m.to_string()),
        );
        assert!(links3.is_empty());
        assert_eq!(logs.len(), 1);
        assert!(logs[0].contains("未识别到"));

        // 4) 扫码弹窗开着时粘贴不触发播放，也不记无关日志
        logs.clear();
        let links4 =
            handle_window_paste_texts(&[url], true, &mut state, |m| logs.push(m.to_string()));
        assert!(links4.is_empty());
        assert!(logs.is_empty());
    }

    #[test]
    fn dep_check_runs_async_in_background_and_formats_remediation() {
        use biliyt_platform::{DepCheckItem, DepCheckRequest, DepChecker, DepsReport};

        struct BlockingDepChecker {
            entered: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<mpsc::Receiver<()>>,
            report: DepsReport,
        }

        impl DepChecker for BlockingDepChecker {
            fn check(&self, _req: &DepCheckRequest) -> PlatformResult<DepsReport> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = self.release.lock().unwrap().recv();
                Ok(self.report.clone())
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let checker = Arc::new(BlockingDepChecker {
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
            report: DepsReport {
                items: vec![
                    DepCheckItem {
                        id: "mpv".to_string(),
                        label: "mpv".to_string(),
                        ok: false,
                        detail: "未找到 mpv".to_string(),
                        required: true,
                        remediation: Some("sudo apt install mpv".to_string()),
                    },
                    DepCheckItem {
                        id: "js-runtime".to_string(),
                        label: "JS 运行时".to_string(),
                        ok: false,
                        detail: "未找到 node".to_string(),
                        required: false,
                        remediation: Some("sudo apt install nodejs".to_string()),
                    },
                ],
            },
        });

        let t0 = Instant::now();
        let mut task = DepCheckTask::spawn(checker, DepCheckRequest::default(), || {});
        // 必须立即返回，绝不阻塞窗口首帧
        assert!(t0.elapsed() < Duration::from_millis(200));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(task.poll().is_none());
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        let rep = loop {
            if let Some(r) = task.poll() {
                break r.unwrap();
            }
            assert!(Instant::now() < deadline, "dep check task timed out");
            thread::sleep(Duration::from_millis(5));
        };

        let warn_lines = format_dep_check_logs(&rep);
        assert_eq!(warn_lines.len(), 1);
        assert!(warn_lines[0].contains("mpv"));
        assert!(warn_lines[0].contains("sudo apt install mpv"));

        let ok_rep = DepsReport {
            items: vec![DepCheckItem {
                id: "mpv".to_string(),
                label: "mpv".to_string(),
                ok: true,
                detail: "/usr/bin/mpv | mpv 0.38.0".to_string(),
                required: true,
                remediation: None,
            }],
        };
        let ok_lines = format_dep_check_logs(&ok_rep);
        assert_eq!(ok_lines.len(), 1);
        assert!(ok_lines[0].contains("依赖检查通过"));
    }
}
