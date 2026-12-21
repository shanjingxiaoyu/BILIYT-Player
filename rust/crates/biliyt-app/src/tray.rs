//! 跨平台系统托盘后端与纯逻辑判定。
//!
//! 后端选型：
//! - Linux：纯 Rust `ksni`（`blocking` + `async-io` + `zbus`，零 `gtk` / `libappindicator` / `libdbus`）；
//!   启用 `assume_sni_available(true)`，无 `StatusNotifierWatcher`（如原生 GNOME）时静默降级为普通窗口，
//!   同时监听 `NameOwnerChanged` 支持 watcher 晚到自动挂载与断开降级。
//! - Windows：`tray-icon`（`default-features = false`，零 Linux 依赖），主线程创建 `TrayIcon`，
//!   左键单击与双击均恢复窗口，右键弹出菜单，左键不弹菜单。
//! - 其它平台：返回非活跃句柄并记录降级日志。
//!
//! 逃生口：`BILIYT_NO_TRAY=1` 时完全不初始化托盘后端。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use crate::tray_hook::TrayCommand;

/// 禁用系统托盘的环境变量名。
pub const NO_TRAY_ENV_VAR: &str = "BILIYT_NO_TRAY";

/// 托盘图标默认尺寸（Windows 与 Linux 基础档）。
pub const ICON_SIZE_32: u32 = 32;

/// Linux SNI 高清托盘图标尺寸。
pub const ICON_SIZE_64: u32 = 64;

/// 双端统一的菜单项 ID。
pub const MENU_ID_SHOW: &str = "show";
pub const MENU_ID_HIDE: &str = "hide";
pub const MENU_ID_PLAY_CLIPBOARD: &str = "play_clipboard";
pub const MENU_ID_RELOGIN: &str = "relogin";
pub const MENU_ID_QUIT: &str = "quit";

/// 双端统一的菜单项显示文案（无下划线，避免 dbusmenu 误解析为助记符）。
pub const MENU_LABEL_SHOW: &str = "显示窗口";
pub const MENU_LABEL_HIDE: &str = "隐藏到托盘";
pub const MENU_LABEL_PLAY_CLIPBOARD: &str = "从剪贴板播放";
pub const MENU_LABEL_RELOGIN: &str = "重新登录";
pub const MENU_LABEL_QUIT: &str = "退出";

/// Wayland 下「隐藏」其实只是最小化，菜单就别许诺隐藏。
pub const MENU_LABEL_HIDE_WAYLAND: &str = "最小化窗口";

/// 托盘状态日志文案。
pub const MSG_TRAY_MOUNTED: &str = "[+] 系统托盘已挂载，关闭窗口会最小化到托盘。";
pub const MSG_TRAY_MOUNTED_WAYLAND: &str =
    "[+] 系统托盘已挂载；Wayland 下关闭窗口会最小化，请从 dash 或活动视图恢复。";
pub const MSG_HIDE_TO_TRAY: &str = "[*] 已最小化到系统托盘，可从托盘图标恢复或右键退出。";
pub const MSG_MINIMIZED_TO_TRAY: &str = "[*] 窗口已最小化到系统托盘。";
/// Wayland 下唯一诚实的说法。2026-12-21 隔离 GNOME Shell 50 实测：winit 的
/// `set_visible` 在 Wayland 是空函数，最小化是让窗口离开桌面的唯一办法，
/// 而恢复权在合成器手里——托盘「显示窗口」和左键点图标都唤不回来，
/// 从 dash 或活动视图点回来这条路是通的。
pub const MSG_HIDE_WAYLAND: &str =
    "[*] 窗口已最小化。Wayland 下应用无法自己恢复窗口，请从 dash 或活动视图点回来；托盘右键可退出。";
pub const MSG_TRAY_LOST_RESTORED: &str = "[*] 托盘已断开，已自动恢复主窗口显示。";
pub const MSG_TRAY_LOST_WAYLAND: &str =
    "[*] 托盘已断开；Wayland 下应用无法自己恢复窗口，窗口仍最小化，请从 dash 或活动视图点回来。";

/// 当前进程是不是跑在 Wayland 会话里（进程内只判一次）。
///
/// Linux 直接复用剪贴板后端那套判定（`detect_display_session`：
/// `WAYLAND_DISPLAY` 非空就走 Wayland，即使 `DISPLAY` 同时存在），
/// 不另造一套环境变量猜测，免得剪贴板说 Wayland、托盘说 X11。
/// 非 Linux 恒为 `false`，Windows 的文案和菜单一个字不变。
pub fn is_wayland_session() -> bool {
    static WAYLAND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WAYLAND.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            use biliyt_platform::linux::{detect_display_session, DisplaySession};
            let wl = std::env::var("WAYLAND_DISPLAY").ok();
            let x11 = std::env::var("DISPLAY").ok();
            matches!(
                detect_display_session(wl.as_deref(), x11.as_deref()),
                DisplaySession::Wayland { .. }
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    })
}

