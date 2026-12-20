//! 配置文件红线检查器（红线 10：全局选项在首个 `[profile]` 前；红线 14：input.conf 禁绑接管键）。

/// 允许出现在 `[profile]` 段头之后的选项键（元属性 + 本仓库条件 profile 实际覆盖项）。
/// 其他任何选项出现在首个 `[profile]` 段头之后一律判为红线 10 违规。
const PROFILE_SCOPED_KEYS: [&str; 6] = [
    "profile-cond",
    "profile-restore",
    "profile-desc",
    "tone-mapping",
    "audio-exclusive",
    "audio-spdif",
];

/// 由 `scripts/click-handler.lua` 接管的按键，禁止出现在 `input.conf` 有效绑定中（红线 14）。
const FORBIDDEN_INPUT_KEYS: [&str; 3] = ["RIGHT", "MBTN_LEFT", "MBTN_LEFT_DBL"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigViolation {
    pub line_no: usize,
    pub message: String,
}

/// 检查单份 `mpv-*.conf`：所有全局选项必须出现在第一个 `[profile]` 段头之前。
pub fn check_mpv_conf_profile_ordering(content: &str) -> Vec<ConfigViolation> {
    let mut violations = Vec::new();
    let mut current_profile: Option<String> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if let Some(end) = line.find(']') {
                let name = line[1..end].trim();
                let trailing = line[end + 1..].trim();
                if name.is_empty() {
                    violations.push(ConfigViolation {
                        line_no,
                        message: "空的 profile 段头 []".into(),
                    });
                } else if !trailing.is_empty() && !trailing.starts_with('#') {
                    violations.push(ConfigViolation {
                        line_no,
                        message: format!("profile 段头 [{name}] 后存在多余内容: {trailing}"),
                    });
                } else {
                    current_profile = Some(name.to_string());
                }
            } else {
                violations.push(ConfigViolation {
                    line_no,
                    message: format!("未闭合的 profile 段头: {line}"),
                });
            }
            continue;
        }

        if let Some((raw_key, _)) = line.split_once('=') {
            let key = raw_key.trim().to_ascii_lowercase();
            if key.is_empty() {
                violations.push(ConfigViolation {
                    line_no,
                    message: format!("无效选项行: {line}"),
                });
                continue;
            }
            if let Some(prof) = &current_profile {
                if !PROFILE_SCOPED_KEYS.contains(&key.as_str()) {
                    violations.push(ConfigViolation {
                        line_no,
                        message: format!(
                            "红线 10 违规：选项 `{key}` 写在 profile [{prof}] 段头之后，将被吞进该 profile"
                        ),
                    });
                }
            }
        } else if current_profile.is_some() {
            let key = line
                .split_whitespace()
                .next()
                .unwrap_or(line)
                .to_ascii_lowercase();
            if !PROFILE_SCOPED_KEYS.contains(&key.as_str()) {
                violations.push(ConfigViolation {
                    line_no,
                    message: format!(
                        "红线 10 违规：无值选项 `{key}` 写在 profile 段头之后"
                    ),
                });
            }
        }
    }

    violations
}

/// 检查 `input.conf`：不得绑定 `RIGHT` / `MBTN_LEFT` / `MBTN_LEFT_DBL`。
pub fn check_input_conf_forbidden_bindings(content: &str) -> Vec<ConfigViolation> {
    let mut violations = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(key) = line.split_whitespace().next() else {
            continue;
        };
        if FORBIDDEN_INPUT_KEYS
            .iter()
            .any(|bad| key.eq_ignore_ascii_case(bad))
        {
            violations.push(ConfigViolation {
                line_no,
                message: format!(
                    "红线 14 违规：input.conf 绑定了由 click-handler.lua 接管的键 `{key}`"
                ),
            });
        }
    }
    violations
}
