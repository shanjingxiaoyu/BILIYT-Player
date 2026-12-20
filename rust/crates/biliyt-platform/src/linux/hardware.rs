//! Linux 显示器与 GPU 硬件探测（实现 [`HardwareProbe`]）。
//!
//! 选屏规则（修复 T08 登记的 DRM 首连接器 P2 缺陷）：
//! - 若环境变量 `WAYLAND_DISPLAY` 非空：**绝不**调用 `xrandr`（XWayland 会返回缩放后的假分辨率），
//!   直接读 DRM sysfs。
//! - X11 环境优先 `xrandr --current`（优先 `connected primary`，否则首个 `connected` 的当前模式，带真实刷新率）；
//!   失败或未解析到时回退 DRM sysfs。
//! - DRM sysfs 选择规则（由 [`select_drm_display`] 固化为纯目录函数以便测试）：
//!   1. 只考虑 `status == "connected"` 且 `modes` 首行有合法 `WxH` 的连接器；
//!   2. 若其中存在 `enabled == "enabled"` 的连接器，则只在这些 enabled 里选；
//!      若全部为 `disabled`（例如合盖/息屏场景），则退回全部 `connected` 候选，绝不直接回退默认画像；
//!   3. 在候选里选**短边最大**者，平局选**面积最大**者，再平局按**连接器名升序**——目录枚举顺序绝不影响结果；
//!   4. **为何选最大屏**：sysfs 看不出哪块是主屏，mpv 可能被开在任意一块屏幕上，按最大屏选流可以避免播放发糊。
//! - sysfs `modes` 不提供刷新率，按 `60Hz` 处理并在 `notes` 中明说。
//! - GPU 探测优先 `lspci`（保留完整控制器名称供 `biliyt-core` 分类）；不可用或为空时回退扫描
//!   `/sys/bus/pci/devices`（class `0x0300` / `0x0302` / `0x0380`）拼 `vendor:device` 并在 `notes` 提醒名称不全。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use biliyt_core::yt::DeviceProfile;

use crate::linux::cmd::{CommandRunner, ProcessCommandRunner};
use crate::traits::{
    HardwareProbe, HardwareProbeReport, PlatformResult, DEFAULT_DISPLAY_HEIGHT,
    DEFAULT_DISPLAY_REFRESH_HZ, DEFAULT_DISPLAY_WIDTH,
};

/// 外部探测命令超时时间。
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// 默认 DRM sysfs 根目录。
pub const DEFAULT_DRM_DIR: &str = "/sys/class/drm";
/// 默认 PCI sysfs 设备根目录。
pub const DEFAULT_PCI_DIR: &str = "/sys/bus/pci/devices";

/// 从 DRM sysfs 选出的显示设备信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmDisplay {
    pub connector: String,
    pub width: u32,
    pub height: u32,
    pub enabled: bool,
}

/// Linux 硬件探测后端。
pub struct LinuxHardwareProbe {
    runner: Arc<dyn CommandRunner>,
    drm_dir: PathBuf,
    pci_dir: PathBuf,
    wayland_display: Option<String>,
    timeout: Duration,
}

