//! Linux `biliyt://` 自定义协议注册与注销（实现 [`ProtocolRegistrar`]）。
//!
//! 规则：
//! - 写 `$XDG_DATA_HOME/applications/biliytplayer.desktop`（原子写）并调用
//!   `xdg-mime default biliytplayer.desktop x-scheme-handler/biliyt`；
//! - 开发态跳过：`exe_path` 含 `/target/debug/`、`/target/release/` 或 `/target/` 下的 `deps/`
//!   且 `force == false` 时返回 [`ProtocolRegistrationStatus::Skipped`]，避免调试构建抢占正式安装协议；
//! - 若 desktop 文件已是期望内容且 `xdg-mime query default` 已指向我们，返回 `AlreadyCurrent` 不重复写入；
//! - 指向旧路径时覆盖重写并返回 `Registered`（程序搬家自愈）；
//! - `unregister` 删除 desktop 文件并从 `mimeapps.list` 中仅摘除 `biliytplayer.desktop` 的 `biliyt` 条目，
//!   完整保留其它所有行。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::linux::cmd::{CommandRunner, ProcessCommandRunner};
use crate::linux::paths::LinuxPaths;
use crate::traits::{PlatformError, PlatformResult, ProtocolRegistrar, ProtocolRegistrationStatus};

/// desktop 文件名。
pub const DESKTOP_FILE_NAME: &str = "biliytplayer.desktop";
/// 协议对应的 x-scheme-handler MIME 类型。
pub const SCHEME_MIME: &str = "x-scheme-handler/biliyt";
/// `xdg-mime` 单次命令超时。
pub const DEFAULT_XDG_MIME_TIMEOUT: Duration = Duration::from_secs(5);

/// Linux XDG 协议注册后端。
pub struct LinuxProtocolRegistrar {
    paths: LinuxPaths,
    runner: Arc<dyn CommandRunner>,
    timeout: Duration,
}

impl LinuxProtocolRegistrar {
    /// 使用默认子进程 runner 构造。
    pub fn new(paths: LinuxPaths) -> Self {
        Self::with_runner(paths, Arc::new(ProcessCommandRunner::new()))
    }

    /// 注入自定义 [`CommandRunner`]（便于测试）。
    pub fn with_runner(paths: LinuxPaths, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            paths,
            runner,
            timeout: DEFAULT_XDG_MIME_TIMEOUT,
        }
    }

    /// 覆盖 `xdg-mime` 超时时间。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn xdg_env_overrides(&self) -> Vec<(&'static str, String)> {
        let mut envs = vec![
            (
                "XDG_DATA_HOME",
                self.paths.data_home.to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME",
                self.paths.xdg_config_home.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(home) = &self.paths.home_dir {
            envs.push(("HOME", home.to_string_lossy().into_owned()));
        }
        envs
    }

    fn query_default_handler(&self) -> PlatformResult<Option<String>> {
        let env_owned = self.xdg_env_overrides();
        let env_refs: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = self
            .runner
            .run(
                "xdg-mime",
                &["query", "default", SCHEME_MIME],
                &env_refs,
                self.timeout,
            )
            .map_err(PlatformError::from)?;
        if !out.success() {
            return Ok(None);
        }
        let val = out.stdout_lossy().trim().to_string();
        if val.is_empty() {
            Ok(None)
        } else {
            Ok(Some(val))
        }
    }

    fn set_default_handler(&self) -> PlatformResult<()> {
        let env_owned = self.xdg_env_overrides();
        let env_refs: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = self
            .runner
            .run(
                "xdg-mime",
                &["default", DESKTOP_FILE_NAME, SCHEME_MIME],
                &env_refs,
                self.timeout,
            )
            .map_err(PlatformError::from)?;
        if !out.success() {
            let stderr = out.stderr_lossy();
            let detail = stderr.trim();
            return Err(PlatformError::Other(format!(
                "xdg-mime default 失败 (exit={}): {}",
                out.status.unwrap_or(-1),
                detail
            )));
        }
        Ok(())
    }
}

impl ProtocolRegistrar for LinuxProtocolRegistrar {
    fn ensure_registered(
        &self,
        exe_path: &Path,
        force: bool,
    ) -> PlatformResult<ProtocolRegistrationStatus> {
        if exe_path.as_os_str().is_empty() {
            return Err(PlatformError::InvalidData(
                "可执行文件路径为空，无法注册协议".to_string(),
            ));
        }

        if !force && is_dev_build_path(exe_path) {
            return Ok(ProtocolRegistrationStatus::Skipped {
                reason: format!(
                    "检测到开发态构建路径 ({}) 且未指定 force=true，跳过注册以避免覆盖正式安装",
                    exe_path.display()
                ),
            });
        }

        let desktop_path = self.paths.desktop_file();
        let expected_content = render_desktop_entry(exe_path);
        let existing_matches = fs::read_to_string(&desktop_path)
            .map(|c| c == expected_content)
            .unwrap_or(false);

        if existing_matches {
            if let Ok(Some(handler)) = self.query_default_handler() {
                if handler == DESKTOP_FILE_NAME {
                    return Ok(ProtocolRegistrationStatus::AlreadyCurrent);
                }
            }
        }

        if !existing_matches {
            atomic_write_file(&desktop_path, expected_content.as_bytes())?;
        }

        self.set_default_handler()?;
        Ok(ProtocolRegistrationStatus::Registered {
            target_exe: exe_path.to_path_buf(),
        })
    }

