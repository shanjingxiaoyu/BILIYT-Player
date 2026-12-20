//! 设备探测与画像输出（Linux 尽力真探，Windows 留给 T10，不写假探测）。

use biliyt_core::yt::{build_ytdl_format, DeviceProfile};

pub const DEFAULT_WIDTH: u32 = 1920;
pub const DEFAULT_HEIGHT: u32 = 1080;
pub const DEFAULT_REFRESH_HZ: u32 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub profile: DeviceProfile,
    pub display_source: String,
    pub gpu_source: String,
    pub notes: Vec<String>,
}

impl ProbeReport {
    /// 判断显示器分辨率是否回退到了默认值/未实现状态（非真实屏幕探测结果）。
    pub fn is_display_fallback(&self) -> bool {
        is_fallback_display_source(&self.display_source)
    }
}

pub fn is_fallback_display_source(display_source: &str) -> bool {
    display_source.contains("默认")
        || display_source.contains("未实现")
        || display_source.contains("不支持")
}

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

/// 探测当前设备，探不到时如实说明并使用 core 默认 `(1920, 1080, 60)` + `[]`。
pub fn probe_device(force_fallback: bool) -> ProbeReport {
    if force_fallback {
        return ProbeReport {
            profile: DeviceProfile::from_hardware(
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                DEFAULT_REFRESH_HZ,
                Vec::new(),
            ),
            display_source: "默认画像（已强制回退）".into(),
            gpu_source: "默认画像（已强制回退）".into(),
            notes: vec!["跳过硬件探测，使用 core 默认值 (1920x1080@60Hz, 无 GPU 列表)。".into()],
        };
    }

    #[cfg(target_os = "linux")]
    {
        probe_linux()
    }

    #[cfg(windows)]
    {
        // Windows 硬件枚举（EnumDisplaySettings / 注册表 GPU）属于 T10 范围，此处留清楚边界，不写假探测。
        ProbeReport {
            profile: DeviceProfile::from_hardware(
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                DEFAULT_REFRESH_HZ,
                Vec::new(),
            ),
            display_source: "未实现（Windows 探测留待 T10）".into(),
            gpu_source: "未实现（Windows 探测留待 T10）".into(),
            notes: vec!["Windows 平台设备探测尚未接入（T10），当前使用 core 默认画像。".into()],
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        ProbeReport {
            profile: DeviceProfile::from_hardware(
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                DEFAULT_REFRESH_HZ,
                Vec::new(),
            ),
            display_source: "不支持的平台（使用默认值）".into(),
            gpu_source: "不支持的平台（使用默认值）".into(),
            notes: vec!["当前平台暂无原生硬件探测实现，使用 core 默认画像。".into()],
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_linux() -> ProbeReport {
    use std::fs;
    use std::process::Command;

    let mut notes = Vec::new();

    // 1) 显示器分辨率与刷新率：优先 xrandr --current，回退 /sys/class/drm/*/modes
    let mut display_info: Option<(u32, u32, u32)> = None;
    let mut display_source = "默认画像（未探测到显示器）".to_string();

    match Command::new("xrandr").arg("--current").output() {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(parsed) = parse_xrandr_output(&text) {
                display_info = Some(parsed);
                display_source = "xrandr --current".into();
            } else {
                notes.push("xrandr 输出中未解析到已连接显示器的当前模式。".into());
            }
        }
        Ok(out) => {
            notes.push(format!(
                "xrandr --current 退出码非零 ({})，尝试回退 /sys/class/drm。",
                out.status.code().unwrap_or(-1)
            ));
        }
        Err(e) => {
            notes.push(format!("无法执行 xrandr ({e})，尝试回退 /sys/class/drm。"));
        }
    }

    if display_info.is_none() {
        if let Ok(entries) = fs::read_dir("/sys/class/drm") {
            let mut candidates: Vec<(u32, u32)> = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                let status_path = p.join("status");
                let modes_path = p.join("modes");
                if let (Ok(status), Ok(modes)) = (
                    fs::read_to_string(&status_path),
                    fs::read_to_string(&modes_path),
                ) {
                    if status.trim() == "connected" {
                        if let Some(wh) = parse_drm_modes(&modes) {
                            candidates.push(wh);
                        }
                    }
                }
            }
            if let Some((w, h)) = candidates.into_iter().next() {
                display_info = Some((w, h, DEFAULT_REFRESH_HZ));
                display_source = "/sys/class/drm/*/modes（刷新率回退默认 60Hz）".into();
                notes.push("sysfs modes 不含刷新率信息，刷新率按默认 60Hz 处理。".into());
            } else {
                notes.push("未从 /sys/class/drm 探测到已连接显示器的分辨率。".into());
            }
        } else {
            notes.push("无法读取 /sys/class/drm。".into());
        }
    }

    // 2) GPU 名称：lspci
    let mut gpus: Vec<String> = Vec::new();
    let mut gpu_source = "默认画像（未探测到 GPU）".to_string();
    match Command::new("lspci").output() {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let parsed = parse_lspci_output(&text);
            if !parsed.is_empty() {
                gpus = parsed;
                gpu_source = "lspci".into();
            } else {
                notes.push("lspci 输出中未找到 VGA / 3D / Display 控制器。".into());
            }
        }
        Ok(out) => {
            notes.push(format!(
                "lspci 退出码非零 ({})，GPU 列表为空。",
                out.status.code().unwrap_or(-1)
            ));
        }
        Err(e) => {
            notes.push(format!("无法执行 lspci ({e})，GPU 列表为空。"));
        }
    }

    let (w, h, hz) = display_info.unwrap_or_else(|| {
        notes.push("显示器探测失败，使用 core 默认分辨率/刷新率 1920x1080@60Hz。".into());
        (DEFAULT_WIDTH, DEFAULT_HEIGHT, DEFAULT_REFRESH_HZ)
    });

    let profile = DeviceProfile::from_hardware(w, h, hz, gpus);
    ProbeReport {
        profile,
        display_source,
        gpu_source,
        notes,
    }
}

/// 解析 `xrandr --current` 文本，优先主屏 `connected primary`，否则取首个 `connected`。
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
                    return Some((w, h, active_hz.unwrap_or(DEFAULT_REFRESH_HZ)));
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

/// 解析 `lspci` 文本，提取 VGA / 3D / Display 控制器名称。
pub fn parse_lspci_output(text: &str) -> Vec<String> {
    let mut gpus = Vec::new();
    for line in text.lines() {
        let low = line.to_lowercase();
        let is_gpu = low.contains("vga compatible controller")
            || low.contains("3d controller")
            || low.contains("display controller");
        if !is_gpu {
            continue;
        }
        // 形如 "00:02.0 VGA compatible controller: Intel Corporation ... (rev 0c)"
        if let Some((_, desc)) = line.split_once(": ") {
            let name = desc.trim();
            if !name.is_empty() {
                gpus.push(name.to_string());
            }
        }
    }
    gpus
}

pub fn format_probe_report(report: &ProbeReport) -> String {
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

pub fn run_probe_device(force_fallback: bool) -> i32 {
    let report = probe_device(force_fallback);
    print!("{}", format_probe_report(&report));
    0
}
