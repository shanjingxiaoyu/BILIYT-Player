//! 运行时系统中文字体加载（不静态打包任何大字体）。
//!
//! eframe `default_fonts` 已关闭，因此本模块负责按跨平台候选路径读取系统字体字节，
//! 并通过 `FontData::from_blob(Arc::new(bytes), index)` 插入 `Proportional` 与 `Monospace`
//! 家族首位。epaint 0.38（基于 skrifa）原生支持 `.ttc` 的 `index` 字段。

use std::fs;
use std::path::Path;
use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

/// 单个系统中文字体候选条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontCandidate {
    /// 字体文件绝对路径。
    pub path: &'static str,
    /// 用于 `Proportional` 家族的 `.ttc` 面索引（单字体文件为 0）。
    pub proportional_index: u32,
    /// 用于 `Monospace` 家族的 `.ttc` 面索引（单字体文件为 0）。
    pub mono_index: u32,
    /// 便于日志显示的名称。
    pub name: &'static str,
}

/// 跨平台中文字体候选列表（顺序即优先级）。
///
/// Linux `NotoSansCJK-Regular.ttc` 的索引经 `fc-query` 实测确认：
/// - index 2 = `Noto Sans CJK SC (Regular)`
/// - index 7 = `Noto Sans Mono CJK SC (Regular)`
pub const SYSTEM_CJK_CANDIDATES: &[FontCandidate] = &[
    // Windows
    FontCandidate {
        path: r"C:\Windows\Fonts\msyh.ttc",
        proportional_index: 0,
        mono_index: 0,
        name: "Microsoft YaHei",
    },
    FontCandidate {
        path: r"C:\Windows\Fonts\msyhbd.ttc",
        proportional_index: 0,
        mono_index: 0,
        name: "Microsoft YaHei Bold",
    },
    FontCandidate {
        path: r"C:\Windows\Fonts\simhei.ttf",
        proportional_index: 0,
        mono_index: 0,
        name: "SimHei",
    },
    // Linux
    FontCandidate {
        path: "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        proportional_index: 2,
        mono_index: 7,
        name: "Noto Sans CJK SC",
    },
    FontCandidate {
        path: "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        proportional_index: 2,
        mono_index: 7,
        name: "Noto Sans CJK SC",
    },
    FontCandidate {
        path: "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        proportional_index: 0,
        mono_index: 0,
        name: "WenQuanYi Micro Hei",
    },
    FontCandidate {
        path: "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        proportional_index: 0,
        mono_index: 0,
        name: "WenQuanYi Zen Hei",
    },
    FontCandidate {
        path: "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        proportional_index: 0,
        mono_index: 0,
        name: "Droid Sans Fallback",
    },
    // macOS
    FontCandidate {
        path: "/System/Library/Fonts/PingFang.ttc",
        proportional_index: 0,
        mono_index: 0,
        name: "PingFang SC",
    },
    FontCandidate {
        path: "/System/Library/Fonts/STHeiti Light.ttc",
        proportional_index: 0,
        mono_index: 0,
        name: "STHeiti Light",
    },
];

/// 未找到系统中文字体时的提示文案。
pub const MISSING_FONT_WARNING: &str = "未找到系统中文字体，界面中文可能显示为方块。";

/// 字体加载结果，供 GUI 在日志区反馈。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontLoadResult {
    /// 命中的字体名称；未找到时为 `None`。
    pub font_name: Option<String>,
    /// 命中的字体文件路径；未找到时为 `None`。
    pub path: Option<String>,
    /// 缺失或读取失败时的用户可见告警。
    pub warning: Option<String>,
}

/// 纯候选搜索逻辑：按顺序返回第一个满足 `exists` 的候选条目。
pub fn find_first_font(
    candidates: &[FontCandidate],
    exists: impl Fn(&str) -> bool,
) -> Option<&FontCandidate> {
    candidates.iter().find(|c| exists(c.path))
}

