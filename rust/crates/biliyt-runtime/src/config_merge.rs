//! 运行时 mpv 配置合并与目录准备：
//! mpv 在 `--config-dir` 中只自动读取 `mpv.conf` 与 `input.conf`，不会自动读取
//! `mpv-common.conf` / `mpv-<platform>.conf`。
//!
//! 策略：
//! - 若源 `config_dir` 中已存在 `mpv.conf`：尊重用户现有配置，原样返回该目录，绝不覆盖。
//! - 否则将 `mpv-common.conf` 与当前平台 `mpv-<platform>.conf` 合并为运行时 `mpv.conf`：
//!   1. 先对输入文件执行红线 10 校验（非法段头或 profile 后误放全局选项直接报错）。
//!   2. 所有全局选项全部放在最前；同名全局键（ASCII 大小写不敏感）以平台项覆盖 common 项。
//!   3. 所有 `[profile]` 段全部放在全局选项之后；同名 profile 段以平台段覆盖 common 段。
//!   4. 再次对合并结果执行红线 10 校验（双保险）。
//! - 合并产物写入可写运行时缓存目录（绝不写回源 `config_dir`，兼容只读安装目录），
//!   并复制 `input.conf` 与 `scripts/`（用复制而非符号链接，避免 Windows 无权限）。

use crate::config_check::check_mpv_conf_profile_ordering;
use crate::deps::platform_mpv_conf_name;
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedConf {
    /// 全局选项：`(lowercase_key, raw_line)`，按首次出现顺序存放，重复键后者覆盖前者。
    globals: Vec<(String, String)>,
    /// 条件/命名 profile 段：`(profile_name, body_lines)`。
    profiles: Vec<(String, Vec<String>)>,
}

fn parse_conf_sections(content: &str, label: &str) -> Result<ParsedConf, String> {
    let violations = check_mpv_conf_profile_ordering(content);
    if !violations.is_empty() {
        let details: Vec<String> = violations
            .iter()
            .map(|v| format!("  L{}: {}", v.line_no, v.message))
            .collect();
        return Err(format!(
            "{label} 未通过红线 10 校验，拒绝合并：\n{}",
            details.join("\n")
        ));
    }

    let mut globals: Vec<(String, String)> = Vec::new();
    let mut profiles: Vec<(String, Vec<String>)> = Vec::new();
    let mut current_profile: Option<usize> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let end = line
                .find(']')
                .ok_or_else(|| format!("{label}: 未闭合的 profile 段头: {line}"))?;
            let name = line[1..end].trim().to_string();
            if let Some(pos) = profiles.iter().position(|(n, _)| n == &name) {
                profiles[pos].1.clear();
                current_profile = Some(pos);
            } else {
                profiles.push((name, Vec::new()));
                current_profile = Some(profiles.len() - 1);
            }
            continue;
        }

        if let Some(idx) = current_profile {
            profiles[idx].1.push(line.to_string());
        } else {
            let key = line
                .split_once('=')
                .map(|(k, _)| k.trim())
                .unwrap_or_else(|| line.split_whitespace().next().unwrap_or(line))
                .to_ascii_lowercase();
            if let Some(pos) = globals.iter().position(|(k, _)| k == &key) {
                globals[pos].1 = line.to_string();
            } else {
                globals.push((key, line.to_string()));
            }
        }
    }

    Ok(ParsedConf { globals, profiles })
}

