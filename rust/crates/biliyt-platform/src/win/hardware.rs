//! Windows 显示器物理分辨率与物理 GPU 探测（实现 [`HardwareProbe`]）。
//!
//! - 显示器探测：主屏优先（`EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS)`，完整 220 字节
//!   `DEVMODEW`），失败再枚举已挂载显示器取短边最大；全部失败时降级返回 `display_is_fallback = true`。
//! - GPU 探测：读取 HKLM 显示适配器类键下的数字子键 `DriverDesc`，去重后交由
//!   `biliyt_core::yt::filter_physical_gpus` 过滤虚拟显卡。

use std::ptr::null;

use biliyt_core::yt::{filter_physical_gpus, DeviceProfile};

use crate::traits::{
    HardwareProbe, HardwareProbeReport, PlatformResult, DEFAULT_DISPLAY_HEIGHT,
    DEFAULT_DISPLAY_REFRESH_HZ, DEFAULT_DISPLAY_WIDTH,
};
use crate::win::ffi::{
    reg_enum_subkeys, reg_open_key, reg_query_string, EnumDisplayDevicesW, EnumDisplaySettingsW,
    DEVMODEW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, ENUM_CURRENT_SETTINGS,
    HKEY_LOCAL_MACHINE, KEY_READ,
};

/// Windows 显示适配器注册表类键（GUID `{4d36e968-e325-11ce-bfc1-08002be10318}`）。
pub const DISPLAY_CLASS_REG_SUBKEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

/// Windows 硬件探测实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsHardwareProbe;

impl WindowsHardwareProbe {
    pub fn new() -> Self {
        Self
    }
}

struct DisplayDetectResult {
    width: u32,
    height: u32,
    refresh_hz: u32,
    source: String,
    is_fallback: bool,
    note: Option<String>,
}

fn detect_display_win32() -> DisplayDetectResult {
    // 1) 主显示器优先
    let mut dm = DEVMODEW::zeroed_with_size();
    // SAFETY: `lpszDeviceName` 为 NULL 表示主显示器，`dm.dmSize` 已填完整 220 字节，`&mut dm` 可写。
    let ok = unsafe { EnumDisplaySettingsW(null(), ENUM_CURRENT_SETTINGS, &mut dm) };
    if ok != 0 && dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
        let hz = if dm.dmDisplayFrequency > 0 {
            dm.dmDisplayFrequency
        } else {
            DEFAULT_DISPLAY_REFRESH_HZ
        };
        return DisplayDetectResult {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: hz,
            source: format!(
                "Win32 主显示器 ({}x{}@{}Hz)",
                dm.dmPelsWidth, dm.dmPelsHeight, hz
            ),
            is_fallback: false,
            note: None,
        };
    }

    // 2) 回退：枚举所有已挂载显示器，取短边最大者（对齐 legacy）
    let mut best: Option<(u32, u32, u32)> = None;
    for i in 0..16u32 {
        let mut dd = DISPLAY_DEVICEW::zeroed_with_size();
        // SAFETY: `dd.cb` 已设为结构体完整大小，`&mut dd` 可写。
        if unsafe { EnumDisplayDevicesW(null(), i, &mut dd, 0) } == 0 {
            break;
        }
        if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) == 0 {
            continue;
        }
        let mut dm2 = DEVMODEW::zeroed_with_size();
        // SAFETY: `dd.DeviceName` 由 `EnumDisplayDevicesW` 填入并以 NUL 结尾，`dm2.dmSize` 为完整 220 字节。
        if unsafe { EnumDisplaySettingsW(dd.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm2) }
            != 0
            && dm2.dmPelsWidth > 0
            && dm2.dmPelsHeight > 0
        {
            let w = dm2.dmPelsWidth;
            let h = dm2.dmPelsHeight;
            let hz = if dm2.dmDisplayFrequency > 0 {
                dm2.dmDisplayFrequency
            } else {
                DEFAULT_DISPLAY_REFRESH_HZ
            };
            let better = match best {
                None => true,
                Some((bw, bh, _)) => w.min(h) > bw.min(bh),
            };
            if better {
                best = Some((w, h, hz));
            }
        }
    }

    if let Some((w, h, hz)) = best {
        return DisplayDetectResult {
            width: w,
            height: h,
            refresh_hz: hz,
            source: format!("Win32 已挂载显示器枚举 ({w}x{h}@{hz}Hz)"),
            is_fallback: false,
            note: Some("主显示器查询未命中，已从已挂载显示器枚举结果选取".to_string()),
        };
    }

    DisplayDetectResult {
        width: DEFAULT_DISPLAY_WIDTH,
        height: DEFAULT_DISPLAY_HEIGHT,
        refresh_hz: DEFAULT_DISPLAY_REFRESH_HZ,
        source: "默认回退 (1920x1080@60Hz)".to_string(),
        is_fallback: true,
        note: Some("Win32 显示器探测失败，已回退默认 1920x1080@60Hz".to_string()),
    }
}

