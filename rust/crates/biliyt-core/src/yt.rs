//! YouTube 设备画像、选流配比、字幕提取与动态 `--ytdl-format` 生成。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 中 `_VIRTUAL_GPU_KEYWORDS`、`_safe_float`、`_safe_int`、
//! `_classify_gpu_hwdec`、`detect_device_profile`（纯计算部分）、`_yt_codec_family`、
//! `_yt_audio_weight`、`_is_direct_http`、`_fmt_short_side`、`_is_hdr_fmt`、`_is_drc_audio`、
//! `_audio_lang_priority`、`_pick_yt_subtitles`、`build_ytdl_format`、`pick_yt_streams`
//! 以及 `_run_ytdlp_json` 的人机验证/报错行纯解析。
//!
//! 关键基线行为（参见 `rust/fixtures/yt/BASELINE_DIFF.md`）：
//! - 4K 档 AV1 等效码率只赢 VP9.2 约 25kbps：浮点系数与 `round(eff_br, 1)` 口径必须与 Python
//!   完全一致（使用十进制四舍六入五留双，不截断、不改整数）。
//! - 同短边下 https 直链优先于高码率 HLS（`m3u8_native`）是现版既定排序，原样保留。
//! - 真实梯子包含非标准短边（如 608x1080 标 480p），按实际数值处理，不假设固定梯子。

use serde_json::Value;
use std::cmp::Ordering;

