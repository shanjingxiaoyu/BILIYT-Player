//! Windows 用户级 `biliyt://` 自定义协议注册与注销（实现 [`ProtocolRegistrar`]）。
//!
//! - 写入 `HKCU\Software\Classes\biliyt`（免管理员权限），键值与 legacy 完全一致；
//! - 支持程序搬家自愈：已指向当前 exe（大小写不敏感）返 `AlreadyCurrent` 且不写入；
//!   指向别处或未注册则覆写并返 `Registered`；
//! - `force == false` 语义：Rust 版无 Python `sys.frozen` 概念，本后端约定
//!   「可执行路径含 `target\debug` 或 `target\release` 段且 `force == false` 时跳过并返回 `Skipped`」
//!   （GUI 日后如需其他打包标识可直接传 `force = true` 覆盖）。

use std::path::{Component, Path, PathBuf};

use crate::traits::{PlatformError, PlatformResult, ProtocolRegistrar, ProtocolRegistrationStatus};
use crate::win::ffi::{
    reg_create_key, reg_delete_key, reg_open_key, reg_query_string, reg_set_sz,
    strip_verbatim_drive_prefix, HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_READ, KEY_SET_VALUE,
};

/// 默认用户级自定义协议注册表根子键（HKCU 下）。
pub const DEFAULT_PROTOCOL_SUBKEY: &str = r"Software\Classes\biliyt";
const PROTOCOL_DESCRIPTION: &str = "URL:BiliYTPlayer Protocol";

/// Windows 自定义协议注册器（支持注入唯一测试子键，绝不触碰真实 `biliyt` 键）。
#[derive(Debug, Clone)]
pub struct WindowsProtocolRegistrar {
    base_subkey: String,
}

impl WindowsProtocolRegistrar {
    /// 构造默认注册器（操作 `HKCU\Software\Classes\biliyt`）。
    pub fn new() -> Self {
        Self {
            base_subkey: DEFAULT_PROTOCOL_SUBKEY.to_string(),
        }
    }

    /// 使用自定义 HKCU 子键构造（专供气密测试使用）。
    pub fn with_base_subkey(base_subkey: impl Into<String>) -> Self {
        Self {
            base_subkey: base_subkey.into(),
        }
    }

    pub fn base_subkey(&self) -> &str {
        &self.base_subkey
    }

    fn command_subkey(&self) -> String {
        format!(r"{}\shell\open\command", self.base_subkey)
    }
}

impl Default for WindowsProtocolRegistrar {
    fn default() -> Self {
        Self::new()
    }
}

/// 判定可执行路径是否位于 Cargo 构建目录（路径包含连续的 `target\debug` 或 `target\release` 段，大小写不敏感）。
pub fn is_cargo_target_exe(path: &Path) -> bool {
    let mut prev_is_target = false;
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            let s = seg.to_string_lossy();
            if prev_is_target
                && (s.eq_ignore_ascii_case("debug") || s.eq_ignore_ascii_case("release"))
            {
                return true;
            }
            prev_is_target = s.eq_ignore_ascii_case("target");
        } else {
            prev_is_target = false;
        }
    }
    false
}

/// 解析待写入注册表的可执行路径：文件存在时规范化并去除 `\\?\` 扩展前缀，否则保留调用方给定路径。
fn resolve_target_exe(exe_path: &Path) -> PathBuf {
    match std::fs::canonicalize(exe_path) {
        Ok(canon) => strip_verbatim_drive_prefix(&canon),
        Err(_) => strip_verbatim_drive_prefix(exe_path),
    }
}

impl ProtocolRegistrar for WindowsProtocolRegistrar {
    fn ensure_registered(
        &self,
        exe_path: &Path,
        force: bool,
    ) -> PlatformResult<ProtocolRegistrationStatus> {
        if !exe_path.is_absolute() {
            return Err(PlatformError::InvalidData(format!(
                "协议注册目标可执行路径必须为绝对路径: {}",
                exe_path.display()
            )));
        }

        let target = resolve_target_exe(exe_path);

        if !force && (is_cargo_target_exe(exe_path) || is_cargo_target_exe(&target)) {
            return Ok(ProtocolRegistrationStatus::Skipped {
                reason: "检测到 Cargo target 开发构建路径且未指定 force，已跳过协议注册"
                    .to_string(),
            });
        }

        let want_cmd = format!("\"{}\" \"%1\"", target.display());
        let cmd_subkey = self.command_subkey();

        // 已指向当前 exe（大小写不敏感比对）且根键 `URL Protocol` 值完整时才返 AlreadyCurrent；
        // 若 `URL Protocol` 缺失则走覆写自愈。
        let has_url_protocol = reg_open_key(HKEY_CURRENT_USER, &self.base_subkey, KEY_READ)
            .ok()
            .flatten()
            .and_then(|base_key| reg_query_string(&base_key, "URL Protocol").ok().flatten())
            .is_some();

        if has_url_protocol {
            if let Ok(Some(cmd_key)) = reg_open_key(HKEY_CURRENT_USER, &cmd_subkey, KEY_READ) {
                if let Ok(Some(current_cmd)) = reg_query_string(&cmd_key, "") {
                    if current_cmd.trim().to_lowercase() == want_cmd.to_lowercase() {
                        return Ok(ProtocolRegistrationStatus::AlreadyCurrent);
                    }
                }
            }
        }

        let base_key = reg_create_key(
            HKEY_CURRENT_USER,
            &self.base_subkey,
            KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
        )
        .map_err(PlatformError::Io)?;
        reg_set_sz(&base_key, "", PROTOCOL_DESCRIPTION).map_err(PlatformError::Io)?;
        reg_set_sz(&base_key, "URL Protocol", "").map_err(PlatformError::Io)?;

        let cmd_key = reg_create_key(
            HKEY_CURRENT_USER,
            &cmd_subkey,
            KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
        )
        .map_err(PlatformError::Io)?;
        reg_set_sz(&cmd_key, "", &want_cmd).map_err(PlatformError::Io)?;

        Ok(ProtocolRegistrationStatus::Registered { target_exe: target })
    }

    fn unregister(&self) -> PlatformResult<bool> {
        let subkeys = [
            format!(r"{}\shell\open\command", self.base_subkey),
            format!(r"{}\shell\open", self.base_subkey),
            format!(r"{}\shell", self.base_subkey),
            self.base_subkey.clone(),
        ];

        let mut removed = false;
        for sub in &subkeys {
            if reg_delete_key(HKEY_CURRENT_USER, sub).map_err(PlatformError::Io)? {
                removed = true;
            }
        }
        Ok(removed)
    }
}