/// 托盘挂载成功时说什么。
pub fn tray_mounted_message(wayland: bool) -> &'static str {
    if wayland {
        MSG_TRAY_MOUNTED_WAYLAND
    } else {
        MSG_TRAY_MOUNTED
    }
}

/// 关窗拦截或托盘里点隐藏之后说什么。
pub fn hide_window_message(wayland: bool) -> &'static str {
    if wayland {
        MSG_HIDE_WAYLAND
    } else {
        MSG_HIDE_TO_TRAY
    }
}

/// 用户自己最小化、被收进托盘之后说什么。
/// Wayland 上 winit 基本不报最小化，这条多半走不到，但走到也不能撒谎。
pub fn minimize_window_message(wayland: bool) -> &'static str {
    if wayland {
        MSG_HIDE_WAYLAND
    } else {
        MSG_MINIMIZED_TO_TRAY
    }
}

/// 托盘断开、窗口还藏着时说什么。
pub fn tray_lost_restore_message(wayland: bool) -> &'static str {
    if wayland {
        MSG_TRAY_LOST_WAYLAND
    } else {
        MSG_TRAY_LOST_RESTORED
    }
}

/// Linux 托盘菜单的形状：`Some(菜单 ID)` 是项，`None` 是分隔线。
///
/// Wayland 下直接不放「显示窗口」——ksni 的菜单每次都是按 `self` 现生成的，
/// 所以这不是静态菜单的限制，没必要留个点了没反应的死项，也没必要灰着
/// 让用户猜为什么。真正能恢复窗口的办法（dash / 活动视图）写在关窗日志里。
pub fn linux_tray_menu_ids(wayland: bool) -> Vec<Option<&'static str>> {
    let mut ids = Vec::new();
    if !wayland {
        ids.push(Some(MENU_ID_SHOW));
    }
    ids.extend([
        Some(MENU_ID_HIDE),
        None,
        Some(MENU_ID_PLAY_CLIPBOARD),
        Some(MENU_ID_RELOGIN),
        None,
        Some(MENU_ID_QUIT),
    ]);
    ids
}

/// 菜单 ID 在当前会话下该显示什么字。
pub fn tray_menu_label(id: &str, wayland: bool) -> Option<&'static str> {
    match id {
        MENU_ID_SHOW => Some(MENU_LABEL_SHOW),
        MENU_ID_HIDE if wayland => Some(MENU_LABEL_HIDE_WAYLAND),
        MENU_ID_HIDE => Some(MENU_LABEL_HIDE),
        MENU_ID_PLAY_CLIPBOARD => Some(MENU_LABEL_PLAY_CLIPBOARD),
        MENU_ID_RELOGIN => Some(MENU_LABEL_RELOGIN),
        MENU_ID_QUIT => Some(MENU_LABEL_QUIT),
        _ => None,
    }
}
pub const MSG_TRAY_UNAVAILABLE: &str = "[*] 未探测到系统托盘区，关闭窗口将直接退出。";
pub const MSG_TRAY_LOST: &str = "[*] 系统托盘区已断开，关闭窗口将直接退出。";
pub const MSG_TRAY_DISABLED_BY_ENV: &str =
    "[*] 已通过 BILIYT_NO_TRAY=1 禁用系统托盘，关闭窗口将直接退出。";

/// 用于唤醒 GUI 主循环的线程安全回调。
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// 菜单 ID 到 [`TrayCommand`] 的纯映射函数（双端共用，可无窗单测）。
pub fn menu_id_to_command(id: &str) -> Option<TrayCommand> {
    match id {
        MENU_ID_SHOW => Some(TrayCommand::ShowWindow),
        MENU_ID_HIDE => Some(TrayCommand::HideWindow),
        MENU_ID_PLAY_CLIPBOARD => Some(TrayCommand::PlayFromClipboard),
        MENU_ID_RELOGIN => Some(TrayCommand::Relogin),
        MENU_ID_QUIT => Some(TrayCommand::Quit),
        _ => None,
    }
}

/// 判定 `BILIYT_NO_TRAY` 环境变量值是否禁用托盘（纯函数，对齐 `dev_log.rs` 的 `"1"` 语义）。
pub fn is_tray_disabled_value(env_value: Option<&str>) -> bool {
    env_value.map(str::trim) == Some("1")
}

/// 检查当前进程环境是否禁用托盘。
pub fn is_tray_disabled_from_env() -> bool {
    let val = std::env::var(NO_TRAY_ENV_VAR).ok();
    is_tray_disabled_value(val.as_deref())
}