pub const VIRTUAL_GPU_KEYWORDS: [&str; 11] = [
    "virtual",
    "remote",
    "basic display",
    "parsec",
    "gameviewer",
    "zako",
    "spacedesk",
    "citrix",
    "vmware",
    "vbox",
    "mirror",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecFamily {
    Av1,
    Vp9,
    Avc,
    Other,
}

impl CodecFamily {
    pub fn as_str(&self) -> &'static str {
        match self {
            CodecFamily::Av1 => "av1",
            CodecFamily::Vp9 => "vp9",
            CodecFamily::Avc => "avc",
            CodecFamily::Other => "other",
        }
    }

    pub fn eff_mult(&self) -> f64 {
        match self {
            CodecFamily::Av1 => 1.35,
            CodecFamily::Vp9 => 1.15,
            CodecFamily::Avc => 1.0,
            CodecFamily::Other => 0.9,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecWeights {
    pub av1: i32,
    pub vp9: i32,
    pub avc: i32,
    pub other: i32,
}

impl CodecWeights {
    pub fn for_hwdec(av1_hwdec: bool, vp9_hwdec: bool) -> Self {
        if av1_hwdec {
            Self {
                av1: 3,
                vp9: 2,
                avc: 1,
                other: 0,
            }
        } else if vp9_hwdec {
            Self {
                av1: 0,
                vp9: 3,
                avc: 2,
                other: 0,
            }
        } else {
            Self {
                av1: 0,
                vp9: 1,
                avc: 3,
                other: 0,
            }
        }
    }

    pub fn get(&self, family: CodecFamily) -> i32 {
        match family {
            CodecFamily::Av1 => self.av1,
            CodecFamily::Vp9 => self.vp9,
            CodecFamily::Avc => self.avc,
            CodecFamily::Other => self.other,
        }
    }
}

impl Default for CodecWeights {
    fn default() -> Self {
        Self::for_hwdec(false, true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceProfile {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub max_height: u32,
    pub tier: String,
    pub gpus: Vec<String>,
    pub av1_hwdec: bool,
    pub vp9_hwdec: bool,
    pub codec_weights: CodecWeights,
    pub codec_tier: String,
    pub summary: String,
}

impl DeviceProfile {
    /// 纯函数构造设备画像，对照 `detect_device_profile`（显示器分辨率/刷新率与物理显卡列表由平台层提供）。
    pub fn from_hardware(width: u32, height: u32, refresh_hz: u32, gpus: Vec<String>) -> Self {
        let (max_height, tier) = resolution_tier(width, height);
        let (av1_hwdec, vp9_hwdec) = classify_gpu_hwdec(&gpus);
        let codec_weights = CodecWeights::for_hwdec(av1_hwdec, vp9_hwdec);
        let codec_tier = if av1_hwdec {
            "全编码硬解(AV1/VP9/H.264 画质优先)"
        } else if vp9_hwdec {
            "VP9 硬解优先(避开高分AV1软解)"
        } else {
            "H.264 兼容优先"
        };
        let summary =
            format!("{width}x{height}@{refresh_hz}Hz({tier}) → 上限 {max_height}p | {codec_tier}");
        Self {
            width,
            height,
            refresh_hz,
            max_height,
            tier: tier.to_string(),
            gpus,
            av1_hwdec,
            vp9_hwdec,
            codec_weights,
            codec_tier: codec_tier.to_string(),
            summary,
        }
    }

    /// 便捷构造（用于测试或 CLI 显式覆盖上限）。
    pub fn custom(max_height: u32, refresh_hz: u32, av1_hwdec: bool, vp9_hwdec: bool) -> Self {
        let codec_weights = CodecWeights::for_hwdec(av1_hwdec, vp9_hwdec);
        let tier = if max_height >= 2160 {
            "4K"
        } else if max_height >= 1440 {
            "2K"
        } else {
            "1080p"
        };
        let codec_tier = if av1_hwdec {
            "全编码硬解(AV1/VP9/H.264 画质优先)"
        } else if vp9_hwdec {
            "VP9 硬解优先(避开高分AV1软解)"
        } else {
            "H.264 兼容优先"
        };
        let width = ((max_height as f64) * 16.0 / 9.0).round_ties_even() as u32;
        let height = max_height;
        let summary =
            format!("{width}x{height}@{refresh_hz}Hz({tier}) → 上限 {max_height}p | {codec_tier}");
        Self {
            width,
            height,
            refresh_hz,
            max_height,
            tier: tier.to_string(),
            gpus: Vec::new(),
            av1_hwdec,
            vp9_hwdec,
            codec_weights,
            codec_tier: codec_tier.to_string(),
            summary,
        }
    }
}

/// 短边分级：短边 >= 1700 → 2160p（>= 2000 标 4K，否则 2.8K+），>= 1350 → 1440p(2K)，其余 → 1080p。
pub fn resolution_tier(width: u32, height: u32) -> (u32, &'static str) {
    let short_side = width.min(height);
    if short_side >= 1700 {
        (2160, if short_side >= 2000 { "4K" } else { "2.8K+" })
    } else if short_side >= 1350 {
        (1440, "2K")
    } else {
        (1080, "1080p")
    }
}

/// 过滤虚拟显示适配器（对照 `_detect_gpu_names` 末段）；全为虚拟卡时返回空列表以走保守默认 VP9。
pub fn filter_physical_gpus<S: AsRef<str>>(raw: &[S]) -> Vec<String> {
    let mut unique = Vec::new();
    for g in raw {
        let s = g.as_ref();
        if s.is_empty() || unique.iter().any(|x| x == s) {
            continue;
        }
        let low = s.to_lowercase();
        if !VIRTUAL_GPU_KEYWORDS.iter().any(|kw| low.contains(kw)) {
            unique.push(s.to_string());
        }
    }
    unique
}

/// 对照 Python `_safe_float(val, default)`。
pub fn safe_float(val: Option<&Value>, default: f64) -> f64 {
    match val {
        None | Some(Value::Null) => default,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::String(s)) => match s.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => default,
        },
        _ => default,
    }
}

/// 对照 Python `_safe_int(val, default)`：`int(round(_safe_float(val, float(default))))`（银行家舍入）。
pub fn safe_int(val: Option<&Value>, default: i64) -> i64 {
    let f = safe_float(val, default as f64);
    if !f.is_finite() {
        return default;
    }
    f.round_ties_even() as i64
}

/// 对照 Python `round(x, 1)`：精确十进制四舍六入五留双，确保边界码率与 Python 完全一致。
pub fn round_1dp(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let rounded = format!("{x:.1}").parse::<f64>().unwrap_or(x);
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn json_is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// 模拟 Python `a or b` 真值回退（0 / 0.0 / "" / null 均视为假并回退到 `b`）。
fn json_or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if json_is_truthy(a) {
        a
    } else {
        b
    }
}

fn json_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(Value::Number(n)) => {
            if n.as_f64().is_some_and(|f| f == 0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(other) => {
            if json_is_truthy(Some(other)) {
                other.to_string()
            } else {
                String::new()
            }
        }
    }
}

fn codec_is_present(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) if s == "none" => false,
        _ => true,
    }
}

// ── GPU 名称词边界匹配工具（无外部正则依赖，语义逐条对照 Python re.search）────

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn prev_is_not_word(s: &str, idx: usize) -> bool {
    s[..idx]
        .chars()
        .next_back()
        .is_none_or(|c| !is_word_char(c))
}

fn next_is_not_word(s: &str, idx: usize) -> bool {
    s[idx..].chars().next().is_none_or(|c| !is_word_char(c))
}

fn skip_ws(s: &str, mut idx: usize) -> usize {
    for ch in s[idx..].chars() {
        if ch.is_whitespace() {
            idx += ch.len_utf8();
        } else {
            break;
        }
    }
    idx
}

fn has_word_token(s: &str, token: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = s[start..].find(token) {
        let pos = start + rel;
        let end = pos + token.len();
        if prev_is_not_word(s, pos) && next_is_not_word(s, end) {
            return true;
        }
        start = pos + 1;
    }
    false
}

/// 在 `s` 中枚举每个满足前缀 `prefix`（前导需词边界当 `leading_wb` 为真）后的位置。
fn any_prefix_match<F>(s: &str, prefix: &str, leading_wb: bool, mut pred: F) -> bool
where
    F: FnMut(usize) -> bool,
{
    let mut start = 0;
    while let Some(rel) = s[start..].find(prefix) {
        let pos = start + rel;
        if (!leading_wb || prev_is_not_word(s, pos)) && pred(pos + prefix.len()) {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn take_digits(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i - start
}

fn match_rtx_345xxx(low: &str) -> bool {
    // \brtx\s*[345]\d{3}\b
    let b = low.as_bytes();
    any_prefix_match(low, "rtx", true, |after| {
        let i = skip_ws(low, after);
        i + 4 <= b.len()
            && matches!(b[i], b'3' | b'4' | b'5')
            && b[i + 1..i + 4].iter().all(u8::is_ascii_digit)
            && next_is_not_word(low, i + 4)
    })
}

fn match_rtx_axxx(low: &str) -> bool {
    // \brtx\s*a\d{3,4}\b
    let b = low.as_bytes();
    any_prefix_match(low, "rtx", true, |after| {
        let i = skip_ws(low, after);
        if i < b.len() && b[i] == b'a' {
            let d = take_digits(b, i + 1);
            if (3..=4).contains(&d) && next_is_not_word(low, i + 1 + d) {
                return true;
            }
        }
        false
    })
}

fn match_rtx_pro_xxx(low: &str) -> bool {
    // \brtx\s*pro\s*\d{3,4}\b
    let b = low.as_bytes();
    any_prefix_match(low, "rtx", true, |after| {
        let i = skip_ws(low, after);
        if low[i..].starts_with("pro") {
            let j = skip_ws(low, i + 3);
            let d = take_digits(b, j);
            if (3..=4).contains(&d) && next_is_not_word(low, j + d) {
                return true;
            }
        }
        false
    })
}

fn match_nv_vp9_consumer(low: &str) -> bool {
    // \b(rtx\s*2\d{3}|gtx\s*(950|960|10\d{2}|16\d{2})|mx\s*[1-5]\d{2})\b
    let b = low.as_bytes();
    let rtx2 = any_prefix_match(low, "rtx", true, |after| {
        let i = skip_ws(low, after);
        i + 4 <= b.len()
            && b[i] == b'2'
            && b[i + 1..i + 4].iter().all(u8::is_ascii_digit)
            && next_is_not_word(low, i + 4)
    });
    if rtx2 {
        return true;
    }
    let gtx = any_prefix_match(low, "gtx", true, |after| {
        let i = skip_ws(low, after);
        let rest = &low[i..];
        if (rest.starts_with("950") || rest.starts_with("960")) && next_is_not_word(low, i + 3) {
            return true;
        }
        if (rest.starts_with("10") || rest.starts_with("16"))
            && i + 4 <= b.len()
            && b[i + 2].is_ascii_digit()
            && b[i + 3].is_ascii_digit()
            && next_is_not_word(low, i + 4)
        {
            return true;
        }
        false
    });
    if gtx {
        return true;
    }
    any_prefix_match(low, "mx", true, |after| {
        let i = skip_ws(low, after);
        i + 3 <= b.len()
            && matches!(b[i], b'1'..=b'5')
            && b[i + 1].is_ascii_digit()
            && b[i + 2].is_ascii_digit()
            && next_is_not_word(low, i + 3)
    })
}

fn match_quadro_pt(low: &str) -> bool {
    // \bquadro\s*[pt]\d+
    let b = low.as_bytes();
    any_prefix_match(low, "quadro", true, |after| {
        let i = skip_ws(low, after);
        i + 1 < b.len() && matches!(b[i], b'p' | b't') && b[i + 1].is_ascii_digit()
    })
}

fn match_nvidia_t_series(low: &str) -> bool {
    // \bnvidia\s+t(400|600|1000|2000)\b
    any_prefix_match(low, "nvidia", true, |after| {
        let i = skip_ws(low, after);
        if i == after {
            return false; // 需要 \s+（至少一个空白字符）
        }
        let rest = &low[i..];
        for tok in ["t400", "t600", "t1000", "t2000"] {
            if rest.starts_with(tok) && next_is_not_word(low, i + tok.len()) {
                return true;
            }
        }
        false
    })
}

fn match_rx_4digit_opt_alpha(low: &str, first_digits: &[u8], second_digits: Option<&[u8]>) -> bool {
    // \brx\s*[first][second]\d{2}[a-z]?\b 或 \brx\s*[first]\d{3}[a-z]?\b
    let b = low.as_bytes();
    any_prefix_match(low, "rx", true, |after| {
        let i = skip_ws(low, after);
        if i + 4 > b.len() || !first_digits.contains(&b[i]) {
            return false;
        }
        if let Some(secs) = second_digits {
            if !secs.contains(&b[i + 1]) {
                return false;
            }
            if b[i + 2] != b'0' || b[i + 3] != b'0' {
                return false;
            }
        } else if !b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            return false;
        }
        let mut end = i + 4;
        if end < b.len() && b[end].is_ascii_lowercase() {
            end += 1;
        }
        next_is_not_word(low, end)
    })
}

fn match_amd_pro_w(low: &str) -> bool {
    // \bpro\s*w[67]\d{3}\b
    let b = low.as_bytes();
    any_prefix_match(low, "pro", true, |after| {
        let i = skip_ws(low, after);
        i + 5 <= b.len()
            && b[i] == b'w'
            && matches!(b[i + 1], b'6' | b'7')
            && b[i + 2..i + 5].iter().all(u8::is_ascii_digit)
            && next_is_not_word(low, i + 5)
    })
}

fn match_amd_rx_vp9(low: &str) -> bool {
    // \brx\s*(4\d{2}|5\d{2}|5\d{3}[a-z]?|6[345]00[a-z]?)\b
    let b = low.as_bytes();
    any_prefix_match(low, "rx", true, |after| {
        let i = skip_ws(low, after);
        // 4\d{2} | 5\d{2}
        if i + 3 <= b.len()
            && matches!(b[i], b'4' | b'5')
            && b[i + 1].is_ascii_digit()
            && b[i + 2].is_ascii_digit()
            && next_is_not_word(low, i + 3)
        {
            return true;
        }
        // 5\d{3}[a-z]?
        if i + 4 <= b.len() && b[i] == b'5' && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            let mut end = i + 4;
            if end < b.len() && b[end].is_ascii_lowercase() {
                end += 1;
            }
            if next_is_not_word(low, end) {
                return true;
            }
        }
        // 6[345]00[a-z]?
        if i + 4 <= b.len()
            && b[i] == b'6'
            && matches!(b[i + 1], b'3' | b'4' | b'5')
            && b[i + 2] == b'0'
            && b[i + 3] == b'0'
        {
            let mut end = i + 4;
            if end < b.len() && b[end].is_ascii_lowercase() {
                end += 1;
            }
            if next_is_not_word(low, end) {
                return true;
            }
        }
        false
    })
}

fn match_intel_uhd_av1(low: &str) -> bool {
    // uhd\s*graphics\s*7[1357]0\b
    let b = low.as_bytes();
    any_prefix_match(low, "uhd", false, |after| {
        let i = skip_ws(low, after);
        if !low[i..].starts_with("graphics") {
            return false;
        }
        let j = skip_ws(low, i + "graphics".len());
        j + 3 <= b.len()
            && b[j] == b'7'
            && matches!(b[j + 1], b'1' | b'3' | b'5' | b'7')
            && b[j + 2] == b'0'
            && next_is_not_word(low, j + 3)
    })
}

fn match_intel_core_ultra(low: &str) -> bool {
    // intel\(r\)\s*graphics\b
    any_prefix_match(low, "intel(r)", false, |after| {
        let i = skip_ws(low, after);
        low[i..].starts_with("graphics") && next_is_not_word(low, i + "graphics".len())
    })
}

fn match_intel_vp9(low: &str) -> bool {
    // \b(hd\s*graphics\s*[56]\d{2}|uhd\s*graphics)\b
    let b = low.as_bytes();
    let hd = any_prefix_match(low, "hd", true, |after| {
        let i = skip_ws(low, after);
        if !low[i..].starts_with("graphics") {
            return false;
        }
        let j = skip_ws(low, i + "graphics".len());
        j + 3 <= b.len()
            && matches!(b[j], b'5' | b'6')
            && b[j + 1].is_ascii_digit()
            && b[j + 2].is_ascii_digit()
            && next_is_not_word(low, j + 3)
    });
    if hd {
        return true;
    }
    any_prefix_match(low, "uhd", true, |after| {
        let i = skip_ws(low, after);
        low[i..].starts_with("graphics") && next_is_not_word(low, i + "graphics".len())
    })
}

/// 根据显卡名称列表判断 `(av1_hwdec, vp9_hwdec)`，双显卡取并集能力。
/// 空列表保守返回 `(false, true)`（VP9 优先，避免盲目软解高分 AV1）。
pub fn classify_gpu_hwdec<S: AsRef<str>>(gpu_names: &[S]) -> (bool, bool) {
    if gpu_names.is_empty() {
        return (false, true);
    }

    let mut av1 = false;
    let mut vp9 = false;
    for name in gpu_names {
        let low = name.as_ref().to_lowercase();

        // ── NVIDIA ──
        if low.contains("nvidia")
            || low.contains("geforce")
            || low.contains("quadro")
            || low.contains("rtx")
        {
            if low.contains("quadro rtx") {
                vp9 = true;
            } else if match_rtx_345xxx(&low)
                || match_rtx_axxx(&low)
                || (low.contains("rtx") && (low.contains("ada") || low.contains("blackwell")))
                || match_rtx_pro_xxx(&low)
                || ["l4", "l40", "h100", "h200", "b100", "b200"]
                    .iter()
                    .any(|tok| has_word_token(&low, tok))
            {
                av1 = true;
                vp9 = true;
            } else if match_nv_vp9_consumer(&low)
                || match_quadro_pt(&low)
                || match_nvidia_t_series(&low)
            {
                vp9 = true;
            }
        }

        // ── AMD ──
        if low.contains("amd") || low.contains("radeon") {
            let is_navi24 = match_rx_4digit_opt_alpha(&low, b"6", Some(b"345"));
            if !is_navi24
                && (match_rx_4digit_opt_alpha(&low, b"6789", None)
                    || [
                        "610m", "660m", "680m", "740m", "760m", "780m", "840m", "860m", "880m",
                        "890m",
                    ]
                    .iter()
                    .any(|tok| has_word_token(&low, tok))
                    || match_amd_pro_w(&low))
            {
                av1 = true;
                vp9 = true;
            } else if match_amd_rx_vp9(&low)
                || low.contains("vega")
                || low.contains("radeon(tm) graphics")
            {
                vp9 = true;
            }
        }

        // ── Intel ──
        if low.contains("intel") {
            if low.contains("arc")
                || low.contains("iris(r) xe")
                || low.contains("iris xe")
                || match_intel_uhd_av1(&low)
                || match_intel_core_ultra(&low)
            {
                av1 = true;
                vp9 = true;
            } else if match_intel_vp9(&low) || low.contains("iris") {
                vp9 = true;
            }
        }
    }

    (av1, vp9 || av1)
}

pub fn yt_codec_family(vcodec: Option<&str>) -> CodecFamily {
    let vc = vcodec.unwrap_or("").to_lowercase();
    if vc.starts_with("av01") || vc == "av1" {
        CodecFamily::Av1
    } else if vc.starts_with("vp09") || vc.starts_with("vp9") {
        CodecFamily::Vp9
    } else if vc.starts_with("avc1") || vc.contains("h264") || vc.contains("264") {
        CodecFamily::Avc
    } else {
        CodecFamily::Other
    }
}

pub fn yt_audio_weight(acodec: Option<&str>) -> u8 {
    let ac = acodec.unwrap_or("").to_lowercase();
    if ac.contains("opus") {
        2
    } else if ac.contains("mp4a") || ac.contains("aac") {
        1
    } else {
        0
    }
}

pub fn is_direct_http(fmt: &Value) -> bool {
    let proto = json_str_or_empty(fmt.get("protocol")).to_lowercase();
    if !proto.is_empty() {
        return proto == "https" || proto == "http";
    }
    let url = json_str_or_empty(fmt.get("url")).to_lowercase();
    (url.starts_with("https://") || url.starts_with("http://")) && !url.contains(".m3u8")
}

/// 按视频短边评估清晰度档位（1080x1920 竖屏短边 = 1080）。
pub fn fmt_short_side(fmt: &Value) -> i64 {
    let w = safe_int(fmt.get("width"), 0);
    let h = safe_int(fmt.get("height"), 0);
    if w > 0 && h > 0 {
        w.min(h)
    } else {
        w.max(h)
    }
}

pub fn is_hdr_fmt(fmt: &Value) -> bool {
    let dr = json_str_or_empty(fmt.get("dynamic_range"))
        .trim()
        .to_uppercase();
    if !dr.is_empty() && dr != "SDR" {
        return true;
    }
    let vc = json_str_or_empty(fmt.get("vcodec")).to_lowercase();
    vc.starts_with("vp9.2")
}

pub fn is_drc_audio(fmt: &Value) -> bool {
    let fid = json_str_or_empty(fmt.get("format_id")).to_lowercase();
    let note = json_str_or_empty(fmt.get("format_note")).to_lowercase();
    fid.contains("-drc") || note.contains("drc")
}

/// 多语言配音视频选轨优先级：3=原声/默认轨，2=匹配视频主语言，1=无多语言标记，0=其他配音轨。
pub fn audio_lang_priority(fmt: &Value, video_lang: &str) -> u8 {
    let note = json_str_or_empty(fmt.get("format_note")).to_lowercase();
    if note.contains("original") || note.contains("(default)") {
        return 3;
    }
    if json_str_or_empty(fmt.get("audio_track_type")).to_lowercase() == "original" {
        return 3;
    }
    let flang = json_str_or_empty(fmt.get("language")).trim().to_lowercase();
    if !video_lang.is_empty() && !flang.is_empty() {
        let vbase = video_lang.split('-').next().unwrap_or("");
        let fbase = flang.split('-').next().unwrap_or("");
        if flang == video_lang || fbase == vbase {
            return 2;
        }
    }
    if flang.is_empty() {
        return 1;
    }
    0
}

/// 从 `subtitles` / `automatic_captions` 提取首选中文 + 英文字幕直链（最多 2 条，vtt/srt 优先）。
pub fn pick_yt_subtitles(info: &Value) -> Vec<String> {
    let subs_map = info.get("subtitles");
    let auto_map = info.get("automatic_captions");

    fn find_url(pool: Option<&Value>, lang_prefs: &[&str]) -> Option<String> {
        let map = pool?.as_object()?;
        for &lang in lang_prefs {
            let Some(tracks) = map.get(lang).and_then(Value::as_array) else {
                continue;
            };
            for ext_pref in ["vtt", "srt"] {
                for t in tracks {
                    let Some(obj) = t.as_object() else {
                        continue;
                    };
                    let url_val = obj.get("url");
                    if !json_is_truthy(url_val) {
                        continue;
                    }
                    let ext = json_str_or_empty(obj.get("ext")).to_lowercase();
                    if ext == ext_pref {
                        return Some(json_str_or_empty(url_val));
                    }
                }
            }
        }
        None
    }

    let zh_prefs = ["zh-Hans", "zh-CN", "zh", "zh-Hant", "zh-TW"];
    let en_prefs = ["en", "en-US", "en-GB", "en-orig"];
    let mut picked = Vec::new();
    for prefs in [&zh_prefs[..], &en_prefs[..]] {
        let url = find_url(subs_map, prefs).or_else(|| find_url(auto_map, prefs));
        if let Some(u) = url {
            if !u.is_empty() && !picked.contains(&u) {
                picked.push(u);
            }
        }
    }
    picked
}

/// 按设备画像生成动态 `--ytdl-format` 表达式（长边包围盒兼顾横/竖屏）。
pub fn build_ytdl_format(profile: &DeviceProfile) -> String {
    let mh = profile.max_height as f64;
    let max_long = (mh * 16.0 / 9.0).round_ties_even() as i64;
    let box_expr = format!("[width<={max_long}][height<={max_long}]");
    if profile.av1_hwdec {
        format!(
            "bestvideo{box_expr}[vcodec^=av01]+bestaudio[acodec^=opus]/\
             bestvideo{box_expr}[vcodec^=vp9]+bestaudio[acodec^=opus]/\
             bestvideo{box_expr}+bestaudio/best"
        )
    } else if profile.vp9_hwdec {
        format!(
            "bestvideo{box_expr}[vcodec^=vp9]+bestaudio[acodec^=opus]/\
             bestvideo{box_expr}[vcodec^=avc1]+bestaudio/\
             bestvideo{box_expr}[vcodec!^=av01]+bestaudio/best"
        )
    } else {
        format!(
            "bestvideo{box_expr}[vcodec^=avc1]+bestaudio/\
             bestvideo{box_expr}[vcodec!^=av01][vcodec!^=vp9][vcodec!^=vp09]+bestaudio/\
             bestvideo{box_expr}[vcodec!^=av01]+bestaudio/best"
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct YtPickedDirect {
    pub title: String,
    pub video_url: String,
    pub audio_url: Option<String>,
    pub vdesc: String,
    pub adesc: String,
    /// 按插入顺序合并后的 HTTP 头（`info.http_headers` + `video_fmt.http_headers` 覆盖）。
    pub http_headers: Vec<(String, String)>,
    pub video_fmt: Value,
    pub sub_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum YtPickResult {
    FallbackYtdl { reason: String, title: String },
    Direct(Box<YtPickedDirect>),
}

#[derive(Debug, Clone, Copy)]
struct VideoSortKey {
    short_side: i64,
    is_hdr: u8,
    is_hfr: u8,
    is_direct: u8,
    eff_br_1dp: f64,
    codec_weight: i32,
    raw_br: f64,
}

impl VideoSortKey {
    fn cmp_key(&self, other: &Self) -> Ordering {
        self.short_side
            .cmp(&other.short_side)
            .then_with(|| self.is_hdr.cmp(&other.is_hdr))
            .then_with(|| self.is_hfr.cmp(&other.is_hfr))
            .then_with(|| self.is_direct.cmp(&other.is_direct))
            .then_with(|| self.eff_br_1dp.total_cmp(&other.eff_br_1dp))
            .then_with(|| self.codec_weight.cmp(&other.codec_weight))
            .then_with(|| self.raw_br.total_cmp(&other.raw_br))
    }
}

#[derive(Debug, Clone, Copy)]
struct AudioSortKey {
    lang_priority: u8,
    lang_pref: f64,
    is_direct: u8,
    eff_abr: f64,
    audio_weight: u8,
    raw_abr: f64,
}

impl AudioSortKey {
    fn cmp_key(&self, other: &Self) -> Ordering {
        self.lang_priority
            .cmp(&other.lang_priority)
            .then_with(|| self.lang_pref.total_cmp(&other.lang_pref))
            .then_with(|| self.is_direct.cmp(&other.is_direct))
            .then_with(|| self.eff_abr.total_cmp(&other.eff_abr))
            .then_with(|| self.audio_weight.cmp(&other.audio_weight))
            .then_with(|| self.raw_abr.total_cmp(&other.raw_abr))
    }
}

fn merge_headers(info: &Value, best_v: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for src in [info.get("http_headers"), best_v.get("http_headers")] {
        let Some(map) = src.and_then(Value::as_object) else {
            continue;
        };
        for (k, v) in map {
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Null => continue,
                other => other.to_string(),
            };
            if let Some(entry) = out.iter_mut().find(|(ek, _)| ek == k) {
                entry.1 = val;
            } else {
                out.push((k.clone(), val));
            }
        }
    }
    out
}

/// 根据设备画像对 YouTube `yt-dlp -J` 元信息主动选流配比，逐项对照 `pick_yt_streams`。
pub fn pick_yt_streams(info: &Value, profile: &DeviceProfile) -> YtPickResult {
    let title = json_str_or_empty(info.get("title"));

    if json_is_truthy(info.get("is_live"))
        || info.get("live_status").and_then(Value::as_str) == Some("is_live")
    {
        return YtPickResult::FallbackYtdl {
            reason: "直播流走 ytdl_hook".to_string(),
            title,
        };
    }

    let raw_fmts: Vec<&Value> = info
        .get("formats")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|f| f.is_object()).collect())
        .unwrap_or_default();

    let valid: Vec<&Value> = raw_fmts
        .into_iter()
        .filter(|f| {
            json_is_truthy(f.get("url"))
                && json_str_or_empty(f.get("ext")).to_lowercase() != "mhtml"
                && !json_str_or_empty(f.get("protocol"))
                    .to_lowercase()
                    .contains("mhtml")
        })
        .collect();

    let mut vids: Vec<&Value> = valid
        .iter()
        .copied()
        .filter(|f| codec_is_present(f.get("vcodec")))
        .collect();
    if vids.is_empty() {
        return YtPickResult::FallbackYtdl {
            reason: "未解析到可用视频流".to_string(),
            title,
        };
    }

    let auds: Vec<&Value> = valid
        .iter()
        .copied()
        .filter(|f| !codec_is_present(f.get("vcodec")) && codec_is_present(f.get("acodec")))
        .collect();
    if auds.is_empty() {
        let muxed_vids: Vec<&Value> = vids
            .iter()
            .copied()
            .filter(|f| codec_is_present(f.get("acodec")))
            .collect();
        if !muxed_vids.is_empty() {
            vids = muxed_vids;
        }
    }

    let max_h = profile.max_height as i64;
    let refresh_hz = profile.refresh_hz;
    let codec_weights = profile.codec_weights;

    // 1) 分辨率上限筛选：按短边 min(w, h) 比对，兼顾竖屏视频
    let within: Vec<&Value> = vids
        .iter()
        .copied()
        .filter(|f| fmt_short_side(f) <= max_h)
        .collect();
    let mut candidates = if !within.is_empty() {
        within
    } else {
        let min_s = vids.iter().map(|f| fmt_short_side(f)).min().unwrap_or(0);
        vids.into_iter()
            .filter(|f| fmt_short_side(f) == min_s)
            .collect()
    };

    // 2) 硬解兼容保护
    if !profile.av1_hwdec {
        let safe: Vec<&Value> = candidates
            .iter()
            .copied()
            .filter(|f| {
                let vc = json_str_or_empty(f.get("vcodec"));
                !(yt_codec_family(Some(&vc)) == CodecFamily::Av1 && fmt_short_side(f) >= 1080)
            })
            .collect();
        if !safe.is_empty() {
            candidates = safe;
        }
    }

    if !profile.vp9_hwdec {
        let avc_only: Vec<&Value> = candidates
            .iter()
            .copied()
            .filter(|f| {
                let vc = json_str_or_empty(f.get("vcodec"));
                yt_codec_family(Some(&vc)) == CodecFamily::Avc
            })
            .collect();
        if !avc_only.is_empty() {
            let max_avc_s = avc_only
                .iter()
                .map(|f| fmt_short_side(f))
                .max()
                .unwrap_or(0);
            let max_cand_s = candidates
                .iter()
                .map(|f| fmt_short_side(f))
                .max()
                .unwrap_or(0);
            if max_avc_s >= 720 || max_avc_s >= max_cand_s {
                candidates = avc_only;
            }
        }
    }

    // 3) 7 元组联合降序（稳定：并列保留先出现项，与 Python sorted(reverse=True)[0] 一致）
    let video_key = |f: &Value| -> VideoSortKey {
        let vc = json_str_or_empty(f.get("vcodec"));
        let fam = yt_codec_family(Some(&vc));
        let br = safe_float(json_or(f.get("vbr"), f.get("tbr")), 0.0);
        let fps = safe_float(f.get("fps"), 0.0);
        let eff_br = br * fam.eff_mult();
        let cw = codec_weights.get(fam);
        VideoSortKey {
            short_side: fmt_short_side(f),
            is_hdr: u8::from(is_hdr_fmt(f)),
            is_hfr: if refresh_hz > 35 && fps >= 50.0 { 1 } else { 0 },
            is_direct: u8::from(is_direct_http(f)),
            eff_br_1dp: if cw > 0 {
                round_1dp(eff_br)
            } else {
                round_1dp(br * 0.5)
            },
            codec_weight: cw,
            raw_br: br,
        }
    };

    let mut best_v = candidates[0];
    let mut best_v_key = video_key(best_v);
    for &cand in &candidates[1..] {
        let k = video_key(cand);
        if k.cmp_key(&best_v_key) == Ordering::Greater {
            best_v = cand;
            best_v_key = k;
        }
    }

    let best_vc = json_str_or_empty(best_v.get("vcodec"));
    let fam = yt_codec_family(Some(&best_vc));
    let fam_label = match fam {
        CodecFamily::Av1 => "AV1".to_string(),
        CodecFamily::Vp9 => "VP9".to_string(),
        CodecFamily::Avc => "H.264".to_string(),
        CodecFamily::Other => {
            if best_vc.is_empty() {
                "?".to_string()
            } else {
                best_vc
            }
        }
    };
    let vh = fmt_short_side(best_v);
    let vw_raw = safe_int(best_v.get("width"), 0);
    let vh_raw = safe_int(best_v.get("height"), 0);
    let is_portrait = vw_raw > 0 && vh_raw > vw_raw;
    let vfps = safe_int(best_v.get("fps"), 0);
    let vbr = safe_int(json_or(best_v.get("vbr"), best_v.get("tbr")), 0);
    let hdr_str = if is_hdr_fmt(best_v) { " HDR" } else { "" };
    let fps_str = if vfps > 30 {
        format!("{vfps}fps")
    } else {
        String::new()
    };
    let br_str = if vbr > 0 {
        format!(" {vbr}kbps")
    } else {
        String::new()
    };
    let res_str = if is_portrait {
        format!("{vw_raw}x{vh_raw}")
    } else {
        format!("{vh}p")
    };
    let fid = match best_v.get("format_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Null) => "None".to_string(),
        Some(other) => other.to_string(),
        None => "?".to_string(),
    };
    let vdesc = format!("{fam_label} {res_str}{fps_str}{hdr_str}{br_str} (itag={fid})");

    // 4) 音频流配比：非 DRC 优先 → 原声/主语言优先 → language_preference → 直链协议 → 等效音质(float)
    let mut best_a: Option<&Value> = None;
    let adesc = if !auds.is_empty() {
        let non_drc: Vec<&Value> = auds.iter().copied().filter(|f| !is_drc_audio(f)).collect();
        let audio_pool = if !non_drc.is_empty() { non_drc } else { auds };
        let video_lang = json_str_or_empty(info.get("language"))
            .trim()
            .to_lowercase();

        let audio_key = |f: &Value| -> AudioSortKey {
            let ac = json_str_or_empty(f.get("acodec"));
            let aw = yt_audio_weight(Some(&ac));
            let abr = safe_float(json_or(f.get("abr"), f.get("tbr")), 0.0);
            let eff_abr = abr
                * match aw {
                    2 => 1.25,
                    1 => 1.0,
                    _ => 0.8,
                };
            AudioSortKey {
                lang_priority: audio_lang_priority(f, &video_lang),
                lang_pref: safe_float(f.get("language_preference"), 0.0),
                is_direct: u8::from(is_direct_http(f)),
                eff_abr,
                audio_weight: aw,
                raw_abr: abr,
            }
        };

        let mut cur_best = audio_pool[0];
        let mut cur_key = audio_key(cur_best);
        for &cand in &audio_pool[1..] {
            let k = audio_key(cand);
            if k.cmp_key(&cur_key) == Ordering::Greater {
                cur_best = cand;
                cur_key = k;
            }
        }
        best_a = Some(cur_best);

        let ac_low = json_str_or_empty(cur_best.get("acodec")).to_lowercase();
        let ac_label = if ac_low.contains("opus") {
            "Opus".to_string()
        } else if ac_low.contains("mp4a") || ac_low.contains("aac") {
            "AAC".to_string()
        } else {
            ac_low
        };
        let abr = safe_int(json_or(cur_best.get("abr"), cur_best.get("tbr")), 0);
        let alang = json_str_or_empty(cur_best.get("language"))
            .trim()
            .to_string();
        let lang_str = if !alang.is_empty() {
            format!(" [{alang}]")
        } else {
            String::new()
        };
        if abr > 0 {
            format!("{ac_label} {abr}kbps{lang_str}")
        } else {
            format!("{ac_label}{lang_str}")
        }
    } else if codec_is_present(best_v.get("acodec")) {
        let ac = match best_v.get("acodec") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "None".to_string(),
        };
        format!("内置音轨({ac})")
    } else {
        "无独立音轨".to_string()
    };

    let http_headers = merge_headers(info, best_v);
    let sub_urls = pick_yt_subtitles(info);
    let video_url = json_str_or_empty(best_v.get("url"));
    let audio_url = best_a.map(|a| json_str_or_empty(a.get("url")));

    YtPickResult::Direct(Box::new(YtPickedDirect {
        title,
        video_url,
        audio_url,
        vdesc,
        adesc,
        http_headers,
        video_fmt: best_v.clone(),
        sub_urls,
    }))
}

/// 对照 `_run_ytdlp_json` L2047：识别 YouTube 人机验证 stderr。
pub fn is_bot_check_stderr(stderr: &str) -> bool {
    stderr.contains("Sign in to confirm") || stderr.contains("not a bot")
}

/// 对照 `_run_ytdlp_json` L2049-2050：取最后一条非空报错行（截断至 200 字符），无则 `exit=<code>`。
pub fn extract_ytdlp_error_line(stderr: &str, returncode: i32) -> String {
    match stderr.lines().map(str::trim).rfind(|s| !s.is_empty()) {
        Some(line) => line.chars().take(200).collect(),
        None => format!("exit={returncode}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gpu_classification_covers_all_vendors_and_exclusions() {
        assert_eq!(classify_gpu_hwdec::<&str>(&[]), (false, true));
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA GeForce RTX 5060"]),
            (true, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA GeForce RTX 3060 Laptop GPU"]),
            (true, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA Quadro RTX 4000"]),
            (false, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA RTX PRO 2000 Blackwell"]),
            (true, true)
        );
        assert_eq!(classify_gpu_hwdec(&["NVIDIA T1000"]), (false, true));
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA GeForce RTX 2080 Ti"]),
            (false, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA GeForce GTX 1060 6GB"]),
            (false, true)
        );
        assert_eq!(classify_gpu_hwdec(&["AMD Radeon RX 6700 XT"]), (true, true));
        assert_eq!(classify_gpu_hwdec(&["AMD Radeon RX 6800M"]), (true, true));
        assert_eq!(classify_gpu_hwdec(&["AMD Radeon RX 7700S"]), (true, true));
        assert_eq!(
            classify_gpu_hwdec(&["AMD Radeon RX 6500 XT"]),
            (false, true)
        );
        assert_eq!(classify_gpu_hwdec(&["AMD Radeon RX 6500M"]), (false, true));
        assert_eq!(classify_gpu_hwdec(&["AMD Radeon 610M"]), (true, true));
        assert_eq!(classify_gpu_hwdec(&["AMD Radeon 860M"]), (true, true));
        assert_eq!(
            classify_gpu_hwdec(&["Intel(R) Iris(R) Xe Graphics"]),
            (true, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["Intel(R) UHD Graphics 710"]),
            (true, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["Intel(R) UHD Graphics 630"]),
            (false, true)
        );
        assert_eq!(
            classify_gpu_hwdec(&["NVIDIA GeForce GT 710"]),
            (false, false)
        );
        assert_eq!(
            classify_gpu_hwdec(&["AMD Radeon(TM) Graphics", "NVIDIA GeForce RTX 5060"]),
            (true, true)
        );
    }

    #[test]
    fn virtual_gpu_filter_and_resolution_tiers() {
        let filtered = filter_physical_gpus(&[
            "Parsec Virtual Display Adapter",
            "NVIDIA GeForce RTX 4070",
            "Microsoft Basic Display Driver",
            "NVIDIA GeForce RTX 4070",
        ]);
        assert_eq!(filtered, vec!["NVIDIA GeForce RTX 4070"]);
        let all_virtual = filter_physical_gpus(&["VMware SVGA 3D", "Citrix Indirect Display"]);
        assert!(all_virtual.is_empty());
        assert_eq!(classify_gpu_hwdec(&all_virtual), (false, true));

        assert_eq!(resolution_tier(1024, 768), (1080, "1080p"));
        assert_eq!(resolution_tier(1920, 1080), (1080, "1080p"));
        assert_eq!(resolution_tier(2560, 1440), (1440, "2K"));
        assert_eq!(resolution_tier(2880, 1800), (2160, "2.8K+"));
        assert_eq!(resolution_tier(3840, 2160), (2160, "4K"));
        assert_eq!(resolution_tier(1080, 1920), (1080, "1080p"));
    }

    #[test]
    fn round_1dp_matches_python_decimal_ties_even() {
        assert_eq!(round_1dp(33253.3323), 33253.3);
        assert_eq!(round_1dp(33228.41855), 33228.4);
        assert_eq!(round_1dp(2.65), 2.6);
        assert_eq!(round_1dp(2.75), 2.8);
        assert_eq!(round_1dp(0.15), 0.1);
        assert_eq!(safe_int(Some(&json!("1920.0")), 0), 1920);
        assert_eq!(safe_int(Some(&json!(2.5)), 0), 2);
        assert_eq!(safe_int(Some(&json!(3.5)), 0), 4);
    }

    #[test]
    fn bot_check_and_stderr_extract() {
        assert!(is_bot_check_stderr(
            "ERROR: Sign in to confirm you're not a bot."
        ));
        assert!(!is_bot_check_stderr("ERROR: HTTP Error 404: Not Found"));
        assert_eq!(
            extract_ytdlp_error_line("warn\n  ERROR: boom  \n\n", 1),
            "ERROR: boom"
        );
        assert_eq!(extract_ytdlp_error_line("   ", 2), "exit=2");
    }

    #[test]
    fn device_profile_from_hardware_valid_defaults_and_tiers() {
        let fallback = DeviceProfile::from_hardware(1920, 1080, 60, vec![]);
        assert!(fallback.width > 0 && fallback.refresh_hz > 0);
        assert_eq!(fallback.max_height, 1080);
        assert_eq!((fallback.av1_hwdec, fallback.vp9_hwdec), (false, true));

        let uhd =
            DeviceProfile::from_hardware(3840, 2160, 120, vec!["NVIDIA GeForce RTX 5060".into()]);
        assert_eq!(uhd.max_height, 2160);
        assert_eq!(uhd.tier, "4K");
        assert!(uhd.av1_hwdec && uhd.vp9_hwdec);
    }

    #[test]
    fn tie_stability_and_helper_edge_cases() {
        // 完整并列保留先出现项（与 Python sorted(reverse=True)[0] 一致）
        let info = json!({
            "title": "Tie",
            "language": "en-US",
            "formats": [
                {"format_id": "v1", "width": 1920, "height": 1080, "fps": 60, "vbr": 3000,
                 "vcodec": "vp9", "acodec": "none", "url": "https://cdn.example/v1"},
                {"format_id": "v2", "width": 1920, "height": 1080, "fps": 60, "vbr": 3000,
                 "vcodec": "vp9", "acodec": "none", "url": "https://cdn.example/v2"},
                {"format_id": "a1", "vcodec": "none", "acodec": "opus", "abr": 128,
                 "language": "en-GB", "url": "https://cdn.example/a1"},
                {"format_id": "a2", "vcodec": "none", "acodec": "opus", "abr": 128,
                 "language": "en-GB", "url": "https://cdn.example/a2"}
            ]
        });
        let prof = DeviceProfile::custom(1080, 60, false, true);
        let YtPickResult::Direct(d) = pick_yt_streams(&info, &prof) else {
            panic!("expected direct");
        };
        assert_eq!(d.video_url, "https://cdn.example/v1");
        assert_eq!(d.audio_url.as_deref(), Some("https://cdn.example/a1"));

        // protocol 缺失时回退 URL 判断
        assert!(is_direct_http(&json!({"url": "https://cdn.example/v"})));
        assert!(!is_direct_http(
            &json!({"url": "https://cdn.example/v.m3u8"})
        ));
        // vp9.2 即使无 dynamic_range 也判 HDR
        assert!(is_hdr_fmt(&json!({"vcodec": "vp9.2"})));
        // audio_track_type == "original" 优先级 3；区域子标签匹配优先级 2；无语言 1；他语 0
        assert_eq!(
            audio_lang_priority(
                &json!({"audio_track_type": "original", "language": "ja"}),
                "en"
            ),
            3
        );
        assert_eq!(
            audio_lang_priority(&json!({"language": "en-GB"}), "en-us"),
            2
        );
        assert_eq!(audio_lang_priority(&json!({}), "en"), 1);
        assert_eq!(audio_lang_priority(&json!({"language": "fr"}), "en"), 0);

        // live_status == "is_live" 无 is_live 字段也回退
        let live2 = pick_yt_streams(&json!({"title": "LS", "live_status": "is_live"}), &prof);
        assert!(matches!(live2, YtPickResult::FallbackYtdl { .. }));
    }
}
