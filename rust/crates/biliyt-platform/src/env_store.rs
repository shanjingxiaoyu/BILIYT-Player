//! 通用 `.env` 凭据存储与路径解析（实现 [`CredentialStore`]）。
//!
//! 语义与 `biliyt-cli` 现版逐项对齐：
//! - 解析容忍 UTF-8 BOM、空行、`#` 注释、`export ` 前缀与成对单/双引号；
//! - 文件缺失返回空 [`Sessdata`] 而非错误；
//! - 写入走同目录临时文件 + `sync_all` + `rename` 原子替换；
//! - Unix 下以 `0600` 创建临时文件，并在临时文件已存在时显式收紧权限为 `0600`（失败如实报错，绝不吞错）；
//! - 平台默认配置目录由 T10（Windows）/ T13（Linux）计算后传入，本模块不做 OS 分支猜测。

use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use crate::traits::{CredentialStore, PlatformError, PlatformResult, Sessdata};

/// 默认环境变量名：覆盖 `.env` 路径。
pub const ENV_PATH_VAR: &str = "BILIYT_ENV_PATH";
/// 默认环境变量名：覆盖 mpv IPC 端点路径。
pub const IPC_PATH_VAR: &str = "BILIYT_IPC_PATH";

/// 解析 `.env` 文件路径（纯函数，环境变量值由调用方注入便于测试）。
///
/// 优先级：`explicit` > `env_override`（通常为 `BILIYT_ENV_PATH`）> `platform_config_dir/.env` > `.env`。
pub fn resolve_env_path(
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    platform_config_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        return p.to_path_buf();
    }
    if let Some(p) = env_override.filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(dir) = platform_config_dir.filter(|p| !p.as_os_str().is_empty()) {
        return dir.join(".env");
    }
    PathBuf::from(".env")
}

/// 解析 `.env` 文件路径（自动读取进程环境变量 `BILIYT_ENV_PATH`）。
pub fn resolve_env_path_from_env(
    explicit: Option<&Path>,
    platform_config_dir: Option<&Path>,
) -> PathBuf {
    let env_override = env::var_os(ENV_PATH_VAR);
    resolve_env_path(explicit, env_override.as_deref(), platform_config_dir)
}

/// 解析 mpv IPC 端点路径（纯函数，优先级：`explicit` > `env_override` > `platform_default`）。
///
/// T10 传入 `biliyt_core::mpv::IPC_PIPE`，T13 传入运行时目录下的 socket 路径。
pub fn resolve_ipc_path(
    explicit: Option<&str>,
    env_override: Option<&str>,
    platform_default: &str,
) -> String {
    if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    if let Some(s) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    platform_default.to_string()
}

/// 解析 mpv IPC 端点路径（自动读取进程环境变量 `BILIYT_IPC_PATH`）。
pub fn resolve_ipc_path_from_env(explicit: Option<&str>, platform_default: &str) -> String {
    let env_override = env::var(IPC_PATH_VAR).ok();
    resolve_ipc_path(explicit, env_override.as_deref(), platform_default)
}

/// 计算 `.env` 原子写入使用的同目录临时文件路径。
pub fn temp_env_path(path: &Path) -> PathBuf {
    path.with_extension("env.tmp")
}

/// 从 `.env` 文本内容中解析 `SESSDATA`（支持 BOM、注释、空行、`export `、成对单/双引号）。
pub fn parse_sessdata_from_dotenv(content: &str) -> Sessdata {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed
            .strip_prefix("export ")
            .map(str::trim)
            .unwrap_or(trimmed);
        let Some((k, v)) = body.split_once('=') else {
            continue;
        };
        if k.trim() == "SESSDATA" {
            let val = v.trim();
            let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
                || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
            {
                &val[1..val.len() - 1]
            } else {
                val
            };
            return Sessdata::new(unquoted);
        }
    }
    Sessdata::empty()
}

/// 从指定 `.env` 路径读取 `SESSDATA`；文件缺失返回空 [`Sessdata`]，不视为错误。
pub fn load_sessdata_from_path(path: &Path) -> PlatformResult<Sessdata> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(parse_sessdata_from_dotenv(&content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Sessdata::empty()),
        Err(err) => Err(err.into()),
    }
}

/// 将 `SESSDATA` 原子写入指定 `.env` 路径。
///
/// 写入前先校验值不含换行、回车或其他控制字符（防止 `.env` 行注入），违规直接返回
/// [`PlatformError::InvalidData`] 而不触碰文件系统。
/// Unix 下以 `0600` 创建临时文件；若临时文件已预先存在，`OpenOptions::mode` 不会修改旧权限，
/// 因此显式调用 `set_permissions(0o600)` 并在失败时立即返回错误（严禁吞错）。
pub fn save_sessdata_to_path(path: &Path, sessdata: &Sessdata) -> PlatformResult<()> {
    let raw = sessdata.expose();
    if raw.chars().any(char::is_control) {
        return Err(PlatformError::InvalidData(
            "SESSDATA 含有换行、回车或其他控制字符，拒绝写入 .env".to_string(),
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let body = format!(
        "# B 站登录态 Cookie — 扫码登录自动保存，请勿分享。\nSESSDATA={}\n",
        raw.trim()
    );
    let tmp_path = temp_env_path(path);

    #[cfg(unix)]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        // 若临时文件事先存在且权限更宽，mode() 不会收紧旧权限，必须显式 set_permissions 且不吞错
        let mut perms = file.metadata()?.permissions();
        perms.set_mode(0o600);
        file.set_permissions(perms)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }

    #[cfg(not(unix))]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// 跨平台通用的 `.env` 凭据存储实现。
///
/// T10 / T13 只需把平台配置目录传入 [`DotEnvCredentialStore::from_config_dir`] 即可直接复用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotEnvCredentialStore {
    path: PathBuf,
}

impl DotEnvCredentialStore {
    /// 使用确定的 `.env` 文件路径构造存储实例。
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 按显式路径 / `BILIYT_ENV_PATH` / 平台配置目录规则解析路径并构造存储实例。
    pub fn from_config_dir(explicit: Option<&Path>, platform_config_dir: Option<&Path>) -> Self {
        Self {
            path: resolve_env_path_from_env(explicit, platform_config_dir),
        }
    }

    /// 返回当前绑定的 `.env` 路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl CredentialStore for DotEnvCredentialStore {
    fn load_sessdata(&self) -> PlatformResult<Sessdata> {
        load_sessdata_from_path(&self.path)
    }

    fn save_sessdata(&self, sessdata: &Sessdata) -> PlatformResult<()> {
        save_sessdata_to_path(&self.path, sessdata)
    }
}