/// 将 `mpv-common.conf` 与平台层 `mpv-<platform>.conf` 合并为一份合法的 `mpv.conf` 文本。
///
/// 规则：
/// - 全部全局选项位于第一个 `[profile]` 段头之前（红线 10）。
/// - 同名全局选项由平台层覆盖 common 层（保留 common 中的出现位置）。
/// - 同名 `[profile]` 段由平台层覆盖 common 层。
pub fn merge_mpv_configs(
    common_content: &str,
    platform_content: &str,
    platform_label: &str,
) -> Result<String, String> {
    let common = parse_conf_sections(common_content, "mpv-common.conf")?;
    let platform = parse_conf_sections(platform_content, platform_label)?;

    let mut globals = common.globals;
    let mut overridden_keys = Vec::new();
    for (key, line) in platform.globals {
        if let Some(pos) = globals.iter().position(|(k, _)| k == &key) {
            globals[pos].1 = line;
            overridden_keys.push(key);
        } else {
            globals.push((key, line));
        }
    }

    let mut profiles = common.profiles;
    for (name, body) in platform.profiles {
        if let Some(pos) = profiles.iter().position(|(n, _)| n == &name) {
            profiles[pos].1 = body;
        } else {
            profiles.push((name, body));
        }
    }

    let mut out = String::new();
    out.push_str("# 由 biliyt-cli 运行时自动合并生成（请勿手动编辑）\n");
    out.push_str(&format!(
        "# 来源: mpv-common.conf + {platform_label}（全局项在前，平台同名项覆盖 common，profile 段在后）\n"
    ));
    if !overridden_keys.is_empty() {
        out.push_str(&format!(
            "# 平台覆盖的同名全局项: {}\n",
            overridden_keys.join(", ")
        ));
    }
    out.push('\n');

    for (_, line) in &globals {
        out.push_str(line);
        out.push('\n');
    }

    if !profiles.is_empty() {
        out.push('\n');
        out.push_str(
            "# ==============================================================================\n",
        );
        out.push_str("# 以下为合并后的条件 profile 段 —— 全局选项不得写在以下任何段头之后\n");
        out.push_str(
            "# ==============================================================================\n",
        );
        for (name, body) in &profiles {
            out.push('\n');
            out.push_str(&format!("[{name}]\n"));
            for line in body {
                out.push_str(line);
                out.push('\n');
            }
        }
    }

    let post_violations = check_mpv_conf_profile_ordering(&out);
    if !post_violations.is_empty() {
        return Err(format!(
            "合并后的 mpv.conf 未通过红线 10 自检: {post_violations:?}"
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedConfigDir {
    pub dir: PathBuf,
    pub used_existing_mpv_conf: bool,
    pub merged_from: Option<(PathBuf, PathBuf)>,
}

fn default_runtime_config_root(source_dir: &Path) -> PathBuf {
    if let Some(explicit) = env::var_os("BILIYT_RUNTIME_CONFIG_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(explicit);
    }
    let mut hasher = DefaultHasher::new();
    let canon = fs::canonicalize(source_dir).unwrap_or_else(|_| source_dir.to_path_buf());
    canon.hash(&mut hasher);
    platform_mpv_conf_name().hash(&mut hasher);
    let tag = format!("mpv-config-{:016x}", hasher.finish());

    #[cfg(windows)]
    {
        if let Some(local) = env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
            return PathBuf::from(local)
                .join("BiliYTPlayer")
                .join("runtime")
                .join(tag);
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = env::var_os("XDG_CACHE_HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(xdg).join("biliyt-cli").join(tag);
        }
        if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(home)
                .join(".cache")
                .join("biliyt-cli")
                .join(tag);
        }
    }
    env::temp_dir().join("biliyt-cli").join(tag)
}

/// 复制配置 `scripts/` 子目录时排除 `bili-ipc.lua`：
/// 该脚本统一由 `--script=` 显式传入（保住 exe 同级优先语义），避免 mpv 从
/// `config-dir/scripts/` 自动加载一遍再被 `--script=` 加载第二遍。
const EXCLUDED_RUNTIME_SCRIPTS: [&str; 1] = ["bili-ipc.lua"];

fn copy_dir_recursive(src: &Path, dst: &Path, exclude_names: &[&str]) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("创建运行时目录失败 ({}): {e}", dst.display()))?;
    for entry in
        fs::read_dir(src).map_err(|e| format!("读取配置子目录失败 ({}): {e}", src.display()))?
    {
        let entry = entry.map_err(|e| format!("枚举目录项失败 ({}): {e}", src.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let ty = entry
            .file_type()
            .map_err(|e| format!("获取文件类型失败 ({}): {e}", src_path.display()))?;
        if ty.is_dir() {
            copy_dir_recursive(&src_path, &dst_path, &[])?;
        } else if ty.is_file() || ty.is_symlink() {
            if exclude_names
                .iter()
                .any(|ex| name_str.eq_ignore_ascii_case(ex))
            {
                continue;
            }
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "复制配置文件失败 ({} -> {}): {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

/// 准备 mpv 实际可用的 `--config-dir`：
/// - 若 `source_dir/mpv.conf` 已存在，直接沿用 `source_dir`（尊重用户配置，不覆盖）。
/// - 否则合并 `source_dir/mpv-common.conf` 与 `source_dir/mpv-<platform>.conf` 到 `runtime_root`
///   （若未指定则按平台缓存目录计算，绝不写回 `source_dir`），并复制 `input.conf` 与 `scripts/`。
pub fn prepare_runtime_config_dir(
    source_dir: &Path,
    platform_conf_name: &str,
    runtime_root_override: Option<&Path>,
) -> Result<PreparedConfigDir, String> {
    let existing = source_dir.join("mpv.conf");
    if existing.is_file() {
        return Ok(PreparedConfigDir {
            dir: source_dir.to_path_buf(),
            used_existing_mpv_conf: true,
            merged_from: None,
        });
    }

    let common_path = source_dir.join("mpv-common.conf");
    let platform_path = source_dir.join(platform_conf_name);
    if !common_path.is_file() {
        return Err(format!(
            "配置目录既无 mpv.conf 也无 mpv-common.conf: {}",
            source_dir.display()
        ));
    }
    if !platform_path.is_file() {
        return Err(format!(
            "缺失平台配置 {}: {}",
            platform_conf_name,
            platform_path.display()
        ));
    }

    let common_text = fs::read_to_string(&common_path)
        .map_err(|e| format!("读取 {} 失败: {e}", common_path.display()))?;
    let platform_text = fs::read_to_string(&platform_path)
        .map_err(|e| format!("读取 {} 失败: {e}", platform_path.display()))?;

    let merged = merge_mpv_configs(&common_text, &platform_text, platform_conf_name)?;

    let runtime_dir = runtime_root_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_runtime_config_root(source_dir));
    fs::create_dir_all(&runtime_dir)
        .map_err(|e| format!("创建运行时配置目录失败 ({}): {e}", runtime_dir.display()))?;

    let mpv_conf_dst = runtime_dir.join("mpv.conf");
    let tmp_dst = runtime_dir.join("mpv.conf.tmp");
    fs::write(&tmp_dst, merged.as_bytes())
        .map_err(|e| format!("写入 {} 失败: {e}", tmp_dst.display()))?;
    fs::rename(&tmp_dst, &mpv_conf_dst)
        .map_err(|e| format!("提交 {} 失败: {e}", mpv_conf_dst.display()))?;

    let input_src = source_dir.join("input.conf");
    if input_src.is_file() {
        let input_dst = runtime_dir.join("input.conf");
        fs::copy(&input_src, &input_dst).map_err(|e| {
            format!(
                "复制 input.conf 失败 ({} -> {}): {e}",
                input_src.display(),
                input_dst.display()
            )
        })?;
    }

    let scripts_src = source_dir.join("scripts");
    if scripts_src.is_dir() {
        let scripts_dst = runtime_dir.join("scripts");
        copy_dir_recursive(&scripts_src, &scripts_dst, &EXCLUDED_RUNTIME_SCRIPTS)?;
    }

    Ok(PreparedConfigDir {
        dir: runtime_dir,
        used_existing_mpv_conf: false,
        merged_from: Some((common_path, platform_path)),
    })
}
