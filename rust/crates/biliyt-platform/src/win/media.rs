//! Windows 浏览器媒体暂停键发送（实现 [`MediaPause`]）。
//!
//! 对照 legacy `_pause_browser_media`：通过 `user32::keybd_event` 发送
//! `VK_MEDIA_PLAY_PAUSE` 按下与抬起（带 `KEYEVENTF_EXTENDEDKEY`）。
//! 按键序列组装与底层发送动作分离，便于气密单元测试仅验证序列而不真正触发系统媒体键。

use crate::traits::MediaPause;
use crate::win::ffi::{keybd_event, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VK_MEDIA_PLAY_PAUSE};

/// 单次 `keybd_event` 调用的参数描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaKeyEvent {
    pub vk: u8,
    pub scan: u8,
    pub flags: u32,
    pub extra_info: usize,
}

/// 组装暂停浏览器媒体所需的按键事件序列（按下 + 抬起，带 `KEYEVENTF_EXTENDEDKEY`）。
pub fn build_media_pause_sequence() -> [MediaKeyEvent; 2] {
    [
        MediaKeyEvent {
            vk: VK_MEDIA_PLAY_PAUSE,
            scan: 0,
            flags: KEYEVENTF_EXTENDEDKEY,
            extra_info: 0,
        },
        MediaKeyEvent {
            vk: VK_MEDIA_PLAY_PAUSE,
            scan: 0,
            flags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
            extra_info: 0,
        },
    ]
}

/// 用可注入的发送回调执行媒体暂停按键序列（供测试验证，不触发真实系统按键）。
pub fn pause_browser_media_with(mut send: impl FnMut(MediaKeyEvent)) -> bool {
    for ev in build_media_pause_sequence() {
        send(ev);
    }
    true
}

/// Windows 媒体暂停实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsMediaPause;

impl WindowsMediaPause {
    pub fn new() -> Self {
        Self
    }
}

impl MediaPause for WindowsMediaPause {
    fn pause_browser_media(&self) -> bool {
        pause_browser_media_with(|ev| {
            // SAFETY: `keybd_event` 接收纯值参数，无指针解引用或内存安全前提。
            unsafe {
                keybd_event(ev.vk, ev.scan, ev.flags, ev.extra_info);
            }
        })
    }
}