/// 关闭窗口（X 按钮 / `WM_DELETE_WINDOW`）拦截决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    /// 取消关闭并隐藏到托盘。
    HideToTray,
    /// 允许正常关闭退出。
    AllowExit,
}

/// 纯判定函数：根据当前托盘是否活跃及是否主动退出决定关窗行为。
pub fn decide_close_action(tray_active: bool, exit_requested: bool) -> CloseDecision {
    if exit_requested || !tray_active {
        CloseDecision::AllowExit
    } else {
        CloseDecision::HideToTray
    }
}

/// 最小化进托盘的边沿检测与恢复回环保护器。
#[derive(Debug, Clone, Default)]
pub struct MinimizeTracker {
    was_minimized: bool,
    hidden_in_tray: bool,
    awaiting_unminimize: bool,
}

impl MinimizeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 查询当前是否记录为已隐藏到托盘。
    pub fn is_hidden(&self) -> bool {
        self.hidden_in_tray
    }

    /// 主动隐藏窗口到托盘时调用，防止重复触发最小化隐藏。
    pub fn mark_hidden(&mut self) {
        self.hidden_in_tray = true;
        self.was_minimized = false;
        self.awaiting_unminimize = false;
    }

    /// 主动恢复显示窗口时调用，屏蔽恢复过渡帧可能残留的 `minimized = true`。
    pub fn mark_restoring(&mut self) {
        self.hidden_in_tray = false;
        self.was_minimized = false;
        self.awaiting_unminimize = true;
    }

    /// 喂入本帧 `minimized` 状态，返回 `true` 表示本次应最小化进托盘。
    ///
    /// 规则：
    /// - 仅在 `tray_active && !exit_requested && !hidden_in_tray` 时检测 `false/None -> Some(true)` 上升沿；
    /// - 刚执行恢复时，在真正看到 `minimized != Some(true)` 前忽略残留的 `Some(true)`，防止隐藏回环；
    /// - 平台不报最小化（如 Wayland 上 `is_minimized() == None` 被映射为 `Some(false)`）时自然永不触发；
    /// - 托盘不在时仍同步 `was_minimized`，避免用户早已最小化后托盘晚到时突然隐藏窗口。
    pub fn observe(
        &mut self,
        minimized: Option<bool>,
        tray_active: bool,
        exit_requested: bool,
    ) -> bool {
        let is_min = minimized == Some(true);
        if !is_min {
            self.was_minimized = false;
            self.awaiting_unminimize = false;
            return false;
        }

        if !tray_active || exit_requested || self.hidden_in_tray {
            self.was_minimized = true;
            return false;
        }

        if self.awaiting_unminimize || self.was_minimized {
            self.was_minimized = true;
            return false;
        }

        self.was_minimized = true;
        self.hidden_in_tray = true;
        true
    }
}

/// 纯判定函数：托盘从活跃变为不活跃且窗口当前藏在托盘中时，自动恢复显示主窗口，
/// 避免 GNOME 扩展崩塌 / 面板重启期间窗口失踪（unmapped 且无托盘入口）。
/// 窗口本来可见、托盘状态未断开或正在主动退出时均不抢焦点、不恢复。
pub fn should_restore_on_tray_lost(
    prev_tray_active: bool,
    curr_tray_active: bool,
    window_hidden: bool,
    exit_requested: bool,
) -> bool {
    prev_tray_active && !curr_tray_active && window_hidden && !exit_requested
}

