//! 扫码登录模态窗与纯状态机（对照 `legacy/bili_yt_player.pyw`、红线 12 与验收第 15 项）。
//!
//! 线程分工：
//! - 后台线程运行 `biliyt_core::qr::QrLogin<T>`，**绝不持有任何 egui UI 状态**，
//!   只通过 `mpsc` 通道投递纯事件 [`QrWorkerEvent`] 并调用 `wake()`（生产为 `ctx.request_repaint()`）；
//! - 主线程每帧 drain 通道并绘制二维码（`painter.rect_filled` 逐格画白底黑格与 quiet zone）；
//! - 取消时置位原子标志，最多等待 `cancel_force_close`（默认 1.5s）即强制收尾，绝不假死。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use biliyt_core::qr::{
    PollOutcome, QrLogin, QrTransport, STATUS_SCANNED, STATUS_SUCCESS, STATUS_WAIT_SCAN,
};
use biliyt_platform::Sessdata;
use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Vec2};
use qrcode::{Color, QrCode};

use crate::version;

/// 扫码入口模式（决定取消时的后续去向）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrLoginMode {
    /// 冷启动无登录态：取消后提示「未登录，是否重新扫码？」，不重试则退出。
    ColdStart,
    /// 运行中重新登录：取消或失败时保留原登录态不变。
    Relogin,
}

/// 扫码时序配置（默认对齐 legacy：2s 轮询、180s 超时、1.5s 取消强收）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QrTimings {
    pub poll_interval: Duration,
    pub total_timeout: Duration,
    pub cancel_force_close: Duration,
}

impl Default for QrTimings {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(2),
            total_timeout: Duration::from_secs(180),
            cancel_force_close: Duration::from_millis(1500),
        }
    }
}

/// 后台扫码线程失败原因（不含任何 SESSDATA 明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrFailure {
    Cancelled,
    Expired,
    MissingSessdata,
    TimedOut,
    Failed(String),
}

impl QrFailure {
    pub fn display_reason(&self) -> String {
        match self {
            QrFailure::Cancelled => "用户已取消".to_string(),
            QrFailure::Expired => "二维码已失效".to_string(),
            QrFailure::MissingSessdata => "登录成功但未解析到 SESSDATA".to_string(),
            QrFailure::TimedOut => "二维码已超时，请重试".to_string(),
            QrFailure::Failed(msg) => msg.clone(),
        }
    }
}

/// 后台线程 → 主线程的纯数据消息。
#[derive(Debug, Clone)]
pub enum QrWorkerEvent {
    /// 获取到二维码 URL，主线程生成矩阵并绘制。
    Draw(String),
    /// 进度或错误状态文案（`[!] ` 前缀会被留存为最后一条具体错误）。
    Status(String),
    /// 线程结束（成功携遮蔽 `Sessdata`，失败携原因）。
    Done(Result<Sessdata, QrFailure>),
}

/// 模态窗阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrPhase {
    Closed,
    Loading,
    WaitingScan,
    ScannedWaiting,
    Cancelling,
    Failed {
        reason: String,
    },
    /// 冷启动取消后的明确去向提示：「未登录，是否重新扫码？」
    CancelledPromptRetry,
    Succeeded,
}

/// 状态机每次驱动后抛给外层的动作指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrAction {
    None,
    /// 扫码成功，外层应用新 `Sessdata` 并关窗。
    LoggedIn(Sessdata),
    /// 重新登录取消或关闭，原登录态保持不变。
    ClosedKeepExisting,
    /// 冷启动下用户选择不重试，退出程序。
    QuitApp,
    /// 用户点击「重试」，外层应重新启动后台扫码线程。
    RequestRetry,
}

