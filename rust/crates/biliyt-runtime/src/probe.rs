//! 统一设备探测与画像解析（全线使用 `biliyt_platform::HardwareProbeReport` 显式布尔契约）。
//!
//! 不再使用字符串关键词猜测显示器是否回退：统一以 `HardwareProbeReport::display_is_fallback` 为准。

use biliyt_core::yt::{build_ytdl_format, DeviceProfile};
use biliyt_platform::{
    HardwareProbe, HardwareProbeReport, PlatformError, DEFAULT_DISPLAY_HEIGHT,
    DEFAULT_DISPLAY_REFRESH_HZ, DEFAULT_DISPLAY_WIDTH,
};

pub const DEFAULT_WIDTH: u32 = DEFAULT_DISPLAY_WIDTH;
pub const DEFAULT_HEIGHT: u32 = DEFAULT_DISPLAY_HEIGHT;
pub const DEFAULT_REFRESH_HZ: u32 = DEFAULT_DISPLAY_REFRESH_HZ;

/// 用 `--max-height` 覆盖选流短边上限，同步更新 `tier` 与 `summary`（保留 GPU 与刷新率等探测项）。
pub fn apply_max_height_override(profile: &mut DeviceProfile, max_height: u32) {
    profile.max_height = max_height;
    profile.tier = if max_height >= 2160 {
        "4K".to_string()
    } else if max_height >= 1440 {
        "2K".to_string()
    } else if max_height >= 1080 {
        "1080p".to_string()
    } else {
        format!("{max_height}p")
    };
    profile.summary = format!(
        "{}x{}@{}Hz({}) → 上限 {}p(手动覆盖) | {}",
        profile.width,
        profile.height,
        profile.refresh_hz,
        profile.tier,
        profile.max_height,
        profile.codec_tier
    );
}

/// 探测当前设备，探不到时如实说明并使用默认 `(1920, 1080, 60)` + `[]`（`display_is_fallback = true`）。
///
/// - Linux 走 `biliyt_platform::linux::LinuxHardwareProbe`（Wayland 跳 xrandr、DRM 确定性选屏、PCI sysfs 兜底）；
/// - Windows 保留降级口径（原生探测归 Windows 后端分支）；
/// - 其它平台（如 macOS）保留默认回退画像。
pub fn probe_device(force_fallback: bool) -> HardwareProbeReport {
    if force_fallback {
        return HardwareProbeReport {
            profile: DeviceProfile::from_hardware(
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                DEFAULT_REFRESH_HZ,
                Vec::new(),
            ),
            display_source: "默认画像（已强制回退）".into(),
            gpu_source: "默认画像（已强制回退）".into(),
            display_is_fallback: true,
            notes: vec!["跳过硬件探测，使用 core 默认值 (1920x1080@60Hz, 无 GPU 列表)。".into()],
        };
    }

    #[cfg(target_os = "linux")]
    {
        let probe = biliyt_platform::linux::LinuxHardwareProbe::from_env();
        match probe.probe(false) {
            Ok(report) => report,
            Err(err) => HardwareProbeReport::fallback(err.to_string()),
        }
    }

    #[cfg(windows)]
    {
        // Windows 硬件枚举（EnumDisplaySettings / 注册表 GPU）留待 Windows 后端合流，此处保持降级口径。
        HardwareProbeReport {
            profile: DeviceProfile::from_hardware(
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                DEFAULT_REFRESH_HZ,
                Vec::new(),
            ),
            display_source: "未实现（Windows 探测留待 T10）".into(),
            gpu_source: "未实现（Windows 探测留待 T10）".into(),
            display_is_fallback: true,
            notes: vec!["Windows 平台设备探测尚未接入（T10），当前使用 core 默认画像。".into()],
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        HardwareProbeReport {
            profile: DeviceProfile::from_hardware(
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                DEFAULT_REFRESH_HZ,
                Vec::new(),
            ),
            display_source: "不支持的平台（使用默认值）".into(),
            gpu_source: "不支持的平台（使用默认值）".into(),
            display_is_fallback: true,
            notes: vec!["当前平台暂无原生硬件探测实现，使用 core 默认画像。".into()],
        }
    }
}

/// 按统一优先级解析设备画像：
/// 1. 显式覆盖（测试/调用方注入）；
/// 2. 注入的 `HardwareProbe` 后端（失败时回调 `on_backend_error` 并回退默认画像）；
/// 3. 默认探测 [`probe_device`]（Linux 走 `LinuxHardwareProbe`，其余平台回退）。
pub fn resolve_device_probe(
    override_report: Option<&HardwareProbeReport>,
    injected_backend: Option<&dyn HardwareProbe>,
    force_fallback: bool,
    mut on_backend_error: impl FnMut(&PlatformError),
) -> HardwareProbeReport {
    if let Some(rep) = override_report {
        return rep.clone();
    }
    if let Some(hw) = injected_backend {
        return match hw.probe(force_fallback) {
            Ok(report) => report,
            Err(err) => {
                on_backend_error(&err);
                HardwareProbeReport::fallback(err.to_string())
            }
        };
    }
    probe_device(force_fallback)
}

pub fn format_probe_report(report: &HardwareProbeReport) -> String {
    let p = &report.profile;
    let mut out = String::new();
    out.push_str(&format!("摘要: {}\n", p.summary));
    out.push_str(&format!(
        "显示: {}x{} @ {}Hz (分档={}, 上限={}p, 来源={})\n",
        p.width, p.height, p.refresh_hz, p.tier, p.max_height, report.display_source
    ));
    if p.gpus.is_empty() {
        out.push_str(&format!("GPU: 未探测到 (来源={})\n", report.gpu_source));
    } else {
        out.push_str(&format!(
            "GPU ({}): {}\n",
            report.gpu_source,
            p.gpus.join(" | ")
        ));
    }
    out.push_str(&format!(
        "硬解: AV1={}, VP9={}, 策略={}\n",
        p.av1_hwdec, p.vp9_hwdec, p.codec_tier
    ));
    out.push_str(&format!("ytdl-format: {}\n", build_ytdl_format(p)));
    for note in &report.notes {
        out.push_str(&format!("说明: {note}\n"));
    }
    out
}
