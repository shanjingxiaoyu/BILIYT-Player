#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! BiliYTPlayer 主程序入口。
//!
//! 负责参数解析（`--register-protocol` / `--unregister-protocol` / `biliyt://`）、
//! 单实例守卫抢占/热唤起转发，然后装配平台后端并启动 egui 主窗口：
//! - Linux 下组装完整 [`biliyt_platform::linux::LinuxPlatform`] 后端集合（失败时记日志并降级）；
//! - Windows 下组装完整 `biliyt_platform::win` 后端集合（10 项原生/通用能力 + 默认配置目录，其中 `mpv_ipc` 尊重 `BILIYT_IPC_PATH`）；
//! - 其它平台暂保持 [`PlatformBundle::unavailable`]。
//!
//! Windows Release 子系统取舍：
//! - 启用 `windows_subsystem = "windows"` 避免双击弹出黑框（对齐 legacy PyInstaller `--windowed`）；
//! - 副作用是 Windows Release 无控制台，`eprintln!` 不可见；
//! - 按红线 22，绝不为此在 Release 默认开启落盘日志：失败路径统一返回非零 `ExitCode::FAILURE`
//!   并尽力写入 `dev_log`（Debug 构建或显式设置 `BILIYTPLAYER_LOG=1` 时可留痕排障）。

use std::process::ExitCode;
use std::sync::Arc;

use biliyt_app::app::{default_native_options, AppConfig, BiliYtApp, QrTransportFactory};
use biliyt_app::dev_log::DevLogger;
use biliyt_app::platform_bundle::PlatformBundle;
use biliyt_app::playback::{build_bili_sessdata_verifier, PlaybackConfig, RealPlaybackEngine};
use biliyt_app::tray;
use biliyt_app::tray_hook::TrayHook;
use biliyt_app::version;
use biliyt_core::link::parse_protocol_url;
use biliyt_net::BiliQrTransport;
use biliyt_platform::StartupAction;