/// 纯函数：将 URL 编码为二维布尔矩阵（`true` = 黑格，`false` = 白格），不拉图片库依赖。
pub fn generate_qr_matrix(url: &str) -> Result<Vec<Vec<bool>>, String> {
    let code = QrCode::new(url.as_bytes()).map_err(|e| format!("生成二维码失败: {e}"))?;
    let w = code.width();
    let colors = code.to_colors();
    let mut rows = Vec::with_capacity(w);
    for y in 0..w {
        let mut row = Vec::with_capacity(w);
        for x in 0..w {
            row.push(colors[y * w + x] == Color::Dark);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// 在后台线程中执行 `QrLogin<T>`，严格遵循 2s 轮询 / 180s 超时 / 网络错重试不中断。
pub fn run_qr_worker<T: QrTransport>(
    transport: T,
    cancel: Arc<AtomicBool>,
    timings: QrTimings,
    tx: Sender<QrWorkerEvent>,
    wake: impl Fn() + Send + Sync,
) {
    let send_ev = |ev: QrWorkerEvent| {
        let _ = tx.send(ev);
        wake();
    };

    let mut qr = QrLogin::new(transport);
    let qr_url = match qr.start() {
        Ok(url) => url.to_string(),
        Err(err) => {
            let msg = format!("[!] {err}");
            send_ev(QrWorkerEvent::Status(msg));
            send_ev(QrWorkerEvent::Done(Err(QrFailure::Failed(err))));
            return;
        }
    };

    if cancel.load(Ordering::Acquire) {
        send_ev(QrWorkerEvent::Done(Err(QrFailure::Cancelled)));
        return;
    }

    send_ev(QrWorkerEvent::Draw(qr_url));
    send_ev(QrWorkerEvent::Status(STATUS_WAIT_SCAN.to_string()));

    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            send_ev(QrWorkerEvent::Done(Err(QrFailure::Cancelled)));
            return;
        }
        if started.elapsed() >= timings.total_timeout {
            send_ev(QrWorkerEvent::Status(
                "[!] 二维码已超时，请重试".to_string(),
            ));
            send_ev(QrWorkerEvent::Done(Err(QrFailure::TimedOut)));
            return;
        }

        if !wait_poll_slice(&cancel, timings.poll_interval) {
            send_ev(QrWorkerEvent::Done(Err(QrFailure::Cancelled)));
            return;
        }

        match qr.step() {
            Ok(PollOutcome::Success(sd)) => {
                send_ev(QrWorkerEvent::Status(STATUS_SUCCESS.to_string()));
                send_ev(QrWorkerEvent::Done(Ok(Sessdata::new(sd))));
                return;
            }
            Ok(PollOutcome::Expired) => {
                send_ev(QrWorkerEvent::Status("[!] 二维码已失效".to_string()));
                send_ev(QrWorkerEvent::Done(Err(QrFailure::Expired)));
                return;
            }
            Ok(PollOutcome::MissingSessdata) => {
                send_ev(QrWorkerEvent::Status(
                    "[!] 登录成功但未解析到 SESSDATA".to_string(),
                ));
                send_ev(QrWorkerEvent::Done(Err(QrFailure::MissingSessdata)));
                return;
            }
            Ok(PollOutcome::ScannedWaiting) => {
                send_ev(QrWorkerEvent::Status(STATUS_SCANNED.to_string()));
            }
            Ok(PollOutcome::NotScanned) | Ok(PollOutcome::Unknown(_)) => {}
            Err(err) => {
                // 网络错误/解析错误：记录状态后继续重试，不终止扫码流程（对齐 legacy）。
                send_ev(QrWorkerEvent::Status(format!(
                    "[!] 轮询异常，继续重试: {err}"
                )));
            }
        }
    }
}

/// 分片等待轮询间隔，以便用户点取消时在 ≤50ms 内响应退出。
fn wait_poll_slice(cancel: &AtomicBool, total: Duration) -> bool {
    let slice = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    while waited < total {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        let step = slice.min(total.saturating_sub(waited));
        thread::sleep(step);
        waited += step;
    }
    !cancel.load(Ordering::Acquire)
}

/// 扫码模态窗纯状态机（零 egui 依赖，可直接用假时钟/假通道测全流程）。
pub struct QrDialogState {
    pub mode: QrLoginMode,
    pub phase: QrPhase,
    pub timings: QrTimings,
    pub qr_matrix: Option<Vec<Vec<bool>>>,
    pub status_text: String,
    pub last_error: Option<String>,
    pub log_buffer: Vec<String>,
    cancel_flag: Arc<AtomicBool>,
    cancel_at: Option<Duration>,
    rx: Option<Receiver<QrWorkerEvent>>,
}

impl QrDialogState {
    pub fn closed() -> Self {
        Self {
            mode: QrLoginMode::Relogin,
            phase: QrPhase::Closed,
            timings: QrTimings::default(),
            qr_matrix: None,
            status_text: String::new(),
            last_error: None,
            log_buffer: Vec::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cancel_at: None,
            rx: None,
        }
    }

    pub fn is_open(&self) -> bool {
        !matches!(self.phase, QrPhase::Closed)
    }

    /// 打开模态窗并绑定新的后台事件接收端。
    pub fn open_with_channel(
        &mut self,
        mode: QrLoginMode,
        timings: QrTimings,
        cancel_flag: Arc<AtomicBool>,
        rx: Receiver<QrWorkerEvent>,
    ) {
        self.mode = mode;
        self.phase = QrPhase::Loading;
        self.timings = timings;
        self.qr_matrix = None;
        self.status_text = "正在获取二维码…".to_string();
        self.last_error = None;
        self.cancel_flag = cancel_flag;
        self.cancel_at = None;
        self.rx = Some(rx);
    }

    /// 以演示/失败静态状态打开（供 `examples/gui_demo.rs` 截图用）。
    pub fn open_static_qr(&mut self, mode: QrLoginMode, url: &str, status: impl Into<String>) {
        self.mode = mode;
        self.phase = QrPhase::WaitingScan;
        self.qr_matrix = generate_qr_matrix(url).ok();
        self.status_text = status.into();
        self.last_error = None;
        self.cancel_at = None;
        self.rx = None;
    }

    /// 以静态失败原因打开（供 `examples/gui_demo.rs` 截图用）。
    pub fn open_static_failed(&mut self, mode: QrLoginMode, reason: impl Into<String>) {
        let r = reason.into();
        self.mode = mode;
        self.phase = QrPhase::Failed { reason: r.clone() };
        self.qr_matrix = None;
        self.status_text = r.clone();
        self.last_error = Some(r);
        self.cancel_at = None;
        self.rx = None;
    }

    /// 启动真实后台线程跑给定 `QrTransport`（生产接 `BiliQrTransport`，测试接假 transport）。
    pub fn spawn<T: QrTransport + Send + 'static>(
        &mut self,
        mode: QrLoginMode,
        timings: QrTimings,
        transport: T,
        wake: impl Fn() + Send + Sync + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        self.open_with_channel(mode, timings, cancel, rx);
        thread::Builder::new()
            .name("biliyt-qr-worker".to_string())
            .spawn(move || {
                run_qr_worker(transport, cancel_worker, timings, tx, wake);
            })
            .ok();
    }

    /// 用户点击「取消」或关闭模态窗。
    pub fn request_cancel(&mut self, now: Duration) -> QrAction {
        match self.phase {
            QrPhase::Closed => QrAction::None,
            QrPhase::Failed { .. } | QrPhase::CancelledPromptRetry => self.finish_cancelled(),
            QrPhase::Cancelling => QrAction::None,
            _ => {
                self.cancel_flag.store(true, Ordering::Release);
                self.cancel_at = Some(now);
                self.phase = QrPhase::Cancelling;
                self.status_text = "正在取消…".to_string();
                QrAction::None
            }
        }
    }

    /// 取出待写入主窗日志区的消息。
    pub fn take_logs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log_buffer)
    }

    /// 主线程定期调用：排空事件通道并执行取消超时强收。
    pub fn tick(&mut self, now: Duration) -> QrAction {
        if !self.is_open() {
            return QrAction::None;
        }

        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = self.rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        for ev in events {
            match ev {
                QrWorkerEvent::Draw(url) => match generate_qr_matrix(&url) {
                    Ok(matrix) => {
                        self.qr_matrix = Some(matrix);
                        if !matches!(self.phase, QrPhase::Cancelling) {
                            self.phase = QrPhase::WaitingScan;
                            self.status_text = STATUS_WAIT_SCAN.to_string();
                        }
                    }
                    Err(err) => {
                        let msg = format!("[!] {err}");
                        self.last_error = Some(msg.clone());
                        self.log_buffer.push(msg.clone());
                        self.status_text = msg;
                    }
                },
                QrWorkerEvent::Status(msg) => {
                    if msg.starts_with("[!]") {
                        self.last_error = Some(msg.clone());
                    }
                    if msg == STATUS_SCANNED && !matches!(self.phase, QrPhase::Cancelling) {
                        self.phase = QrPhase::ScannedWaiting;
                    }
                    self.log_buffer.push(msg.clone());
                    if !matches!(self.phase, QrPhase::Cancelling) {
                        self.status_text = msg;
                    }
                }
                QrWorkerEvent::Done(result) => {
                    self.rx = None;
                    self.cancel_at = None;
                    return match result {
                        Ok(sessdata) => {
                            self.phase = QrPhase::Closed;
                            QrAction::LoggedIn(sessdata)
                        }
                        Err(QrFailure::Cancelled) => self.finish_cancelled(),
                        Err(failure) => {
                            if matches!(self.phase, QrPhase::Cancelling) {
                                self.finish_cancelled()
                            } else {
                                let reason = self
                                    .last_error
                                    .clone()
                                    .unwrap_or_else(|| failure.display_reason());
                                self.phase = QrPhase::Failed {
                                    reason: reason.clone(),
                                };
                                self.status_text = reason;
                                QrAction::None
                            }
                        }
                    };
                }
            }
        }

        // 取消超时强收：线程可能卡在网络请求里，丢弃 rx 不再干等。
        if matches!(self.phase, QrPhase::Cancelling) {
            if let Some(cancel_at) = self.cancel_at {
                if now.saturating_sub(cancel_at) >= self.timings.cancel_force_close {
                    self.rx = None;
                    self.cancel_at = None;
                    self.log_buffer
                        .push("[*] 扫码线程响应超时，已强制关闭扫码窗。".to_string());
                    return self.finish_cancelled();
                }
            }
        }

        if disconnected && self.rx.is_some() {
            self.rx = None;
            if matches!(self.phase, QrPhase::Cancelling) {
                return self.finish_cancelled();
            }
            let reason = self
                .last_error
                .clone()
                .unwrap_or_else(|| "扫码线程意外结束".to_string());
            self.phase = QrPhase::Failed {
                reason: reason.clone(),
            };
            self.status_text = reason;
        }

        QrAction::None
    }

    fn finish_cancelled(&mut self) -> QrAction {
        self.rx = None;
        self.cancel_at = None;
        match self.mode {
            QrLoginMode::ColdStart => {
                self.phase = QrPhase::CancelledPromptRetry;
                self.status_text = "未登录，是否重新扫码？".to_string();
                QrAction::None
            }
            QrLoginMode::Relogin => {
                self.phase = QrPhase::Closed;
                QrAction::ClosedKeepExisting
            }
        }
    }

    /// 退出时仅置位取消标志，不阻塞等待可能卡住的网络线程。
    pub fn cancel_for_shutdown(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.rx = None;
        self.phase = QrPhase::Closed;
    }
}

