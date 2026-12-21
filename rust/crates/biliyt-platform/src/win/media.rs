//! Windows 浏览器媒体暂停键发送（实现 [`MediaPause`]）。
//!
//! 对照 legacy `_pause_browser_media`：通过 `user32::keybd_event` 发送
//! `VK_MEDIA_PLAY_PAUSE` 按下与抬起（带 `KEYEVENTF_EXTENDEDKEY`）。
//! 按键序列组装与底层发送动作分离，便于气密单元测试仅验证序列而不真正触发系统媒体键。

use crate::traits::{MediaPause, MediaPauseReport};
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
pub fn pause_browser_media_with(mut send: impl FnMut(MediaKeyEvent)) -> MediaPauseReport {
    for ev in build_media_pause_sequence() {
        send(ev);
    }
    MediaPauseReport::SentUnconfirmed {
        note: "已发送系统媒体暂停键，Windows 不回告结果，无法确认页面是否停了".to_string(),
    }
}

/// Windows 媒体暂停实现。
///
/// 注意：`VK_MEDIA_PLAY_PAUSE` 是切换键而非幂等 Pause，因此保持默认 `is_idempotent() == false`，
/// 绝不允许延迟补发（否则会把刚暂停的页面重新播起或误切到刚启动的 mpv）。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsMediaPause;

impl WindowsMediaPause {
    pub fn new() -> Self {
        Self
    }
}

impl MediaPause for WindowsMediaPause {
    fn pause_browser_media(&self) -> MediaPauseReport {
        pause_browser_media_with(|ev| {
            // SAFETY: `keybd_event` 接收纯值参数，无指针解引用或内存安全前提。
            unsafe {
                keybd_event(ev.vk, ev.scan, ev.flags, ev.extra_info);
            }
        })
    }
}