fn build_platform_bundle() -> (PlatformBundle, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        use biliyt_platform::linux::{LinuxPaths, LinuxPlatform};

        let paths = LinuxPaths::from_env();
        if let Err(err) = paths.ensure_runtime_dir() {
            let note = format!(
                "初始化 Linux 运行时目录（{}）失败：{err}；已降级为无平台后端模式。",
                paths.runtime_dir.display()
            );
            return (PlatformBundle::unavailable(), Some(note));
        }

        let linux = LinuxPlatform::with_paths(paths);
        let bundle = PlatformBundle {
            clipboard: Some(linux.clipboard),
            single_instance: Some(linux.single_instance),
            system_proxy: Some(linux.system_proxy),
            hardware: Some(linux.hardware),
            process_guard: Some(linux.process_guard),
            mpv_ipc: Some(linux.mpv_ipc),
            media_pause: Some(linux.media_pause),
            protocol_registrar: Some(linux.protocol_registrar),
            dep_checker: Some(linux.dep_checker),
            credential_store: Some(linux.credential_store),
            config_dir: Some(linux.paths.config_dir),
        };
        (bundle, None)
    }

    #[cfg(windows)]
    {
        use biliyt_platform::win::{
            config_dir, credential_store, default_mpv_ipc, WindowsClipboard, WindowsDepChecker,
            WindowsHardwareProbe, WindowsMediaPause, WindowsProcessGuard, WindowsProtocolRegistrar,
            WindowsSingleInstance, WindowsSystemProxy,
        };

        let bundle = PlatformBundle {
            clipboard: Some(Arc::new(WindowsClipboard::new())),
            single_instance: Some(Arc::new(WindowsSingleInstance::new())),
            system_proxy: Some(Arc::new(WindowsSystemProxy::new())),
            hardware: Some(Arc::new(WindowsHardwareProbe::new())),
            process_guard: Some(Arc::new(WindowsProcessGuard::new())),
            mpv_ipc: Some(Arc::new(default_mpv_ipc())),
            media_pause: Some(Arc::new(WindowsMediaPause::new())),
            protocol_registrar: Some(Arc::new(WindowsProtocolRegistrar::new())),
            dep_checker: Some(Arc::new(WindowsDepChecker::new())),
            credential_store: Some(Arc::new(credential_store())),
            config_dir: Some(config_dir()),
        };
        (bundle, None)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        (PlatformBundle::unavailable(), None)
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let (bundle, bundle_init_warn) = build_platform_bundle();
    let logger = DevLogger::from_env(bundle.config_dir.clone());
    if let Some(warn) = bundle_init_warn {
        eprintln!("{warn}");
        logger.log("PLAT", &warn);
    }

    if args.iter().skip(1).any(|a| a == "--unregister-protocol") {
        return match bundle.unregister_protocol() {
            Ok(removed) => {
                logger.log(
                    "PROTO",
                    if removed {
                        "已注销 biliyt:// 协议"
                    } else {
                        "未找到已注册的 biliyt:// 协议"
                    },
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("无法注销 biliyt:// 协议：{err}");
                logger.log("PROTO", &format!("注销失败: {err}"));
                ExitCode::FAILURE
            }
        };
    }

    if args.iter().skip(1).any(|a| a == "--register-protocol") {
        let exe_path = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("无法获取当前可执行文件路径：{err}");
                logger.log("PROTO", &format!("获取当前可执行文件路径失败: {err}"));
                return ExitCode::FAILURE;
            }
        };
        return match bundle.ensure_protocol_registered(&exe_path, true) {
            Ok(_) => {
                logger.log("PROTO", "已注册 biliyt:// 协议");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("无法注册 biliyt:// 协议：{err}");
                logger.log("PROTO", &format!("注册失败: {err}"));
                ExitCode::FAILURE
            }
        };
    }

    // 解析 biliyt:// 冷启动链接；非法协议参数（如 file://）直接丢弃退出，对齐 legacy。
    let (saw_proto, launch_url) = parse_protocol_url(&args);
    if saw_proto && launch_url.is_none() {
        logger.log("PROTO", "收到非法 biliyt:// 参数，已丢弃退出");
        return ExitCode::SUCCESS;
    }

    // 单实例抢占 / 热唤起转发（无后端时降级直接开窗）。
    let (activation_listener, initial_url) =
        match bundle.acquire_single_instance(launch_url.as_deref()) {
            Ok(Some(StartupAction::Forwarded(_))) => {
                logger.log("INST", "已向运行中的主实例转发唤起消息，退出");
                return ExitCode::SUCCESS;
            }
            Ok(Some(StartupAction::Primary {
                listener,
                initial_url,
            })) => (Some(listener), initial_url),
            Ok(None) => (None, launch_url),
            Err(err) => {
                logger.log("INST", &format!("单实例守卫失败，降级启动: {err}"));
                (None, launch_url)
            }
        };

    // 生产 QR 传输工厂（惰性创建，只有用户主动点击「重新登录」时才创建客户端）。
    let qr_factory: QrTransportFactory = Arc::new(|| {
        BiliQrTransport::with_default()
            .map(|t| Box::new(t) as Box<dyn biliyt_core::qr::QrTransport + Send>)
    });

    // 生产态扫码验证器（惰性创建客户端，仅在扫码成功后于后台线程调用）
    let sessdata_verifier = build_bili_sessdata_verifier(None);

    let options = default_native_options();
    let app_bundle = bundle;
    let exit_logger = logger.clone();
    let res = eframe::run_native(
        version::SINGLE_INSTANCE_ID,
        options,
        Box::new(move |cc| {
            let wake_ctx = cc.egui_ctx.clone();
            let engine_cfg = PlaybackConfig::production(app_bundle.clone(), logger.clone());
            let engine = RealPlaybackEngine::new(engine_cfg, move || {
                wake_ctx.request_repaint();
            });
            let (tray_tx, tray_hook) = TrayHook::pair();
            let tray_wake_ctx = cc.egui_ctx.clone();
            let tray_handle = tray::start(tray_tx, move || {
                tray_wake_ctx.request_repaint();
            });
            let config = AppConfig {
                bundle: app_bundle,
                engine: Box::new(engine),
                initial_url,
                activation_listener,
                tray_hook: Some(tray_hook),
                tray_handle: Some(tray_handle),
                qr_transport_factory: Some(qr_factory),
                sessdata_verifier: Some(sessdata_verifier),
                logger,
                skip_auto_init: false,
            };
            Ok(Box::new(BiliYtApp::new(cc, config)))
        }),
    );

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("GUI 启动失败：{err}");
            exit_logger.log("GUI", &format!("GUI 启动失败: {err}"));
            ExitCode::FAILURE
        }
    }
}