/// 在 egui 上下文中渲染扫码登录模态窗（适合 480×420 主窗口内部显示，不截断不溢出）。
pub fn show_qr_modal(ctx: &egui::Context, state: &mut QrDialogState, now: Duration) -> QrAction {
    if !state.is_open() {
        return QrAction::None;
    }
    let mut action = QrAction::None;
    let modal = egui::Modal::new(egui::Id::unique("biliyt_qr_login_modal"))
        .backdrop_color(Color32::from_black_alpha(120))
        .frame(
            egui::Frame::popup(&ctx.global_style())
                .fill(Color32::WHITE)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(14)),
        );

    modal.show(ctx, |ui| {
        ui.set_width(300.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new(version::QR_WINDOW_TITLE)
                    .size(15.0)
                    .strong()
                    .color(Color32::from_rgb(30, 30, 30)),
            );
            ui.add_space(6.0);

            match &state.phase {
                QrPhase::Failed { reason } => {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(255, 240, 240))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(276.0);
                            ui.label(
                                RichText::new("扫码登录失败")
                                    .size(13.0)
                                    .strong()
                                    .color(Color32::from_rgb(180, 35, 24)),
                            );
                            ui.add_space(4.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(reason)
                                        .size(12.0)
                                        .color(Color32::from_rgb(140, 30, 20)),
                                )
                                .wrap(),
                            );
                        });
                    ui.add_space(10.0);
                    ui.vertical_centered(|ui| {
                        ui.horizontal(|ui| {
                            let cancel_label = if state.mode == QrLoginMode::ColdStart {
                                "退出"
                            } else {
                                "取消"
                            };
                            let total_w = 120.0;
                            let pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
                            ui.add_space(pad);
                            if ui.button("重试").clicked() {
                                action = QrAction::RequestRetry;
                            }
                            if ui.button(cancel_label).clicked() {
                                action = if state.mode == QrLoginMode::ColdStart {
                                    state.phase = QrPhase::Closed;
                                    QrAction::QuitApp
                                } else {
                                    state.request_cancel(now)
                                };
                            }
                        });
                    });
                }
                QrPhase::CancelledPromptRetry => {
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new("未登录，是否重新扫码？")
                            .size(14.0)
                            .strong()
                            .color(Color32::from_rgb(40, 40, 40)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("不登录将退出播放器")
                            .size(12.0)
                            .color(Color32::from_rgb(110, 110, 110)),
                    );
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        let pad = ((ui.available_width() - 130.0) * 0.5).max(0.0);
                        ui.add_space(pad);
                        if ui.button("重新扫码").clicked() {
                            action = QrAction::RequestRetry;
                        }
                        if ui.button("退出").clicked() {
                            state.phase = QrPhase::Closed;
                            action = QrAction::QuitApp;
                        }
                    });
                }
                _ => {
                    let canvas_side = 216.0;
                    draw_qr_box(ui, state.qr_matrix.as_deref(), canvas_side);
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&state.status_text)
                                .size(12.5)
                                .strong()
                                .color(Color32::from_rgb(35, 35, 35)),
                        )
                        .wrap(),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("使用 B 站 App「扫一扫」，在手机上确认登录")
                            .size(11.0)
                            .color(Color32::from_rgb(115, 115, 115)),
                    );
                    ui.add_space(8.0);
                    let cancelling = matches!(state.phase, QrPhase::Cancelling);
                    if ui
                        .add_enabled(!cancelling, egui::Button::new("取消"))
                        .clicked()
                    {
                        action = state.request_cancel(now);
                    }
                }
            }
        });
    });

    action
}

