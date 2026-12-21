//! 平台能力接线层（只依赖 `biliyt-platform` 冻结 trait，不写任何平台 FFI 或 cfg 后端）。
//!
//! 后端接入前由 `main.rs` 组装降级 [`PlatformBundle::unavailable`]；
//! 当后端（Windows / Linux）就绪时，本模块的真实接线路径会自动查能力、启动监听、
//! 注册协议、读取剪贴板、转发单实例热唤起消息。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use biliyt_core::link::ProtocolLaunch;
use biliyt_platform::{
    acquire_or_forward_activation, resolve_proxy, ClipboardCapability, ClipboardWatch,
    ClipboardWatcher, CredentialStore, DepChecker, HardwareProbe, MediaPause, MpvIpc,
    PlatformError, PlatformResult, ProcessGuard, ProtocolRegistrar, ProtocolRegistrationStatus,
    ResolvedProxy, Sessdata, SingleInstance, StartupAction, SystemProxy,
};

/// 启动剪贴板后台监听的结果。
#[derive(Debug)]
pub enum ClipboardStartResult {
    /// 已成功启动后台监听，调用方须持有 [`ClipboardWatch`] 至退出并显式 `.stop()`。
    Started(ClipboardWatch),
    /// 当前会话不支持后台监听（例如 Wayland），必须向用户显示 `reason`。
    Unsupported { reason: String },
    /// 后端缺失或启动失败。
    Failed { reason: String },
}

/// 跨平台能力集合（每个字段对应 `biliyt-platform` 冻结的 trait 对象）。
#[derive(Clone, Default)]
pub struct PlatformBundle {
    pub clipboard: Option<Arc<dyn ClipboardWatcher>>,
    pub single_instance: Option<Arc<dyn SingleInstance>>,
    pub system_proxy: Option<Arc<dyn SystemProxy>>,
    pub hardware: Option<Arc<dyn HardwareProbe>>,
    pub process_guard: Option<Arc<dyn ProcessGuard>>,
    pub mpv_ipc: Option<Arc<dyn MpvIpc>>,
    pub media_pause: Option<Arc<dyn MediaPause>>,
    pub protocol_registrar: Option<Arc<dyn ProtocolRegistrar>>,
    pub dep_checker: Option<Arc<dyn DepChecker>>,
    pub credential_store: Option<Arc<dyn CredentialStore>>,
    pub config_dir: Option<PathBuf>,
}

impl PlatformBundle {
    /// 构造「所有平台后端尚未接入」的降级集合。
    pub fn unavailable() -> Self {
        Self::default()
    }

    /// 列出尚未接入的能力中文名（供 GUI 启动日志明确告知用户）。
    pub fn missing_capabilities(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.clipboard.is_none() {
            missing.push("剪贴板");
        }
        if self.single_instance.is_none() {
            missing.push("单实例守卫");
        }
        if self.system_proxy.is_none() {
            missing.push("系统代理");
        }
        if self.hardware.is_none() {
            missing.push("硬件探测");
        }
        if self.process_guard.is_none() {
            missing.push("进程管理");
        }
        if self.mpv_ipc.is_none() {
            missing.push("mpv IPC");
        }
        if self.media_pause.is_none() {
            missing.push("媒体暂停");
        }
        if self.protocol_registrar.is_none() {
            missing.push("协议注册");
        }
        if self.dep_checker.is_none() {
            missing.push("依赖检查");
        }
        if self.credential_store.is_none() {
            missing.push("凭据存储");
        }
        missing
    }

    /// 查询能力并启动剪贴板后台监听（后端在场时走真实路径）。
    pub fn start_clipboard_watch(&self, poll_interval: Duration) -> ClipboardStartResult {
        let Some(cb) = self.clipboard.as_ref() else {
            return ClipboardStartResult::Unsupported {
                reason: "当前版本尚未接入平台剪贴板后端".to_string(),
            };
        };
        match cb.capability() {
            ClipboardCapability::UnsupportedBackground { reason } => {
                ClipboardStartResult::Unsupported { reason }
            }
            ClipboardCapability::Supported => match cb.start_watch(poll_interval) {
                Ok(watch) => ClipboardStartResult::Started(watch),
                Err(PlatformError::Unsupported(reason)) => {
                    ClipboardStartResult::Unsupported { reason }
                }
                Err(err) => ClipboardStartResult::Failed {
                    reason: err.to_string(),
                },
            },
        }
    }

    /// 主动读取一次剪贴板文本（用于「刷新监听」主动读取）。
    pub fn read_clipboard_text(&self) -> PlatformResult<String> {
        let Some(cb) = self.clipboard.as_ref() else {
            return Err(PlatformError::Unsupported(
                "当前版本尚未接入平台剪贴板后端".to_string(),
            ));
        };
        cb.read_text()
    }

    /// 单实例抢占或热唤起转发（仅走本机 IPC，绝不碰剪贴板）。
    pub fn acquire_single_instance(
        &self,
        launch: Option<&ProtocolLaunch>,
    ) -> PlatformResult<Option<StartupAction>> {
        let Some(si) = self.single_instance.as_ref() else {
            return Ok(None);
        };
        acquire_or_forward_activation(&**si, launch).map(Some)
    }

    /// 注册 `biliyt://` 自定义协议（失败返回 Err，启动路径仅记日志不阻断）。
    pub fn ensure_protocol_registered(
        &self,
        exe_path: &Path,
        force: bool,
    ) -> PlatformResult<ProtocolRegistrationStatus> {
        let Some(reg) = self.protocol_registrar.as_ref() else {
            return Err(PlatformError::Unsupported(
                "当前版本尚未接入协议注册后端".to_string(),
            ));
        };
        reg.ensure_registered(exe_path, force)
    }

