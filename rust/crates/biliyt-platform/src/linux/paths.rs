//! Linux XDG 路径解析（可注入环境变量读取函数，便于隔离测试）。
//!
//! 遵循 XDG Base Directory 规范：相对路径会被忽略并回退到默认值。
//! 运行时目录兜底 `/tmp/biliytplayer-<uid>`，创建时设为 `0700`。

use std::env;
use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::env_store::{resolve_env_path, resolve_ipc_path, ENV_PATH_VAR, IPC_PATH_VAR};
use crate::traits::{PlatformError, PlatformResult};

/// 应用在 XDG 配置/数据目录下的子目录名。
pub const APP_DIR_NAME: &str = "BiliYTPlayer";
/// 固定 mpv IPC socket 文件名（不带 PID，确保重启后能 quit 上一代遗留 mpv）。
pub const MPV_IPC_SOCKET_NAME: &str = "bili-mpv-ipc.sock";
/// 单实例监听 socket 文件名。
pub const INSTANCE_SOCKET_NAME: &str = "biliytplayer.sock";
/// 单实例文件锁文件名。
pub const INSTANCE_LOCK_NAME: &str = "biliytplayer.lock";

/// Linux 平台关键目录与端点集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxPaths {
    /// `$XDG_CONFIG_HOME`（若绝对）或 `$HOME/.config`。
    pub xdg_config_home: PathBuf,
    /// `$xdg_config_home/BiliYTPlayer`。
    pub config_dir: PathBuf,
    /// `$XDG_DATA_HOME`（若绝对）或 `$HOME/.local/share`。
    pub data_home: PathBuf,
    /// `$XDG_RUNTIME_DIR`（若绝对）或 `/tmp/biliytplayer-<uid>`。
    pub runtime_dir: PathBuf,
    /// `runtime_dir` 是否使用了 `/tmp/biliytplayer-<uid>` 兜底路径。
    pub runtime_dir_is_fallback: bool,
    /// `$HOME`（若非空）。
    pub home_dir: Option<PathBuf>,
    /// `BILIYT_ENV_PATH` 覆盖值（构造时捕获）。
    env_path_override: Option<OsString>,
    /// `BILIYT_IPC_PATH` 覆盖值（构造时捕获）。
    ipc_path_override: Option<String>,
}

impl LinuxPaths {
    /// 从当前进程真实环境变量构造路径集合。
    pub fn from_env() -> Self {
        Self::with_env(|key| env::var_os(key))
    }

    /// 使用可注入的环境读取函数构造路径集合（便于单元测试隔离 XDG 目录）。
    pub fn with_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let home_dir = get_env("HOME").filter(|s| !s.is_empty()).map(PathBuf::from);

        let xdg_config_home = absolute_env_path(&get_env, "XDG_CONFIG_HOME").unwrap_or_else(|| {
            home_dir
                .as_deref()
                .map(|h| h.join(".config"))
                .unwrap_or_else(|| PathBuf::from(".config"))
        });

        let config_dir = xdg_config_home.join(APP_DIR_NAME);

        let data_home = absolute_env_path(&get_env, "XDG_DATA_HOME").unwrap_or_else(|| {
            home_dir
                .as_deref()
                .map(|h| h.join(".local").join("share"))
                .unwrap_or_else(|| PathBuf::from(".local").join("share"))
        });

        let (runtime_dir, runtime_dir_is_fallback) =
            match absolute_env_path(&get_env, "XDG_RUNTIME_DIR") {
                Some(dir) => (dir, false),
                None => {
                    let uid = unsafe { libc::getuid() };
                    (PathBuf::from(format!("/tmp/biliytplayer-{uid}")), true)
                }
            };