/// 生成圆角方块底 + 居中白色播放三角的程序化 RGBA 图标（4×4 超采样抗锯齿）。
///
/// 不引入任何图片解码依赖，返回长度为 `size * size * 4` 的 `[R, G, B, A]` 字节数组。
pub fn generate_icon_rgba(size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size as usize) * (size as usize) * 4];
    if size == 0 {
        return out;
    }

    // 4×4 子像素超采样
    const SS: u32 = 4;
    let inv_size = 1.0 / (size as f32);
    let inv_ss = 1.0 / (SS as f32);
    let sample_weight = 1.0 / ((SS * SS) as f32);

    // 归一化圆角矩形参数（留少量边距避免贴边裁切）
    let rect_min = 0.08_f32;
    let rect_max = 0.92_f32;
    let corner_r = 0.22_f32;

    // 居中右向播放三角顶点（视觉重心略微右移）
    let tri_a = (0.36_f32, 0.27_f32);
    let tri_b = (0.36_f32, 0.73_f32);
    let tri_c = (0.74_f32, 0.50_f32);

    for y in 0..size {
        for x in 0..size {
            let mut r_acc = 0.0_f32;
            let mut g_acc = 0.0_f32;
            let mut b_acc = 0.0_f32;
            let mut a_acc = 0.0_f32;

            for sy in 0..SS {
                for sx in 0..SS {
                    let px = (x as f32 + (sx as f32 + 0.5) * inv_ss) * inv_size;
                    let py = (y as f32 + (sy as f32 + 0.5) * inv_ss) * inv_size;

                    if inside_rounded_rect(px, py, rect_min, rect_max, corner_r) {
                        if inside_triangle((px, py), tri_a, tri_b, tri_c) {
                            r_acc += 255.0;
                            g_acc += 255.0;
                            b_acc += 255.0;
                            a_acc += 255.0;
                        } else {
                            // 蓝青渐变底色，辨识度高且深浅面板下都清晰
                            let t = ((px + py) * 0.5).clamp(0.0, 1.0);
                            r_acc += 24.0 + t * 22.0;
                            g_acc += 132.0 + t * 28.0;
                            b_acc += 229.0 - t * 18.0;
                            a_acc += 255.0;
                        }
                    }
                }
            }

            let idx = ((y * size + x) * 4) as usize;
            let alpha = a_acc * sample_weight;
            if alpha > 0.0 {
                // 反预乘恢复直通 RGBA（与 tray-icon / SNI 常见约定一致）
                let inv_a = 1.0 / (alpha / 255.0);
                out[idx] = (r_acc * sample_weight * inv_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 1] = (g_acc * sample_weight * inv_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 2] = (b_acc * sample_weight * inv_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 3] = alpha.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    out
}

/// 将 RGBA 像素缓冲区转换为 ARGB32 网络字节序（`[R, G, B, A] -> [A, R, G, B]`），供 SNI `IconPixmap` 使用。
pub fn rgba_to_argb32(rgba: &[u8]) -> Vec<u8> {
    let (pixels, _remainder) = rgba.as_chunks::<4>();
    let mut argb = Vec::with_capacity(pixels.len() * 4);
    for px in pixels {
        argb.push(px[3]);
        argb.push(px[0]);
        argb.push(px[1]);
        argb.push(px[2]);
    }
    argb
}

fn inside_rounded_rect(x: f32, y: f32, min: f32, max: f32, radius: f32) -> bool {
    let half = (max - min) * 0.5;
    let center = (min + max) * 0.5;
    let dx = (x - center).abs() - (half - radius);
    let dy = (y - center).abs() - (half - radius);
    let outside_x = dx.max(0.0);
    let outside_y = dy.max(0.0);
    let dist = (outside_x * outside_x + outside_y * outside_y).sqrt() + dx.max(dy).min(0.0);
    dist <= radius
}

fn inside_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let c1 = (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0);
    let c2 = (c.0 - b.0) * (p.1 - b.1) - (c.1 - b.1) * (p.0 - b.0);
    let c3 = (a.0 - c.0) * (p.1 - c.1) - (a.1 - c.1) * (p.0 - c.0);
    let has_neg = c1 < 0.0 || c2 < 0.0 || c3 < 0.0;
    let has_pos = c1 > 0.0 || c2 > 0.0 || c3 > 0.0;
    !(has_neg && has_pos)
}

/// 活跃的系统托盘句柄。
///
/// 持有实时 `active` 原子标志（watcher 出现/消失时更新）、独立的状态日志通道，
/// 以及平台后端对象（退出时非阻塞关闭或 drop 移除图标）。
pub struct TrayHandle {
    active: Arc<AtomicBool>,
    status_rx: Receiver<String>,
    inner: PlatformTray,
    stopped: bool,
}

impl TrayHandle {
    fn inactive(status_rx: Receiver<String>) -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            status_rx,
            inner: PlatformTray::None,
            stopped: false,
        }
    }

    /// 查询当前系统托盘是否处于已挂载可用状态（活状态，非启动时快照）。
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// 非阻塞排空托盘状态日志（挂载成功/降级/断开）。
    pub fn drain_status_logs(&self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(msg) = self.status_rx.try_recv() {
            out.push(msg);
        }
        out
    }

    /// 退出时显式关闭托盘并移除图标（非阻塞，绝不卡死退出）。
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.active.store(false, Ordering::Release);
        self.inner.shutdown();
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 启动系统托盘。
///
/// - 应在主线程（`eframe::run_native` 的 `CreationContext` 闭包）中调用；
/// - `tx` 接收菜单/图标产生的 [`TrayCommand`]；
/// - `wake` 在投递命令或状态日志后调用以唤醒 GUI 主循环；
/// - 若设置 `BILIYT_NO_TRAY=1`、无托盘区或初始化失败，静默返回非活跃 [`TrayHandle`] 并写入降级日志。
pub fn start(tx: Sender<TrayCommand>, wake: impl Fn() + Send + Sync + 'static) -> TrayHandle {
    let wake: WakeFn = Arc::new(wake);
    let (status_tx, status_rx) = mpsc::channel();

    if is_tray_disabled_from_env() {
        let _ = status_tx.send(MSG_TRAY_DISABLED_BY_ENV.to_string());
        return TrayHandle::inactive(status_rx);
    }

    platform_start(tx, wake, status_tx, status_rx)
}

