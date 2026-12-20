//! 本地开发日志开关与轮转（对照 `legacy/app_log.py` 与红线 22）。
//!
//! 规则：
//! - Debug 构建（`cfg(debug_assertions)`）或 `BILIYTPLAYER_LOG=1` 时启用落盘；
//! - Release 构建默认完全静默，不创建任何日志文件，且 `mpv_log_file` 返回 `None`；
//! - 单文件超过 2MB 轮转为 `app-dev.old.log`（保留一份）；
//! - 写入失败一律静默，绝不影响主流程；
//! - 配置目录由调用方传入，本模块不写平台分支。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jiff::Zoned;

/// 强制开启开发日志的环境变量名。
pub const LOG_ENV_VAR: &str = "BILIYTPLAYER_LOG";

/// 主开发日志文件名。
pub const LOG_FILE_NAME: &str = "app-dev.log";

/// 轮转后的旧日志文件名。
pub const OLD_LOG_FILE_NAME: &str = "app-dev.old.log";

/// mpv 开发日志文件名（仅日志开启时传给 `MpvLaunch.log_file`）。
pub const MPV_LOG_FILE_NAME: &str = "mpv.log";

/// 日志轮转阈值（2 MiB）。
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// 判定日志开关是否开启的纯函数。
pub fn is_logging_enabled(is_debug: bool, env_value: Option<&str>) -> bool {
    is_debug || env_value == Some("1")
}

/// 基于当前构建模式与进程环境变量判断日志是否开启。
pub fn enabled() -> bool {
    let env_val = std::env::var(LOG_ENV_VAR).ok();
    is_logging_enabled(cfg!(debug_assertions), env_val.as_deref())
}

/// 计算主开发日志文件路径（不创建目录）。
pub fn log_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(LOG_FILE_NAME)
}

/// 计算轮转后的旧日志文件路径。
pub fn old_log_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(OLD_LOG_FILE_NAME)
}

/// 返回应传给 `MpvLaunch.log_file` 的路径；日志关闭时返回 `None`（红线 22）。
pub fn mpv_log_file_with(
    config_dir: &Path,
    is_debug: bool,
    env_value: Option<&str>,
) -> Option<PathBuf> {
    if is_logging_enabled(is_debug, env_value) {
        Some(config_dir.join(MPV_LOG_FILE_NAME))
    } else {
        None
    }
}

/// 基于当前构建模式与进程环境变量返回 `MpvLaunch.log_file`。
pub fn mpv_log_file(config_dir: &Path) -> Option<PathBuf> {
    let env_val = std::env::var(LOG_ENV_VAR).ok();
    mpv_log_file_with(config_dir, cfg!(debug_assertions), env_val.as_deref())
}

/// 纯函数：将 `jiff::Zoned` 格式化为本地日志时间戳 `YYYY-MM-DD HH:MM:SS`。
pub fn format_log_timestamp(zoned: &Zoned) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        zoned.year(),
        zoned.month(),
        zoned.day(),
        zoned.hour(),
        zoned.minute(),
        zoned.second()
    )
}

/// 获取本地时区当前日志时间戳 `YYYY-MM-DD HH:MM:SS`。
pub fn current_local_log_timestamp() -> String {
    format_log_timestamp(&Zoned::now())
}

/// 线程安全、可廉价克隆、失败静默的开发日志写入器。
#[derive(Clone)]
pub struct DevLogger {
    config_dir: Option<PathBuf>,
    is_debug: bool,
    env_value: Option<String>,
    lock: Arc<Mutex<()>>,
}