/// 从候选列表读取首个可用字体字节并构建 `FontDefinitions`。
pub fn build_font_definitions(candidates: &[FontCandidate]) -> (FontDefinitions, FontLoadResult) {
    let mut defs = FontDefinitions::default();
    let Some(cand) = find_first_font(candidates, |p| Path::new(p).is_file()) else {
        return (
            defs,
            FontLoadResult {
                font_name: None,
                path: None,
                warning: Some(MISSING_FONT_WARNING.to_string()),
            },
        );
    };

    let bytes = match fs::read(cand.path) {
        Ok(b) if !b.is_empty() => b,
        Ok(_) => {
            return (
                defs,
                FontLoadResult {
                    font_name: None,
                    path: Some(cand.path.to_string()),
                    warning: Some(format!("{MISSING_FONT_WARNING}（字体文件为空）")),
                },
            );
        }
        Err(err) => {
            return (
                defs,
                FontLoadResult {
                    font_name: None,
                    path: Some(cand.path.to_string()),
                    warning: Some(format!("{MISSING_FONT_WARNING}（读取失败: {err}）")),
                },
            );
        }
    };

    // 同一份文件字节只读一次，以 Arc 共享给 Proportional 与 Monospace（支持 .ttc 面索引）。
    let blob: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes);

    let prop_key = "system_cjk_proportional".to_string();
    defs.font_data.insert(
        prop_key.clone(),
        Arc::new(FontData::from_blob(
            Arc::clone(&blob),
            cand.proportional_index,
        )),
    );
    defs.families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, prop_key.clone());

    let mono_key = if cand.mono_index == cand.proportional_index {
        prop_key
    } else {
        let key = "system_cjk_mono".to_string();
        defs.font_data.insert(
            key.clone(),
            Arc::new(FontData::from_blob(blob, cand.mono_index)),
        );
        key
    };
    defs.families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, mono_key);

    (
        defs,
        FontLoadResult {
            font_name: Some(cand.name.to_string()),
            path: Some(cand.path.to_string()),
            warning: None,
        },
    )
}

/// 将系统中文字体安装到 `egui::Context`，并返回结果供日志区提示。
pub fn install_system_cjk_fonts(ctx: &egui::Context) -> FontLoadResult {
    let (defs, result) = build_font_definitions(SYSTEM_CJK_CANDIDATES);
    ctx.set_fonts(defs);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_search_picks_first_existing_font() {
        let hit = find_first_font(SYSTEM_CJK_CANDIDATES, |p| {
            p.ends_with("DroidSansFallbackFull.ttf") || p.ends_with("PingFang.ttc")
        })
        .expect("should find fallback font");
        assert_eq!(hit.name, "Droid Sans Fallback");
    }

    #[test]
    fn candidate_search_returns_none_when_all_missing() {
        assert!(find_first_font(SYSTEM_CJK_CANDIDATES, |_| false).is_none());
    }

    #[test]
    fn missing_font_returns_warning_without_panicking() {
        let (defs, res) = build_font_definitions(&[]);
        assert!(defs.font_data.is_empty());
        assert!(res.font_name.is_none());
        let warn = res.warning.expect("should warn when no font found");
        assert!(warn.contains("未找到系统中文字体"));
    }

    #[test]
    fn candidates_cover_windows_linux_and_macos() {
        assert!(SYSTEM_CJK_CANDIDATES
            .iter()
            .any(|c| c.path.contains("msyh.ttc")));
        assert!(SYSTEM_CJK_CANDIDATES
            .iter()
            .any(|c| c.path.contains("msyhbd.ttc")));
        assert!(SYSTEM_CJK_CANDIDATES
            .iter()
            .any(|c| c.path.contains("simhei.ttf")));
        assert!(SYSTEM_CJK_CANDIDATES
            .iter()
            .any(|c| c.path.contains("NotoSansCJK-Regular.ttc")));
        assert!(SYSTEM_CJK_CANDIDATES.iter().any(|c| c.path.contains("wqy")));
        assert!(SYSTEM_CJK_CANDIDATES
            .iter()
            .any(|c| c.path.contains("DroidSansFallback")));
        assert!(SYSTEM_CJK_CANDIDATES
            .iter()
            .any(|c| c.path.contains("PingFang.ttc")));
    }

    #[test]
    fn load_system_font_if_present_uses_valid_indices() {
        let (defs, res) = build_font_definitions(SYSTEM_CJK_CANDIDATES);
        if let Some(name) = &res.font_name {
            assert!(res.warning.is_none());
            assert!(!defs.font_data.is_empty());
            assert!(!defs.families[&FontFamily::Proportional].is_empty());
            assert!(!defs.families[&FontFamily::Monospace].is_empty());
            if name == "Noto Sans CJK SC" {
                assert_eq!(defs.font_data["system_cjk_proportional"].index, 2);
                assert_eq!(defs.font_data["system_cjk_mono"].index, 7);
            }
        } else {
            assert!(res
                .warning
                .as_deref()
                .unwrap()
                .contains("未找到系统中文字体"));
        }
    }
}