impl LinuxHardwareProbe {
    /// 使用真实环境与默认 sysfs 目录构造。
    pub fn from_env() -> Self {
        let wayland_display = env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self {
            runner: Arc::new(ProcessCommandRunner::new()),
            drm_dir: PathBuf::from(DEFAULT_DRM_DIR),
            pci_dir: PathBuf::from(DEFAULT_PCI_DIR),
            wayland_display,
            timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    /// 使用可注入依赖构造（便于测试隔离 Wayland 标记、假 sysfs 目录和假 runner）。
    pub fn with_deps(
        runner: Arc<dyn CommandRunner>,
        drm_dir: PathBuf,
        pci_dir: PathBuf,
        wayland_display: Option<String>,
    ) -> Self {
        Self {
            runner,
            drm_dir,
            pci_dir,
            wayland_display: wayland_display.filter(|s| !s.trim().is_empty()),
            timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    /// 覆盖外部命令超时时间。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn detect_display(&self, notes: &mut Vec<String>) -> (Option<(u32, u32, u32)>, String) {
        if self.wayland_display.is_some() {
            notes.push("检测到 WAYLAND_DISPLAY，跳过 xrandr 直接读取 DRM sysfs。".to_string());
        } else {
            match self
                .runner
                .run_simple("xrandr", &["--current"], self.timeout)
            {
                Ok(out) if out.success() => {
                    let text = out.stdout_lossy();
                    if let Some(parsed) = parse_xrandr_output(&text) {
                        return (Some(parsed), "xrandr --current".to_string());
                    }
                    notes.push(
                        "xrandr --current 输出中未解析到已连接显示器的当前模式。".to_string(),
                    );
                }
                Ok(out) => {
                    notes.push(format!(
                        "xrandr --current 退出码非零 ({})，回退读取 DRM sysfs。",
                        out.status.unwrap_or(-1)
                    ));
                }
                Err(err) => {
                    notes.push(format!("无法执行 xrandr ({err})，回退读取 DRM sysfs。"));
                }
            }
        }

        if let Some(drm) = select_drm_display(&self.drm_dir) {
            notes.push(format!(
                "sysfs modes 不含刷新率信息，选中 {} ({}x{}, enabled={})，刷新率按默认 {}Hz 处理。",
                drm.connector, drm.width, drm.height, drm.enabled, DEFAULT_DISPLAY_REFRESH_HZ
            ));
            let source = format!(
                "drm:{}/modes（刷新率默认 {}Hz）",
                drm.connector, DEFAULT_DISPLAY_REFRESH_HZ
            );
            (
                Some((drm.width, drm.height, DEFAULT_DISPLAY_REFRESH_HZ)),
                source,
            )
        } else {
            notes.push(format!(
                "未从 {} 探测到已连接显示器的有效分辨率，回退默认值 {}x{}@{}Hz。",
                self.drm_dir.display(),
                DEFAULT_DISPLAY_WIDTH,
                DEFAULT_DISPLAY_HEIGHT,
                DEFAULT_DISPLAY_REFRESH_HZ
            ));
            (None, "默认回退 (1920x1080@60Hz)".to_string())
        }
    }

    fn detect_gpus(&self, notes: &mut Vec<String>) -> (Vec<String>, String) {
        match self.runner.run_simple("lspci", &[], self.timeout) {
            Ok(out) if out.success() => {
                let gpus = parse_lspci_output(&out.stdout_lossy());
                if !gpus.is_empty() {
                    return (gpus, "lspci".to_string());
                }
                notes.push(
                    "lspci 输出中未找到 VGA / 3D / Display 控制器，尝试 PCI sysfs 兜底。"
                        .to_string(),
                );
            }
            Ok(out) => {
                notes.push(format!(
                    "lspci 退出码非零 ({})，尝试 PCI sysfs 兜底。",
                    out.status.unwrap_or(-1)
                ));
            }
            Err(err) => {
                notes.push(format!("无法执行 lspci ({err})，尝试 PCI sysfs 兜底。"));
            }
        }

        let ids = scan_pci_display_ids(&self.pci_dir);
        if !ids.is_empty() {
            notes.push(
                "未获取 lspci 完整 GPU 名称，已从 PCI sysfs 收集 vendor:device；名称不全可能影响硬解分类。"
                    .to_string(),
            );
            (ids, "pci-sysfs (vendor:device)".to_string())
        } else {
            notes.push("未探测到 GPU 控制器，GPU 列表为空。".to_string());
            (Vec::new(), "未探测".to_string())
        }
    }
}

impl HardwareProbe for LinuxHardwareProbe {
    fn probe(&self, force_fallback: bool) -> PlatformResult<HardwareProbeReport> {
        if force_fallback {
            return Ok(HardwareProbeReport::fallback(
                "跳过硬件探测，使用默认画像 (1920x1080@60Hz, 无 GPU 列表)。",
            ));
        }

        let mut notes = Vec::new();
        let (display_opt, display_source) = self.detect_display(&mut notes);
        let (gpus, gpu_source) = self.detect_gpus(&mut notes);

        let (width, height, refresh_hz, display_is_fallback) = match display_opt {
            Some((w, h, hz)) => (w, h, hz, false),
            None => (
                DEFAULT_DISPLAY_WIDTH,
                DEFAULT_DISPLAY_HEIGHT,
                DEFAULT_DISPLAY_REFRESH_HZ,
                true,
            ),
        };

        let profile = DeviceProfile::from_hardware(width, height, refresh_hz, gpus);
        Ok(HardwareProbeReport {
            profile,
            display_source,
            gpu_source,
            display_is_fallback,
            notes,
        })
    }
}

/// 从指定 DRM sysfs 目录按确定性规则选出最佳显示连接器（与目录枚举顺序完全无关）。
///
/// 选择理由：sysfs 不暴露哪块屏幕是主屏，mpv 可能开在任意连接器上；
/// 按「connected →（有 enabled 则仅限 enabled，否则退回全部 connected）→ 最大短边 → 最大面积 → 连接器名升序」
/// 选择，既避开息屏全 disabled 误回退，又避免按小屏降档导致大屏发糊。
pub fn select_drm_display(drm_dir: &Path) -> Option<DrmDisplay> {
    let entries = fs::read_dir(drm_dir).ok()?;
    let mut connected: Vec<DrmDisplay> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let status = match fs::read_to_string(path.join("status")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if status.trim() != "connected" {
            continue;
        }
        let modes = match fs::read_to_string(path.join("modes")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let Some((width, height)) = parse_drm_modes(&modes) else {
            continue;
        };
        let enabled = fs::read_to_string(path.join("enabled"))
            .map(|s| s.trim() == "enabled")
            .unwrap_or(false);
        let connector = entry.file_name().to_string_lossy().into_owned();
        connected.push(DrmDisplay {
            connector,
            width,
            height,
            enabled,
        });
    }

    if connected.is_empty() {
        return None;
    }

    let has_enabled = connected.iter().any(|d| d.enabled);
    let mut candidates: Vec<DrmDisplay> = if has_enabled {
        connected.into_iter().filter(|d| d.enabled).collect()
    } else {
        connected
    };

    candidates.sort_by(|a, b| {
        let a_short = a.width.min(a.height);
        let b_short = b.width.min(b.height);
        b_short
            .cmp(&a_short)
            .then_with(|| {
                let a_area = u64::from(a.width) * u64::from(a.height);
                let b_area = u64::from(b.width) * u64::from(b.height);
                b_area.cmp(&a_area)
            })
            .then_with(|| a.connector.cmp(&b.connector))
    });

    candidates.into_iter().next()
}

/// 解析 `/sys/class/drm/*/modes` 首行有效 `WxH`。
pub fn parse_drm_modes(text: &str) -> Option<(u32, u32)> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((w_s, h_s)) = trimmed.split_once('x') {
            if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

/// 解析 `xrandr --current` 输出：优先 `connected primary`，否则取首个 `connected` 的当前模式与刷新率。
pub fn parse_xrandr_output(text: &str) -> Option<(u32, u32, u32)> {
    let lines: Vec<&str> = text.lines().collect();
    let pick_block = |prefer_primary: bool| -> Option<(u32, u32, u32)> {
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let is_conn = line.contains(" connected ");
            let is_primary = line.contains(" primary ");
            if is_conn && (!prefer_primary || is_primary) {
                let mut cur_wh = extract_geom_wh(line);
                let mut active_hz: Option<u32> = None;
                let mut j = i + 1;
                while j < lines.len() && lines[j].starts_with([' ', '\t']) {
                    let mode_line = lines[j].trim();
                    if mode_line.contains('*') {
                        if let Some((mw, mh, hz)) = parse_xrandr_mode_line(mode_line) {
                            if cur_wh.is_none() {
                                cur_wh = Some((mw, mh));
                            }
                            active_hz = Some(hz);
                            break;
                        }
                    }
                    j += 1;
                }
                if let Some((w, h)) = cur_wh {
                    return Some((w, h, active_hz.unwrap_or(DEFAULT_DISPLAY_REFRESH_HZ)));
                }
            }
            i += 1;
        }
        None
    };

    pick_block(true).or_else(|| pick_block(false))
}

fn extract_geom_wh(line: &str) -> Option<(u32, u32)> {
    for tok in line.split_whitespace() {
        let base = tok.split('+').next().unwrap_or("");
        if let Some((w_s, h_s)) = base.split_once('x') {
            if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

fn parse_xrandr_mode_line(line: &str) -> Option<(u32, u32, u32)> {
    let mut parts = line.split_whitespace();
    let res = parts.next()?;
    let (w_s, h_s) = res.split_once('x')?;
    let w: u32 = w_s.parse().ok()?;
    let h: u32 = h_s.parse().ok()?;
    for tok in parts {
        if tok.contains('*') {
            let num = tok.trim_end_matches(['*', '+', 'i', 'h', 'v']);
            if let Ok(hz_f) = num.parse::<f64>() {
                if hz_f > 0.0 {
                    return Some((w, h, hz_f.round() as u32));
                }
            }
        }
    }
    None
}

/// 解析 `lspci` 输出中的 VGA / 3D / Display 控制器完整名称。
pub fn parse_lspci_output(text: &str) -> Vec<String> {
    let mut gpus = Vec::new();
    for line in text.lines() {
        let low = line.to_ascii_lowercase();
        let is_gpu = low.contains("vga compatible controller")
            || low.contains("3d controller")
            || low.contains("display controller");
        if !is_gpu {
            continue;
        }
        if let Some((_, desc)) = line.split_once(": ") {
            let name = desc.trim();
            if !name.is_empty() {
                gpus.push(name.to_string());
            }
        }
    }
    gpus
}

/// 扫描 PCI sysfs 目录下的显示控制器（class `0x0300` / `0x0302` / `0x0380`），返回排序后的 `vendor:device` 列表。
pub fn scan_pci_display_ids(pci_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(pci_dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(class_raw) = fs::read_to_string(path.join("class")) else {
            continue;
        };
        let class_hex = class_raw
            .trim()
            .strip_prefix("0x")
            .or_else(|| class_raw.trim().strip_prefix("0X"))
            .unwrap_or(class_raw.trim());
        let is_display = class_hex.len() >= 4
            && matches!(
                class_hex[..4].to_ascii_lowercase().as_str(),
                "0300" | "0302" | "0380"
            );
        if !is_display {
            continue;
        }
        let vendor = fs::read_to_string(path.join("vendor"))
            .ok()
            .map(|s| strip_hex_prefix(s.trim()).to_ascii_lowercase())
            .unwrap_or_default();
        let device = fs::read_to_string(path.join("device"))
            .ok()
            .map(|s| strip_hex_prefix(s.trim()).to_ascii_lowercase())
            .unwrap_or_default();
        if !vendor.is_empty() && !device.is_empty() {
            let slot = entry.file_name().to_string_lossy().into_owned();
            found.push((slot, format!("{vendor}:{device}")));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, id)| id).collect()
}

fn strip_hex_prefix(s: &str) -> &str {
    s.strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s)
}