impl DevLogger {
    /// 按当前编译模式和环境变量构造日志器。
    pub fn from_env(config_dir: Option<PathBuf>) -> Self {
        Self {
            config_dir,
            is_debug: cfg!(debug_assertions),
            env_value: std::env::var(LOG_ENV_VAR).ok(),
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// 显式指定开关参数构造日志器（供测试控制，无需修改全局环境变量）。
    pub fn with_policy(
        config_dir: Option<PathBuf>,
        is_debug: bool,
        env_value: Option<String>,
    ) -> Self {
        Self {
            config_dir,
            is_debug,
            env_value,
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// 构造完全禁用的空日志器。
    pub fn disabled() -> Self {
        Self::with_policy(None, false, None)
    }

    /// 当前日志器是否启用落盘。
    pub fn is_enabled(&self) -> bool {
        self.config_dir.is_some() && is_logging_enabled(self.is_debug, self.env_value.as_deref())
    }

    /// 返回当前策略下的 `MpvLaunch.log_file`。
    pub fn mpv_log_file(&self) -> Option<PathBuf> {
        let dir = self.config_dir.as_deref()?;
        mpv_log_file_with(dir, self.is_debug, self.env_value.as_deref())
    }

    /// 追加一行带本地时间戳的日志；未开启、未配置目录或任何 I/O 失败均静默忽略。
    pub fn log(&self, tag: &str, msg: &str) {
        self.log_with_timestamp(&current_local_log_timestamp(), tag, msg);
    }

    /// 使用显式时间戳追加一行日志（供单元测试确定性验证格式）。
    pub fn log_with_timestamp(&self, timestamp: &str, tag: &str, msg: &str) {
        if !is_logging_enabled(self.is_debug, self.env_value.as_deref()) {
            return;
        }
        let Some(dir) = self.config_dir.as_deref() else {
            return;
        };
        let _guard = match self.lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = write_line_rotated(dir, timestamp, tag, msg, MAX_LOG_BYTES);
    }
}

fn write_line_rotated(
    dir: &Path,
    timestamp: &str,
    tag: &str,
    msg: &str,
    max_bytes: u64,
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = log_file_path(dir);
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > max_bytes {
            let _ = fs::rename(&path, old_log_file_path(dir));
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    if tag.is_empty() {
        writeln!(file, "{timestamp} {msg}")?;
    } else {
        writeln!(file, "{timestamp} [{tag}] {msg}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "biliyt-devlog-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn logging_switch_covers_all_four_combinations() {
        assert!(is_logging_enabled(true, None));
        assert!(is_logging_enabled(true, Some("1")));
        assert!(is_logging_enabled(true, Some("0")));
        assert!(!is_logging_enabled(false, None));
        assert!(!is_logging_enabled(false, Some("0")));
        assert!(is_logging_enabled(false, Some("1")));
    }

    #[test]
    fn mpv_log_file_is_none_in_release_without_env() {
        let dir = Path::new("/tmp/fake-biliyt-config");
        assert_eq!(mpv_log_file_with(dir, false, None), None);
        assert_eq!(mpv_log_file_with(dir, false, Some("0")), None);
        assert_eq!(
            mpv_log_file_with(dir, false, Some("1")),
            Some(dir.join(MPV_LOG_FILE_NAME))
        );
        assert_eq!(
            mpv_log_file_with(dir, true, None),
            Some(dir.join(MPV_LOG_FILE_NAME))
        );
    }

    #[test]
    fn release_logger_writes_nothing() {
        let dir = unique_temp_dir("release-silent");
        let logger = DevLogger::with_policy(Some(dir.clone()), false, None);
        assert!(!logger.is_enabled());
        assert_eq!(logger.mpv_log_file(), None);
        logger.log("INFO", "should not be written");
        assert!(!dir.exists());
    }

    #[test]
    fn logger_writes_and_rotates_over_limit() {
        let dir = unique_temp_dir("rotate");
        fs::create_dir_all(&dir).unwrap();
        let path = log_file_path(&dir);
        // 先写入刚好超过 2MB 的内容触发轮转
        let big = vec![b'a'; (MAX_LOG_BYTES as usize) + 16];
        fs::write(&path, big).unwrap();

        let logger = DevLogger::with_policy(Some(dir.clone()), false, Some("1".to_string()));
        logger.log_with_timestamp("2026-01-01 08:05:09", "TEST", "after-rotate");

        assert!(old_log_file_path(&dir).exists());
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current, "2026-01-01 08:05:09 [TEST] after-rotate\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_log_timestamp_uses_zoned_local_offset() {
        use jiff::tz::{Offset, TimeZone};
        use jiff::Timestamp;

        // 2026-01-01 00:05:09 UTC == 2026-01-01 08:05:09 +08:00
        let ts = Timestamp::from_second(1_767_225_909).unwrap();
        let shanghai = TimeZone::fixed(Offset::from_seconds(8 * 3600).unwrap());
        let zoned = ts.to_zoned(shanghai);
        assert_eq!(format_log_timestamp(&zoned), "2026-01-01 08:05:09");
    }
}