    fn unregister(&self) -> PlatformResult<bool> {
        let mut removed = false;

        let desktop_path = self.paths.desktop_file();
        match fs::remove_file(&desktop_path) {
            Ok(()) => removed = true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        // 清理 $XDG_CONFIG_HOME/mimeapps.list 以及旧规范路径 $XDG_DATA_HOME/applications/mimeapps.list（若存在）
        let candidates = [
            self.paths.mimeapps_list(),
            self.paths.applications_dir().join("mimeapps.list"),
        ];
        for list_path in candidates {
            if strip_biliyt_from_mimeapps_file(&list_path)? {
                removed = true;
            }
        }

        Ok(removed)
    }
}

/// 判断路径是否属于 Cargo 开发态构建目录（`/target/debug/`、`/target/release/` 或 `/target/` 下的 `deps/`）。
pub fn is_dev_build_path(exe_path: &Path) -> bool {
    let raw = exe_path.to_string_lossy().replace('\\', "/");
    if raw.contains("/target/debug/") || raw.contains("/target/release/") {
        return true;
    }
    if let Some((_, after_target)) = raw.split_once("/target/") {
        return after_target.contains("/deps/") || after_target.starts_with("deps/");
    }
    false
}

/// 按 Freedesktop Desktop Entry 规范转义 `Exec` 双引号参数中的特殊字符。
///
/// 规范要求两层规则：
/// 1. 在 `Exec` 的双引号内转义 `"`、`` ` ``、`$`、`\`，并将 `%` 写成 `%%` 防字段码误解；
/// 2. 遵循 desktop 字符串值层转义（反斜杠加倍）。
pub fn escape_desktop_exec_arg(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let mut quoted = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '`' => quoted.push_str("\\`"),
            '$' => quoted.push_str("\\$"),
            '%' => quoted.push_str("%%"),
            other => quoted.push(other),
        }
    }
    quoted.replace('\\', "\\\\")
}

/// 生成 `biliytplayer.desktop` 完整内容。
pub fn render_desktop_entry(exe_path: &Path) -> String {
    let escaped = escape_desktop_exec_arg(exe_path);
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=BiliYTPlayer\n\
Exec=\"{escaped}\" %u\n\
MimeType={SCHEME_MIME};\n\
Terminal=false\n\
Categories=AudioVideo;Player;\n"
    )
}

/// 从 `mimeapps.list` 文本中仅摘除 `x-scheme-handler/biliyt=` 里的 `biliytplayer.desktop`，保留其它所有行。
///
/// 返回 `(新内容, 是否有改动)`。
pub fn strip_biliyt_from_mimeapps(content: &str) -> (String, bool) {
    let had_trailing_newline = content.ends_with('\n');
    let mut out_lines: Vec<String> = Vec::new();
    let mut modified = false;

    for line in content.lines() {
        let Some(rest) = line.strip_prefix(&format!("{SCHEME_MIME}=")) else {
            out_lines.push(line.to_string());
            continue;
        };

        let ends_with_semi = rest.trim_end().ends_with(';');
        let entries: Vec<&str> = rest
            .split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .collect();
        let filtered: Vec<&str> = entries
            .iter()
            .copied()
            .filter(|e| *e != DESKTOP_FILE_NAME)
            .collect();

        if filtered.len() == entries.len() {
            out_lines.push(line.to_string());
            continue;
        }

        modified = true;
        if !filtered.is_empty() {
            let mut rebuilt = format!("{SCHEME_MIME}={}", filtered.join(";"));
            if ends_with_semi {
                rebuilt.push(';');
            }
            out_lines.push(rebuilt);
        }
    }

    let mut result = out_lines.join("\n");
    if had_trailing_newline && !result.is_empty() {
        result.push('\n');
    }
    (result, modified)
}

fn strip_biliyt_from_mimeapps_file(path: &Path) -> PlatformResult<bool> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let (updated, modified) = strip_biliyt_from_mimeapps(&content);
    if !modified {
        return Ok(false);
    }
    atomic_write_file(path, updated.as_bytes())?;
    Ok(true)
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> PlatformResult<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("biliytplayer")
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}