    /// 注销 `biliyt://` 自定义协议。
    pub fn unregister_protocol(&self) -> PlatformResult<bool> {
        let Some(reg) = self.protocol_registrar.as_ref() else {
            return Err(PlatformError::Unsupported(
                "当前版本尚未接入协议注册后端".to_string(),
            ));
        };
        reg.unregister()
    }

    /// 解析系统与环境变量代理。
    pub fn resolve_proxy(&self) -> Option<ResolvedProxy> {
        let sys = self.system_proxy.as_ref()?;
        Some(resolve_proxy(&**sys))
    }

    /// 读取持久化登录态（未接入后端时返回空凭据）。
    pub fn load_sessdata(&self) -> PlatformResult<Sessdata> {
        let Some(store) = self.credential_store.as_ref() else {
            return Ok(Sessdata::empty());
        };
        store.load_sessdata()
    }

    /// 保存登录态（未接入后端时返回 Unsupported）。
    pub fn save_sessdata(&self, sessdata: &Sessdata) -> PlatformResult<()> {
        let Some(store) = self.credential_store.as_ref() else {
            return Err(PlatformError::Unsupported(
                "当前版本尚未接入凭据存储后端".to_string(),
            ));
        };
        store.save_sessdata(sessdata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use biliyt_core::link::ProtocolLaunch;
    use biliyt_platform::{
        ActivationMessage, ClipboardEvent, SingleInstanceListener, SingleInstanceOutcome,
        WorkerHandle,
    };

    struct FakeClipboard {
        cap: ClipboardCapability,
        text: String,
    }

    impl ClipboardWatcher for FakeClipboard {
        fn capability(&self) -> ClipboardCapability {
            self.cap.clone()
        }

        fn read_text(&self) -> PlatformResult<String> {
            Ok(self.text.clone())
        }

        fn start_watch(&self, _poll_interval: Duration) -> PlatformResult<ClipboardWatch> {
            match &self.cap {
                ClipboardCapability::Supported => {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(ClipboardEvent {
                        text: self.text.clone(),
                    });
                    Ok(ClipboardWatch {
                        receiver: rx,
                        handle: WorkerHandle::inert(),
                    })
                }
                ClipboardCapability::UnsupportedBackground { reason } => {
                    Err(PlatformError::Unsupported(reason.clone()))
                }
            }
        }
    }

    struct FakeSingleInstance {
        already_running: bool,
        forwarded: Arc<AtomicBool>,
    }

    impl SingleInstance for FakeSingleInstance {
        fn acquire(&self) -> PlatformResult<SingleInstanceOutcome> {
            if self.already_running {
                Ok(SingleInstanceOutcome::AlreadyRunning)
            } else {
                let (_tx, rx) = mpsc::channel();
                Ok(SingleInstanceOutcome::Primary(SingleInstanceListener {
                    receiver: rx,
                    handle: WorkerHandle::inert(),
                }))
            }
        }

        fn forward_activation(&self, _msg: &ActivationMessage) -> PlatformResult<()> {
            self.forwarded.store(true, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn unavailable_bundle_degrades_gracefully() {
        let bundle = PlatformBundle::unavailable();
        assert_eq!(bundle.missing_capabilities().len(), 10);
        assert!(matches!(
            bundle.start_clipboard_watch(Duration::from_millis(300)),
            ClipboardStartResult::Unsupported { .. }
        ));
        assert!(bundle.read_clipboard_text().is_err());
        assert!(bundle.acquire_single_instance(None).unwrap().is_none());
        assert!(bundle.unregister_protocol().is_err());
        assert!(bundle.load_sessdata().unwrap().is_empty());
    }

    #[test]
    fn wired_clipboard_and_wayland_unsupported_work() {
        let ok_bundle = PlatformBundle {
            clipboard: Some(Arc::new(FakeClipboard {
                cap: ClipboardCapability::Supported,
                text: "BV1xx411c7mD".to_string(),
            })),
            ..PlatformBundle::unavailable()
        };
        assert_eq!(ok_bundle.read_clipboard_text().unwrap(), "BV1xx411c7mD");
        match ok_bundle.start_clipboard_watch(Duration::from_millis(300)) {
            ClipboardStartResult::Started(watch) => {
                assert_eq!(watch.receiver.recv().unwrap().text, "BV1xx411c7mD");
                watch.stop();
            }
            other => panic!("expected Started, got {other:?}"),
        }

        let wl_bundle = PlatformBundle {
            clipboard: Some(Arc::new(FakeClipboard {
                cap: ClipboardCapability::UnsupportedBackground {
                    reason: "Wayland 不支持后台监听".to_string(),
                },
                text: String::new(),
            })),
            ..PlatformBundle::unavailable()
        };
        match wl_bundle.start_clipboard_watch(Duration::from_millis(300)) {
            ClipboardStartResult::Unsupported { reason } => {
                assert!(reason.contains("Wayland"));
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn wired_single_instance_forwards_when_already_running() {
        let forwarded = Arc::new(AtomicBool::new(false));
        let bundle = PlatformBundle {
            single_instance: Some(Arc::new(FakeSingleInstance {
                already_running: true,
                forwarded: Arc::clone(&forwarded),
            })),
            ..PlatformBundle::unavailable()
        };
        let launch = ProtocolLaunch {
            url: "https://www.bilibili.com/video/BV1xx411c7mD".to_string(),
            page_paused: true,
        };
        let action = bundle
            .acquire_single_instance(Some(&launch))
            .unwrap()
            .unwrap();
        assert!(matches!(
            action,
            StartupAction::Forwarded(ActivationMessage::OpenUrl {
                page_paused: true,
                ..
            })
        ));
        assert!(forwarded.load(Ordering::Acquire));
    }
}
