//! 系统托盘命令接缝（纯定义，不依赖任何托盘库）。
//!
//! 后续系统托盘后端只需持有 `mpsc::Sender<TrayCommand>` 并向 GUI 投递命令，
//! 主窗 `app.rs` 已完整接上所有命令（`ViewportCommand::Visible`/`Focus`、
//! 从剪贴板播放、重新登录、正常退出）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

/// 托盘菜单/图标向主窗口发送的命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    HideWindow,
    PlayFromClipboard,
    Relogin,
    Quit,
}

/// 窗口可见性变化通知回调（供未来托盘更新「显示/隐藏」菜单文案）。
pub type VisibilityCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// 托盘命令接收端与窗口可见性状态。
pub struct TrayHook {
    rx: Receiver<TrayCommand>,
    visible: Arc<AtomicBool>,
    on_visibility_change: Option<VisibilityCallback>,
}

impl TrayHook {
    /// 创建命令通道对 `(sender, hook)`。
    pub fn pair() -> (Sender<TrayCommand>, Self) {
        let (tx, rx) = mpsc::channel();
        (
            tx,
            Self {
                rx,
                visible: Arc::new(AtomicBool::new(true)),
                on_visibility_change: None,
            },
        )
    }

    /// 绑定窗口可见性变更回调。
    pub fn with_visibility_callback(mut self, cb: VisibilityCallback) -> Self {
        self.on_visibility_change = Some(cb);
        self
    }

    /// 非阻塞排空所有待处理托盘命令。
    pub fn drain(&self) -> Vec<TrayCommand> {
        let mut cmds = Vec::new();
        while let Ok(cmd) = self.rx.try_recv() {
            cmds.push(cmd);
        }
        cmds
    }

    /// 更新当前窗口可见性并触发可选回调。
    pub fn set_visible(&self, visible: bool) {
        let prev = self.visible.swap(visible, Ordering::AcqRel);
        if prev != visible {
            if let Some(cb) = self.on_visibility_change.as_ref() {
                cb(visible);
            }
        }
    }

    /// 查询当前记录的窗口可见性。
    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn tray_hook_drains_commands_and_notifies_visibility() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let (tx, hook) = TrayHook::pair();
        let hook = hook.with_visibility_callback(Arc::new(move |v| {
            seen_cb.lock().unwrap().push(v);
        }));

        tx.send(TrayCommand::HideWindow).unwrap();
        tx.send(TrayCommand::PlayFromClipboard).unwrap();
        tx.send(TrayCommand::ShowWindow).unwrap();
        tx.send(TrayCommand::Relogin).unwrap();
        tx.send(TrayCommand::Quit).unwrap();

        assert_eq!(
            hook.drain(),
            vec![
                TrayCommand::HideWindow,
                TrayCommand::PlayFromClipboard,
                TrayCommand::ShowWindow,
                TrayCommand::Relogin,
                TrayCommand::Quit,
            ]
        );
        assert!(hook.drain().is_empty());

        assert!(hook.is_visible());
        hook.set_visible(false);
        hook.set_visible(false); // 重复值不重复触发回调
        hook.set_visible(true);
        assert_eq!(*seen.lock().unwrap(), vec![false, true]);
    }
}