#[cfg(target_os = "linux")]
enum PlatformTray {
    None,
    Ksni(Option<ksni::blocking::Handle<linux_impl::BiliYtTray>>),
}

#[cfg(target_os = "linux")]
impl PlatformTray {
    fn shutdown(&mut self) {
        if let Self::Ksni(handle) = self {
            if let Some(h) = handle.take() {
                // 只发关闭请求，绝不调用 `.wait()` 无条件阻塞退出。
                let _ = h.shutdown();
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn platform_start(
    tx: Sender<TrayCommand>,
    wake: WakeFn,
    status_tx: Sender<String>,
    status_rx: Receiver<String>,
) -> TrayHandle {
    use ksni::blocking::TrayMethods;

    let active = Arc::new(AtomicBool::new(false));
    let saw_offline = Arc::new(AtomicBool::new(false));
    let icons = vec![
        linux_impl::build_ksni_icon(ICON_SIZE_32),
        linux_impl::build_ksni_icon(ICON_SIZE_64),
    ];

    let wayland = is_wayland_session();
    let tray = linux_impl::BiliYtTray {
        wayland,
        tx,
        wake: Arc::clone(&wake),
        status_tx: status_tx.clone(),
        active: Arc::clone(&active),
        saw_offline: Arc::clone(&saw_offline),
        icons,
    };

    match tray.assume_sni_available(true).spawn() {
        Ok(handle) => {
            if !saw_offline.load(Ordering::Acquire) {
                active.store(true, Ordering::Release);
                let _ = status_tx.send(tray_mounted_message(wayland).to_string());
                wake();
            }
            TrayHandle {
                active,
                status_rx,
                inner: PlatformTray::Ksni(Some(handle)),
                stopped: false,
            }
        }
        Err(err) => {
            active.store(false, Ordering::Release);
            let _ = status_tx.send(format!(
                "[*] 未探测到可用 D-Bus 系统托盘（{err}），关闭窗口将直接退出。"
            ));
            wake();
            TrayHandle::inactive(status_rx)
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use ksni::menu::StandardItem;
    use ksni::{Icon, MenuItem, OfflineReason, Tray};

    pub(super) fn build_ksni_icon(size: u32) -> Icon {
        let rgba = generate_icon_rgba(size);
        let data = rgba_to_argb32(&rgba);
        Icon {
            width: size as i32,
            height: size as i32,
            data,
        }
    }

    pub(super) struct BiliYtTray {
        pub wayland: bool,
        pub tx: Sender<TrayCommand>,
        pub wake: WakeFn,
        pub status_tx: Sender<String>,
        pub active: Arc<AtomicBool>,
        pub saw_offline: Arc<AtomicBool>,
        pub icons: Vec<Icon>,
    }

    impl BiliYtTray {
        fn send_cmd(&self, cmd: TrayCommand) {
            let _ = self.tx.send(cmd);
            (self.wake)();
        }

        fn send_status(&self, msg: &str) {
            let _ = self.status_tx.send(msg.to_string());
            (self.wake)();
        }
    }

    impl Tray for BiliYtTray {
        const MENU_ON_ACTIVATE: bool = false;

        fn id(&self) -> String {
            "biliyt-player".to_string()
        }

        fn title(&self) -> String {
            crate::version::TRAY_TOOLTIP.to_string()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            self.icons.clone()
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            // Wayland 下左键点图标唤不回最小化的窗口（实测），发了命令
            // 反而会把 MinimizeTracker 的隐藏标记清掉。不如什么都不做。
            if !self.wayland {
                self.send_cmd(TrayCommand::ShowWindow);
            }
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            linux_tray_menu_ids(self.wayland)
                .into_iter()
                .filter_map(|id| match id {
                    None => Some(MenuItem::Separator),
                    Some(id) => {
                        let label = tray_menu_label(id, self.wayland)?;
                        let cmd = menu_id_to_command(id)?;
                        Some(MenuItem::Standard(StandardItem {
                            label: label.to_string(),
                            activate: Box::new(move |this: &mut Self| this.send_cmd(cmd)),
                            ..Default::default()
                        }))
                    }
                })
                .collect()
        }
        fn watcher_online(&self) {
            let was_active = self.active.swap(true, Ordering::AcqRel);
            if !was_active {
                self.send_status(tray_mounted_message(self.wayland));
            }
        }

        fn watcher_offline(&self, _reason: OfflineReason) -> bool {
            let first_offline = !self.saw_offline.swap(true, Ordering::AcqRel);
            let was_active = self.active.swap(false, Ordering::AcqRel);
            if was_active {
                self.send_status(MSG_TRAY_LOST);
            } else if first_offline {
                self.send_status(MSG_TRAY_UNAVAILABLE);
            }
            // 返回 true 让 ksni 继续监听 NameOwnerChanged，以便 watcher 晚到或重启时自动重新注册。
            true
        }
    }
}

#[cfg(target_os = "windows")]
enum PlatformTray {
    None,
    Win(Option<tray_icon::TrayIcon>),
}

#[cfg(target_os = "windows")]
impl PlatformTray {
    fn shutdown(&mut self) {
        if let Self::Win(icon) = self {
            // 先解绑菜单事件回调，再 drop TrayIcon 以移除托盘图标并销毁隐藏 HWND。
            tray_icon::menu::MenuEvent::set_event_handler(None);
            *icon = None;
        }
    }
}

#[cfg(target_os = "windows")]
fn platform_start(
    tx: Sender<TrayCommand>,
    wake: WakeFn,
    status_tx: Sender<String>,
    status_rx: Receiver<String>,
) -> TrayHandle {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let active = Arc::new(AtomicBool::new(false));
    let rgba = generate_icon_rgba(ICON_SIZE_32);
    let icon = match Icon::from_rgba(rgba, ICON_SIZE_32, ICON_SIZE_32) {
        Ok(icon) => icon,
        Err(err) => {
            let _ = status_tx.send(format!(
                "[*] 系统托盘图标创建失败（{err}），关闭窗口将直接退出。"
            ));
            wake();
            return TrayHandle::inactive(status_rx);
        }
    };

    let menu = Menu::new();
    let show = MenuItem::with_id(MENU_ID_SHOW, MENU_LABEL_SHOW, true, None);
    let hide = MenuItem::with_id(MENU_ID_HIDE, MENU_LABEL_HIDE, true, None);
    let sep1 = PredefinedMenuItem::separator();
    let play_clipboard = MenuItem::with_id(
        MENU_ID_PLAY_CLIPBOARD,
        MENU_LABEL_PLAY_CLIPBOARD,
        true,
        None,
    );
    let relogin = MenuItem::with_id(MENU_ID_RELOGIN, MENU_LABEL_RELOGIN, true, None);
    let sep2 = PredefinedMenuItem::separator();
    let quit = MenuItem::with_id(MENU_ID_QUIT, MENU_LABEL_QUIT, true, None);

    if let Err(err) =
        menu.append_items(&[&show, &hide, &sep1, &play_clipboard, &relogin, &sep2, &quit])
    {
        let _ = status_tx.send(format!(
            "[*] 系统托盘菜单创建失败（{err}），关闭窗口将直接退出。"
        ));
        wake();
        return TrayHandle::inactive(status_rx);
    }

    match TrayIconBuilder::new()
        .with_tooltip(crate::version::TRAY_TOOLTIP)
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(true)
        .build()
    {
        Ok(tray_icon) => {
            let icon_tx = tx.clone();
            let icon_wake = Arc::clone(&wake);
            TrayIconEvent::set_event_handler(Some(move |event| match event {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => {
                    let _ = icon_tx.send(TrayCommand::ShowWindow);
                    icon_wake();
                }
                _ => {}
            }));

            let menu_tx = tx;
            let menu_wake = Arc::clone(&wake);
            MenuEvent::set_event_handler(Some(Arc::new(move |event| {
                if let Some(cmd) = menu_id_to_command(event.id().as_ref()) {
                    let _ = menu_tx.send(cmd);
                    menu_wake();
                }
            })));

            active.store(true, Ordering::Release);
            let _ = status_tx.send(MSG_TRAY_MOUNTED.to_string());
            wake();

            TrayHandle {
                active,
                status_rx,
                inner: PlatformTray::Win(Some(tray_icon)),
                stopped: false,
            }
        }
        Err(err) => {
            active.store(false, Ordering::Release);
            let _ = status_tx.send(format!(
                "[*] 系统托盘挂载失败（{err}），关闭窗口将直接退出。"
            ));
            wake();
            TrayHandle::inactive(status_rx)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
enum PlatformTray {
    None,
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl PlatformTray {
    fn shutdown(&mut self) {}
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn platform_start(
    _tx: Sender<TrayCommand>,
    wake: WakeFn,
    status_tx: Sender<String>,
    status_rx: Receiver<String>,
) -> TrayHandle {
    let _ = status_tx.send(MSG_TRAY_UNAVAILABLE.to_string());
    wake();
    TrayHandle::inactive(status_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_generation_and_argb32_conversion() {
        let rgba32 = generate_icon_rgba(ICON_SIZE_32);
        assert_eq!(rgba32.len(), (ICON_SIZE_32 * ICON_SIZE_32 * 4) as usize);

        // 角落留有透明边距
        assert_eq!(rgba32[3], 0);
        // 中心（播放三角内部）为纯白不透明
        let center_idx = (((ICON_SIZE_32 / 2) * ICON_SIZE_32 + (ICON_SIZE_32 / 2)) * 4) as usize;
        assert_eq!(rgba32[center_idx], 255);
        assert_eq!(rgba32[center_idx + 1], 255);
        assert_eq!(rgba32[center_idx + 2], 255);
        assert_eq!(rgba32[center_idx + 3], 255);

        // 背景像素（圆角矩形内部但三角形外）应为不透明非白色
        let bg_idx = ((6 * ICON_SIZE_32 + 16) * 4) as usize;
        assert_eq!(rgba32[bg_idx + 3], 255);
        assert!(rgba32[bg_idx + 2] > rgba32[bg_idx]);

        // 64x64 尺寸正确
        let rgba64 = generate_icon_rgba(ICON_SIZE_64);
        assert_eq!(rgba64.len(), (ICON_SIZE_64 * ICON_SIZE_64 * 4) as usize);

        // RGBA -> ARGB32 网络字节序转换
        let sample = vec![10, 20, 30, 200, 1, 2, 3, 255, 99]; // 末尾不足 4 字节应安全忽略
        assert_eq!(rgba_to_argb32(&sample), vec![200, 10, 20, 30, 255, 1, 2, 3]);

        let argb32 = rgba_to_argb32(&rgba32);
        assert_eq!(argb32.len(), rgba32.len());
        assert_eq!(&argb32[0..4], &[0, 0, 0, 0]);
        assert_eq!(&argb32[center_idx..center_idx + 4], &[255, 255, 255, 255]);
        assert_eq!(argb32[bg_idx], rgba32[bg_idx + 3]);
        assert_eq!(argb32[bg_idx + 1], rgba32[bg_idx]);
        assert_eq!(argb32[bg_idx + 2], rgba32[bg_idx + 1]);
        assert_eq!(argb32[bg_idx + 3], rgba32[bg_idx + 2]);
    }

    #[test]
    fn menu_id_mapping_covers_all_commands() {
        assert_eq!(
            menu_id_to_command(MENU_ID_SHOW),
            Some(TrayCommand::ShowWindow)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_HIDE),
            Some(TrayCommand::HideWindow)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_PLAY_CLIPBOARD),
            Some(TrayCommand::PlayFromClipboard)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_RELOGIN),
            Some(TrayCommand::Relogin)
        );
        assert_eq!(menu_id_to_command(MENU_ID_QUIT), Some(TrayCommand::Quit));
        assert_eq!(menu_id_to_command("unknown"), None);
        assert_eq!(menu_id_to_command(""), None);
    }

    #[test]
    fn close_decision_matrix() {
        assert_eq!(decide_close_action(true, false), CloseDecision::HideToTray);
        assert_eq!(decide_close_action(true, true), CloseDecision::AllowExit);
        assert_eq!(decide_close_action(false, false), CloseDecision::AllowExit);
        assert_eq!(decide_close_action(false, true), CloseDecision::AllowExit);
    }

    #[test]
    fn minimize_tracker_edge_trigger_and_loop_guard() {
        let mut tracker = MinimizeTracker::new();

        // 托盘不在：最小化照常，不隐藏
        assert!(!tracker.observe(Some(true), false, false));
        // 若托盘在窗口已最小化时晚到，不得把它当成新的上升沿
        assert!(!tracker.observe(Some(true), true, false));
        // 恢复正常后再最小化 -> 上升沿触发隐藏
        assert!(!tracker.observe(Some(false), true, false));
        assert!(tracker.observe(Some(true), true, false));
        // 隐藏期间保持 minimized=true 不重复触发
        assert!(!tracker.observe(Some(true), true, false));

        // 恢复窗口：若前几帧 OS 仍报 minimized=true，必须被屏蔽防回环
        tracker.mark_restoring();
        assert!(!tracker.observe(Some(true), true, false));
        assert!(!tracker.observe(Some(true), true, false));
        // 真正看到非最小化后解除屏蔽，再最小化又能触发
        assert!(!tracker.observe(Some(false), true, false));
        assert!(tracker.observe(Some(true), true, false));

        // Wayland 不报最小化（None 或 Some(false)）永不触发
        tracker.mark_restoring();
        assert!(!tracker.observe(None, true, false));
        assert!(!tracker.observe(Some(false), true, false));

        // 主动退出时不拦截最小化
        assert!(!tracker.observe(Some(true), true, true));

        // 主动隐藏到托盘后不重复触发
        tracker.mark_restoring();
        tracker.mark_hidden();
        assert!(!tracker.observe(Some(true), true, false));
    }

    #[test]
    fn wayland_copy_never_promises_tray_restore() {
        // 2026-12-21 隔离 GNOME 50 实测出来的事实，钉死免得以后又写回去：
        // Wayland 下托盘唤不回窗口，只有 dash / 活动视图能。
        for msg in [
            hide_window_message(true),
            minimize_window_message(true),
            tray_mounted_message(true),
            tray_lost_restore_message(true),
        ] {
            assert!(!msg.contains("从托盘图标恢复"), "{msg}");
            assert!(!msg.contains("最小化到系统托盘"), "{msg}");
            assert!(!msg.contains("已自动恢复"), "{msg}");
            assert!(msg.contains("dash"), "{msg}");
            assert!(msg.contains("活动视图"), "{msg}");
        }
        assert!(hide_window_message(true).contains("托盘右键可退出"));

        // X11 / Windows 保持原文案，一个字不动
        assert_eq!(
            hide_window_message(false),
            "[*] 已最小化到系统托盘，可从托盘图标恢复或右键退出。"
        );
        assert_eq!(
            minimize_window_message(false),
            "[*] 窗口已最小化到系统托盘。"
        );
        assert_eq!(
            tray_mounted_message(false),
            "[+] 系统托盘已挂载，关闭窗口会最小化到托盘。"
        );
        assert_eq!(
            tray_lost_restore_message(false),
            "[*] 托盘已断开，已自动恢复主窗口显示。"
        );
    }

    #[test]
    fn wayland_menu_drops_the_dead_show_item() {
        let wayland = linux_tray_menu_ids(true);
        assert!(!wayland.contains(&Some(MENU_ID_SHOW)));
        assert_eq!(wayland.iter().filter(|id| id.is_some()).count(), 4);
        // 退出必须还在——它是 Wayland 下托盘最有用的那一项
        assert_eq!(wayland.last().copied(), Some(Some(MENU_ID_QUIT)));
        assert_eq!(tray_menu_label(MENU_ID_HIDE, true), Some("最小化窗口"));

        let x11 = linux_tray_menu_ids(false);
        assert_eq!(x11.first().copied(), Some(Some(MENU_ID_SHOW)));
        assert_eq!(x11.iter().filter(|id| id.is_some()).count(), 5);
        assert_eq!(tray_menu_label(MENU_ID_HIDE, false), Some("隐藏到托盘"));
        assert_eq!(tray_menu_label("unknown", true), None);

        // 菜单里出现的每一项都得有文案和命令，不然 ksni 那边会静默少一项
        for w in [true, false] {
            for id in linux_tray_menu_ids(w).into_iter().flatten() {
                assert!(tray_menu_label(id, w).is_some(), "{id}");
                assert!(menu_id_to_command(id).is_some(), "{id}");
            }
        }
    }

    #[test]
    fn no_tray_env_parsing() {
        assert!(is_tray_disabled_value(Some("1")));
        assert!(is_tray_disabled_value(Some(" 1 ")));
        assert!(!is_tray_disabled_value(None));
        assert!(!is_tray_disabled_value(Some("")));
        assert!(!is_tray_disabled_value(Some("0")));
        assert!(!is_tray_disabled_value(Some("true")));
    }

    #[test]
    fn restore_on_tray_lost_matrix() {
        // 藏着 + 托盘刚断开 + 非退出 -> 自动恢复
        assert!(should_restore_on_tray_lost(true, false, true, false));
        // 可见 + 托盘断开 -> 不动（不抢焦点）
        assert!(!should_restore_on_tray_lost(true, false, false, false));
        // 藏着 + 托盘仍活跃 -> 不动
        assert!(!should_restore_on_tray_lost(true, true, true, false));
        // 藏着 + 托盘本来就不活跃 -> 不动
        assert!(!should_restore_on_tray_lost(false, false, true, false));
        // 藏着 + 托盘刚上线 -> 不动
        assert!(!should_restore_on_tray_lost(false, true, true, false));
        // 主动退出过程中即使藏着且托盘关闭，也不恢复
        assert!(!should_restore_on_tray_lost(true, false, true, true));

        // 顺带验证 MinimizeTracker::is_hidden() 与状态同步一致
        let mut tracker = MinimizeTracker::new();
        assert!(!tracker.is_hidden());
        tracker.mark_hidden();
        assert!(tracker.is_hidden());
        tracker.mark_restoring();
        assert!(!tracker.is_hidden());
        assert!(!tracker.observe(Some(false), true, false));
        assert!(tracker.observe(Some(true), true, false));
        assert!(tracker.is_hidden());
    }

    #[test]
    fn disabled_tray_handle_reports_inactive_and_status() {
        let (_tx, rx) = mpsc::channel();
        let mut handle = TrayHandle::inactive(rx);
        assert!(!handle.is_active());
        assert!(handle.drain_status_logs().is_empty());
        handle.shutdown();
        handle.shutdown(); // 幂等
        assert!(!handle.is_active());
    }
}
