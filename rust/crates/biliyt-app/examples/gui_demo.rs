//! 离线 GUI 截图演示（仅供 Xvfb 渲染验证，不联网、不扫码、不启动 mpv）。
//!
//! 用法：
//! `cargo run -p biliyt-app --example gui_demo -- <main|wayland|qr|qr_failed>`

use biliyt_app::app::{default_native_options, AppConfig, BiliYtApp};
use biliyt_app::dev_log::DevLogger;
use biliyt_app::engine::UnavailablePlaybackEngine;
use biliyt_app::platform_bundle::PlatformBundle;
use biliyt_app::qr_dialog::QrLoginMode;
use biliyt_app::state::{HistoryEntry, MonitorStatus};
use biliyt_app::version;

fn seed_common(app: &mut BiliYtApp) {
    app.state
        .push_log("01:20:01", "[+] 本地配置已加载，正在检查运行环境…");
    app.state
        .push_log("01:20:02", "[+] 已载入本地登录态（演示假数据）。");
    app.state.push_log(
        "01:20:03",
        "[*] 监听中 — 复制 B 站 / YouTube 链接即可播放。",
    );
    app.state.push_log("01:21:14", ">> bili:BV1xx411c7mD (P1)");
    app.state
        .push_log("01:21:15", "[+] 已解析：4K HDR / 杜比全景声（演示）");
    app.state.push_log(
        "01:22:30",
        "[*] 收到长标题演示日志：验证中文换行与滚动区底端对齐不会截断文字。",
    );

    app.state.push_history(HistoryEntry {
        time: "01:18".to_string(),
        platform: "B站".to_string(),
        vid: "BV1xx411c7mD".to_string(),
        title: "超长中文标题演示：深入理解分布式系统一致性与现代桌面端播放器架构设计".to_string(),
        quality: "4K HDR".to_string(),
        audio: "杜比全景声".to_string(),
    });
    app.state.push_history(HistoryEntry {
        time: "01:21".to_string(),
        platform: "YT".to_string(),
        vid: "dQw4w9WgXcQ".to_string(),
        title: "4K 60fps HDR 风景测试短片（冰岛极光与雪山延时摄影）".to_string(),
        quality: "2160p60".to_string(),
        audio: "Opus".to_string(),
    });
    app.state.push_history(HistoryEntry {
        time: "01:24".to_string(),
        platform: "番剧".to_string(),
        vid: "ep123456".to_string(),
        title: "演示番剧 第 01 话：深夜的虚拟显示测试".to_string(),
        quality: "1080P+".to_string(),
        audio: "Hi-Res".to_string(),
    });
}

fn main() -> eframe::Result {
    let scenario = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "main".to_string());

    let options = default_native_options();
    eframe::run_native(
        version::SINGLE_INSTANCE_ID,
        options,
        Box::new(move |cc| {
            let config = AppConfig {
                bundle: PlatformBundle::unavailable(),
                engine: Box::new(UnavailablePlaybackEngine),
                initial_url: None,
                activation_listener: None,
                tray_hook: None,
                tray_handle: None,
                qr_transport_factory: None,
                sessdata_verifier: None,
                logger: DevLogger::disabled(),
                skip_auto_init: true,
            };
            let mut app = BiliYtApp::new(cc, config);
            seed_common(&mut app);

            match scenario.as_str() {
                "wayland" => {
                    app.state
                        .set_monitor_status(MonitorStatus::UnsupportedBackground {
                            reason: "当前 Wayland 会话不允许后台全局读取剪贴板".to_string(),
                        });
                    app.state.push_log(
                        "01:22:45",
                        "[*] 已切换为手动触发模式，可点击下方按钮或使用 biliyt:// 唤起。",
                    );
                }
                "qr" => {
                    app.state.set_monitor_status(MonitorStatus::Listening);
                    app.qr_dialog.open_static_qr(
                        QrLoginMode::Relogin,
                        "https://example.com/biliyt-demo-qr-do-not-scan",
                        "请用 B 站 App 扫码登录",
                    );
                }
                "qr_failed" => {
                    app.state.set_monitor_status(MonitorStatus::Listening);
                    app.qr_dialog.open_static_failed(
                        QrLoginMode::Relogin,
                        "[!] 二维码申请失败：网络连接超时（演示数据）",
                    );
                }
                _ => {
                    app.state.set_monitor_status(MonitorStatus::Listening);
                }
            }

            Ok(Box::new(app))
        }),
    )
}