        let env_path_override = get_env(ENV_PATH_VAR).filter(|s| !s.is_empty());
        let ipc_path_override = get_env(IPC_PATH_VAR)
            .and_then(|s| s.into_string().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            xdg_config_home,
            config_dir,
            data_home,
            runtime_dir,
            runtime_dir_is_fallback,
            home_dir,
            env_path_override,
            ipc_path_override,
        }
    }

    /// 固定 mpv IPC socket 路径（不带 PID）。
    pub fn mpv_ipc_socket(&self) -> PathBuf {
        self.runtime_dir.join(MPV_IPC_SOCKET_NAME)
    }

    /// 解析生效的 mpv IPC 端点（优先级：`explicit` > `BILIYT_IPC_PATH` > `$runtime_dir/bili-mpv-ipc.sock`）。
    pub fn resolve_mpv_ipc_endpoint(&self, explicit: Option<&str>) -> String {
        let default = self.mpv_ipc_socket().to_string_lossy().into_owned();
        resolve_ipc_path(explicit, self.ipc_path_override.as_deref(), &default)
    }

    /// 解析生效的 `.env` 路径（优先级：`explicit` > `BILIYT_ENV_PATH` > `$config_dir/.env`）。
    pub fn resolve_env_path(&self, explicit: Option<&Path>) -> PathBuf {
        resolve_env_path(
            explicit,
            self.env_path_override.as_deref(),
            Some(&self.config_dir),
        )
    }

    /// 单实例监听 socket 路径。
    pub fn instance_socket(&self) -> PathBuf {
        self.runtime_dir.join(INSTANCE_SOCKET_NAME)
    }

    /// 单实例文件锁路径。
    pub fn instance_lock(&self) -> PathBuf {
        self.runtime_dir.join(INSTANCE_LOCK_NAME)
    }

    /// desktop 文件所在目录：`$XDG_DATA_HOME/applications`。
    pub fn applications_dir(&self) -> PathBuf {
        self.data_home.join("applications")
    }

    /// 协议注册 desktop 文件路径。
    pub fn desktop_file(&self) -> PathBuf {
        self.applications_dir().join("biliytplayer.desktop")
    }

    /// 用户级 `mimeapps.list` 路径：`$XDG_CONFIG_HOME/mimeapps.list`。
    pub fn mimeapps_list(&self) -> PathBuf {
        self.xdg_config_home.join("mimeapps.list")
    }

    /// KDE 代理配置文件路径：`$XDG_CONFIG_HOME/kioslaverc`。
    pub fn kioslaverc(&self) -> PathBuf {
        self.xdg_config_home.join("kioslaverc")
    }

    /// 确保运行时目录存在；使用 `/tmp/biliytplayer-<uid>` 兜底时强制 `0700` 并校验归属防止软链劫持。
    pub fn ensure_runtime_dir(&self) -> PlatformResult<()> {
        match fs::symlink_metadata(&self.runtime_dir) {
            Ok(meta) => {
                if !meta.file_type().is_dir() {
                    return Err(PlatformError::InvalidData(format!(
                        "运行时目录路径不是普通目录: {}",
                        self.runtime_dir.display()
                    )));
                }
                if self.runtime_dir_is_fallback {
                    let current_uid = unsafe { libc::getuid() };
                    if meta.uid() != current_uid {
                        return Err(PlatformError::InvalidData(format!(
                            "运行时兜底目录归属异常 (uid={}, 期望={}): {}",
                            meta.uid(),
                            current_uid,
                            self.runtime_dir.display()
                        )));
                    }
                    let mut perms = meta.permissions();
                    if perms.mode() & 0o777 != 0o700 {
                        perms.set_mode(0o700);
                        fs::set_permissions(&self.runtime_dir, perms)?;
                    }
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.runtime_dir)?;
                let mut perms = fs::metadata(&self.runtime_dir)?.permissions();
                perms.set_mode(0o700);
                fs::set_permissions(&self.runtime_dir, perms)?;
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// 读取 XDG 目录变量：按规范忽略空值与相对路径。
fn absolute_env_path<F>(get_env: &F, key: &str) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    let val = get_env(key)?;
    if val.is_empty() {
        return None;
    }
    let path = PathBuf::from(val);
    path.is_absolute().then_some(path)
}