/// 用 `painter.rect_filled` 逐格绘制二维码（白底黑格 + 4 模块 quiet zone），零图片依赖。
fn draw_qr_box(ui: &mut egui::Ui, matrix: Option<&[Vec<bool>]>, side: f32) {
    let (rect, _resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(4), Color32::WHITE);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        egui::Stroke::new(1.0, Color32::from_rgb(220, 220, 220)),
        egui::StrokeKind::Inside,
    );

    let Some(rows) = matrix else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "获取中…",
            egui::FontId::proportional(13.0),
            Color32::from_rgb(130, 130, 130),
        );
        return;
    };

    let n = rows.len();
    if n == 0 {
        return;
    }
    let quiet_modules: usize = 4;
    let total_modules = n + quiet_modules * 2;
    let cell = (side / total_modules as f32).floor().max(1.0);
    let draw_size = cell * total_modules as f32;
    let origin = Pos2::new(
        rect.min.x + ((side - draw_size) * 0.5).floor(),
        rect.min.y + ((side - draw_size) * 0.5).floor(),
    );

    for (y, row) in rows.iter().enumerate() {
        for (x, &dark) in row.iter().enumerate() {
            if dark {
                let min = Pos2::new(
                    origin.x + (x + quiet_modules) as f32 * cell,
                    origin.y + (y + quiet_modules) as f32 * cell,
                );
                let cell_rect = Rect::from_min_size(min, Vec2::splat(cell));
                painter.rect_filled(cell_rect, CornerRadius::ZERO, Color32::BLACK);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct ScriptedTransport {
        generate_result: Result<(String, String), String>,
        polls: VecDeque<Result<(String, String), String>>,
    }

    impl QrTransport for ScriptedTransport {
        fn generate(&mut self) -> Result<(String, String), String> {
            self.generate_result.clone()
        }

        fn poll(&mut self, _qrcode_key: &str, _cookie: &str) -> Result<(String, String), String> {
            self.polls
                .pop_front()
                .unwrap_or_else(|| Ok(("".to_string(), r#"{"data":{"code":86101}}"#.to_string())))
        }
    }

    struct BlockingTransport {
        unblock_rx: Receiver<()>,
    }

    impl QrTransport for BlockingTransport {
        fn generate(&mut self) -> Result<(String, String), String> {
            Ok((
                "Set-Cookie: buvid3=FAKE; Path=/".to_string(),
                r#"{"code":0,"data":{"url":"https://example.com/fake-qr","qrcode_key":"KEY"}}"#
                    .to_string(),
            ))
        }

        fn poll(&mut self, _qrcode_key: &str, _cookie: &str) -> Result<(String, String), String> {
            // 模拟网络卡住，直到测试结束发送解除信号
            let _ = self.unblock_rx.recv();
            Ok(("".to_string(), r#"{"data":{"code":86101}}"#.to_string()))
        }
    }

    fn ok_generate() -> Result<(String, String), String> {
        Ok((
            "Set-Cookie: buvid3=FAKE_B3; Path=/".to_string(),
            r#"{"code":0,"data":{"url":"https://example.com/qr-demo","qrcode_key":"FAKE_KEY"}}"#
                .to_string(),
        ))
    }

    fn fast_timings() -> QrTimings {
        QrTimings {
            poll_interval: Duration::from_millis(5),
            total_timeout: Duration::from_secs(5),
            cancel_force_close: Duration::from_millis(60),
        }
    }

    fn drive_until_action(dialog: &mut QrDialogState) -> QrAction {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let act = dialog.tick(start.elapsed());
            if act != QrAction::None || matches!(dialog.phase, QrPhase::Failed { .. }) {
                return act;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("QR dialog did not finish in time; phase={:?}", dialog.phase);
    }

    #[test]
    fn qr_matrix_has_valid_size_and_finder_corners() {
        let matrix = generate_qr_matrix("https://example.com/demo-qr").unwrap();
        let n = matrix.len();
        assert!(n >= 21);
        assert!(matrix.iter().all(|row| row.len() == n));
        // 三个定位图案外框角上必为黑格
        assert!(matrix[0][0]);
        assert!(matrix[0][n - 1]);
        assert!(matrix[n - 1][0]);
        assert!(matrix[3][3]);
    }

    #[test]
    fn scenario_1_success() {
        let mut dialog = QrDialogState::closed();
        let transport = ScriptedTransport {
            generate_result: ok_generate(),
            polls: VecDeque::from([Ok((
                "Set-Cookie: SESSDATA=FAKE_TOKEN_FOR_TEST; Path=/".to_string(),
                r#"{"data":{"code":0}}"#.to_string(),
            ))]),
        };
        dialog.spawn(QrLoginMode::Relogin, fast_timings(), transport, || {});
        match drive_until_action(&mut dialog) {
            QrAction::LoggedIn(sd) => assert_eq!(sd.expose(), "FAKE_TOKEN_FOR_TEST"),
            other => panic!("expected LoggedIn, got {other:?}"),
        }
        assert!(dialog.qr_matrix.is_some());
    }

    #[test]
    fn scenario_2_scanned_waiting_then_success() {
        let mut dialog = QrDialogState::closed();
        let transport = ScriptedTransport {
            generate_result: ok_generate(),
            polls: VecDeque::from([
                Ok(("".to_string(), r#"{"data":{"code":86090}}"#.to_string())),
                Ok((
                    "Set-Cookie: SESSDATA=FAKE_OK_2; Path=/".to_string(),
                    r#"{"data":{"code":0}}"#.to_string(),
                )),
            ]),
        };
        dialog.spawn(QrLoginMode::Relogin, fast_timings(), transport, || {});
        match drive_until_action(&mut dialog) {
            QrAction::LoggedIn(sd) => assert_eq!(sd.expose(), "FAKE_OK_2"),
            other => panic!("expected LoggedIn, got {other:?}"),
        }
        assert!(dialog.take_logs().iter().any(|l| l == STATUS_SCANNED));
    }

    #[test]
    fn scenario_3_expired_keeps_reason() {
        let mut dialog = QrDialogState::closed();
        let transport = ScriptedTransport {
            generate_result: ok_generate(),
            polls: VecDeque::from([Ok((
                "".to_string(),
                r#"{"data":{"code":86038}}"#.to_string(),
            ))]),
        };
        dialog.spawn(QrLoginMode::Relogin, fast_timings(), transport, || {});
        let _ = drive_until_action(&mut dialog);
        match &dialog.phase {
            QrPhase::Failed { reason } => assert!(reason.contains("失效")),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn scenario_4_missing_sessdata_fails_with_reason() {
        let mut dialog = QrDialogState::closed();
        let transport = ScriptedTransport {
            generate_result: ok_generate(),
            polls: VecDeque::from([Ok(("".to_string(), r#"{"data":{"code":0}}"#.to_string()))]),
        };
        dialog.spawn(QrLoginMode::Relogin, fast_timings(), transport, || {});
        let _ = drive_until_action(&mut dialog);
        match &dialog.phase {
            QrPhase::Failed { reason } => assert!(reason.contains("SESSDATA")),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn scenario_5_network_error_retries_and_recovers() {
        let mut dialog = QrDialogState::closed();
        let transport = ScriptedTransport {
            generate_result: ok_generate(),
            polls: VecDeque::from([
                Err("模拟网络抖动".to_string()),
                Ok((
                    "Set-Cookie: SESSDATA=FAKE_RECOVERED; Path=/".to_string(),
                    r#"{"data":{"code":0}}"#.to_string(),
                )),
            ]),
        };
        dialog.spawn(QrLoginMode::Relogin, fast_timings(), transport, || {});
        match drive_until_action(&mut dialog) {
            QrAction::LoggedIn(sd) => assert_eq!(sd.expose(), "FAKE_RECOVERED"),
            other => panic!("expected LoggedIn, got {other:?}"),
        }
        assert!(dialog
            .take_logs()
            .iter()
            .any(|l| l.contains("模拟网络抖动")));
    }

    #[test]
    fn unknown_status_code_continues_polling() {
        let mut dialog = QrDialogState::closed();
        let transport = ScriptedTransport {
            generate_result: ok_generate(),
            polls: VecDeque::from([
                Ok(("".to_string(), r#"{"data":{"code":99999}}"#.to_string())),
                Ok((
                    "Set-Cookie: SESSDATA=FAKE_AFTER_UNKNOWN; Path=/".to_string(),
                    r#"{"data":{"code":0}}"#.to_string(),
                )),
            ]),
        };
        dialog.spawn(QrLoginMode::Relogin, fast_timings(), transport, || {});
        match drive_until_action(&mut dialog) {
            QrAction::LoggedIn(sd) => assert_eq!(sd.expose(), "FAKE_AFTER_UNKNOWN"),
            other => panic!("expected LoggedIn, got {other:?}"),
        }
    }

    #[test]
    fn scenario_6_stuck_poll_force_closes_on_cancel_both_modes() {
        // Relogin 模式：取消强收后返回 ClosedKeepExisting
        let (unblock_tx, unblock_rx) = mpsc::channel();
        let mut relogin = QrDialogState::closed();
        relogin.spawn(
            QrLoginMode::Relogin,
            fast_timings(),
            BlockingTransport { unblock_rx },
            || {},
        );
        assert_eq!(
            relogin.request_cancel(Duration::from_millis(0)),
            QrAction::None
        );
        assert_eq!(relogin.phase, QrPhase::Cancelling);
        assert_eq!(relogin.tick(Duration::from_millis(30)), QrAction::None);
        assert_eq!(
            relogin.tick(Duration::from_millis(70)),
            QrAction::ClosedKeepExisting
        );
        let _ = unblock_tx.send(());

        // ColdStart 模式：取消强收后停在 CancelledPromptRetry（「未登录，是否重新扫码？」）
        let (unblock_tx2, unblock_rx2) = mpsc::channel();
        let mut cold = QrDialogState::closed();
        cold.spawn(
            QrLoginMode::ColdStart,
            fast_timings(),
            BlockingTransport {
                unblock_rx: unblock_rx2,
            },
            || {},
        );
        let _ = cold.request_cancel(Duration::from_millis(0));
        assert_eq!(cold.tick(Duration::from_millis(70)), QrAction::None);
        assert_eq!(cold.phase, QrPhase::CancelledPromptRetry);
        assert_eq!(cold.status_text, "未登录，是否重新扫码？");
        let _ = unblock_tx2.send(());
    }
}