struct GpuDetectResult {
    gpus: Vec<String>,
    source: String,
    note: Option<String>,
}

fn detect_gpus_win32() -> GpuDetectResult {
    let class_key = match reg_open_key(HKEY_LOCAL_MACHINE, DISPLAY_CLASS_REG_SUBKEY, KEY_READ) {
        Ok(Some(k)) => k,
        Ok(None) => {
            return GpuDetectResult {
                gpus: Vec::new(),
                source: "未探测（显示适配器注册表键不存在）".to_string(),
                note: Some("未找到显示适配器注册表类键，GPU 硬解能力按保守默认回退".to_string()),
            };
        }
        Err(err) => {
            return GpuDetectResult {
                gpus: Vec::new(),
                source: "未探测（读取显示适配器注册表失败）".to_string(),
                note: Some(format!(
                    "读取显示适配器注册表失败({err})，GPU 硬解能力按保守默认回退"
                )),
            };
        }
    };

    let subkeys = match reg_enum_subkeys(&class_key) {
        Ok(list) => list,
        Err(err) => {
            return GpuDetectResult {
                gpus: Vec::new(),
                source: "未探测（枚举显示适配器子键失败）".to_string(),
                note: Some(format!(
                    "枚举显示适配器注册表子键失败({err})，GPU 硬解能力按保守默认回退"
                )),
            };
        }
    };

    let mut raw: Vec<String> = Vec::new();
    for sub in subkeys {
        if sub.is_empty() || !sub.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let full_sub = format!(r"{DISPLAY_CLASS_REG_SUBKEY}\{sub}");
        let Ok(Some(sub_key)) = reg_open_key(HKEY_LOCAL_MACHINE, &full_sub, KEY_READ) else {
            continue;
        };
        // 类型异常或单个子键缺失 DriverDesc 时跳过，不阻断其他显卡子键枚举
        if let Ok(Some(desc)) = reg_query_string(&sub_key, "DriverDesc") {
            let trimmed = desc.trim();
            if !trimmed.is_empty() && !raw.iter().any(|x| x == trimmed) {
                raw.push(trimmed.to_string());
            }
        }
    }

    let physical = filter_physical_gpus(&raw);
    if !physical.is_empty() {
        GpuDetectResult {
            gpus: physical,
            source: "Windows 注册表显示适配器类".to_string(),
            note: None,
        }
    } else if !raw.is_empty() {
        GpuDetectResult {
            gpus: Vec::new(),
            source: "Windows 注册表显示适配器类（仅虚拟显示适配器，已按保守默认回退）".to_string(),
            note: Some(format!(
                "检测到 {} 个显示适配器但均匹配虚拟显卡过滤词，已按保守默认(VP9优先)回退",
                raw.len()
            )),
        }
    } else {
        GpuDetectResult {
            gpus: Vec::new(),
            source: "Windows 注册表显示适配器类（未发现显卡记录）".to_string(),
            note: Some("未在注册表显示适配器类中发现 DriverDesc，已按保守默认回退".to_string()),
        }
    }
}

impl HardwareProbe for WindowsHardwareProbe {
    fn probe(&self, force_fallback: bool) -> PlatformResult<HardwareProbeReport> {
        if force_fallback {
            return Ok(HardwareProbeReport::fallback("调用方要求强制使用默认画像"));
        }

        let disp = detect_display_win32();
        let gpu = detect_gpus_win32();

        let mut notes = Vec::new();
        if let Some(n) = disp.note {
            notes.push(n);
        }
        if let Some(n) = gpu.note {
            notes.push(n);
        }

        let profile =
            DeviceProfile::from_hardware(disp.width, disp.height, disp.refresh_hz, gpu.gpus);
        Ok(HardwareProbeReport {
            profile,
            display_source: disp.source,
            gpu_source: gpu.source,
            display_is_fallback: disp.is_fallback,
            notes,
        })
    }
}
