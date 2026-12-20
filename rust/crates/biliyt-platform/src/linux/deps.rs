//! Linux 依赖检查（实现 [`DepChecker`]）。
//!
//! 发现顺序：
//! - `mpv`：显式路径 → `BILIYT_MPV_PATH` → 可执行同级 `mpv-portable/mpv` → `PATH`
//!   （刻意**不含** `~/.local/bin`，严格对齐 `biliyt-cli::env_store::discover_mpv_executable`，
//!   避免两处都装了 `mpv` 时依赖报告与实际起播指向不同二进制）；
//! - `yt-dlp`：显式路径 → `BILIYT_YTDLP_PATH` → `~/.local/bin/yt-dlp` → `PATH`
//!   （对齐 `biliyt-net::discover_ytdlp_executable`，后者本身认 `~/.local/bin`）。
//!
//! 修复 T08 登记的版本探测 P2 缺陷：
//! - 统一走带超时的 [`CommandRunner`]；
//! - 非零退出码或超时明确判定为 `ok = false` 并附带修复命令；
//! - `mpv` 低于 `0.35`、`yt-dlp` 早于 `2024.01.01` 判定过旧（`ok = false`）；
//! - 退出码为 0 但无法解析版本号时判定 `ok = true` 并在 `detail` 中明说，避免误杀自定义构建。
//! - `.env` 仅检查文件存在性，**绝不读取其内容**。

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::linux::cmd::{CmdError, CommandRunner, ProcessCommandRunner};
use crate::traits::{DepCheckItem, DepCheckRequest, DepChecker, DepsReport, PlatformResult};

/// 版本探测单次命令超时。
pub const DEFAULT_VERSION_TIMEOUT: Duration = Duration::from_secs(3);
/// `mpv` 最低推荐版本 `(major, minor)`。
pub const MIN_MPV_VERSION: (u32, u32) = (0, 35);
/// `yt-dlp` 最低推荐日期版本 `(year, month, day)`。
pub const MIN_YTDLP_DATE: (u32, u32, u32) = (2024, 1, 1);

const JS_RUNTIME_NAMES: [&str; 4] = ["deno", "node", "bun", "qjs"];

const MPV_INSTALL_HINT: &str = "sudo apt update && sudo apt install mpv";
const MPV_UPGRADE_HINT: &str = "sudo apt update && sudo apt install --only-upgrade mpv（若 Ubuntu 源版本仍低于 0.35，可使用官方 PPA 或 Flatpak 安装新版 mpv）";
const YTDLP_INSTALL_HINT: &str = "mkdir -p ~/.local/bin && curl -L https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o ~/.local/bin/yt-dlp && chmod +x ~/.local/bin/yt-dlp（或 sudo apt install yt-dlp）";
const YTDLP_UPGRADE_HINT: &str = "yt-dlp -U（或重新下载最新 release 至 ~/.local/bin/yt-dlp）";
const JS_RUNTIME_HINT: &str =
    "建议安装 deno 或 nodejs（例如 sudo apt install nodejs），以获得完整的 YouTube 格式解析";

type EnvReader = Arc<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

/// Linux 系统依赖检查后端。
pub struct LinuxDepChecker {
    runner: Arc<dyn CommandRunner>,
    get_env: EnvReader,
    home_dir: Option<PathBuf>,
    exe_dir: Option<PathBuf>,
    version_timeout: Duration,
}

impl LinuxDepChecker {
    /// 使用真实进程 runner 与当前进程环境变量构造。
    pub fn from_env(home_dir: Option<PathBuf>) -> Self {
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        Self {
            runner: Arc::new(ProcessCommandRunner::new()),
            get_env: Arc::new(|key| env::var_os(key)),
            home_dir,
            exe_dir,
            version_timeout: DEFAULT_VERSION_TIMEOUT,
        }
    }

    /// 注入自定义 runner、环境变量读取器与超时（便于单元测试隔离，默认 `exe_dir = None`）。
    pub fn with_deps(
        runner: Arc<dyn CommandRunner>,
        get_env: impl Fn(&str) -> Option<OsString> + Send + Sync + 'static,
        home_dir: Option<PathBuf>,
        version_timeout: Duration,
    ) -> Self {
        Self {
            runner,
            get_env: Arc::new(get_env),
            home_dir,
            exe_dir: None,
            version_timeout,
        }
    }

    /// 注入当前可执行文件所在目录（用于测试 `mpv-portable/mpv` 发现优先级）。
    pub fn with_exe_dir(mut self, exe_dir: Option<PathBuf>) -> Self {
        self.exe_dir = exe_dir;
        self
    }

    /// 查找 `mpv` 可执行文件：严格对齐 `biliyt-cli::env_store::discover_mpv_executable`
    /// （显式路径 → `BILIYT_MPV_PATH` → `exe 同级 mpv-portable/mpv` → `PATH`），
    /// 不查 `~/.local/bin`，确保依赖检查结果与实际播放使用的 `mpv` 一致。
    fn discover_mpv(&self, explicit: Option<&Path>) -> Option<PathBuf> {
        if let Some(p) = explicit {
            return p.is_file().then(|| p.to_path_buf());
        }
        if let Some(val) = (self.get_env)("BILIYT_MPV_PATH").filter(|s| !s.is_empty()) {
            let p = PathBuf::from(val);
            return p.is_file().then_some(p);
        }
        if let Some(dir) = &self.exe_dir {
            let portable = dir.join("mpv-portable").join("mpv");
            if portable.is_file() {
                return Some(portable);
            }
        }
        if let Some(path_var) = (self.get_env)("PATH") {
            for dir in env::split_paths(&path_var) {
                let cand = dir.join("mpv");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }

    /// 查找 `yt-dlp` 可执行文件：保留 `~/.local/bin/yt-dlp` 档位以对齐 `biliyt-net` 发现逻辑。
    fn discover_ytdlp(&self, explicit: Option<&Path>) -> Option<PathBuf> {
        if let Some(p) = explicit {
            return p.is_file().then(|| p.to_path_buf());
        }
        if let Some(val) = (self.get_env)("BILIYT_YTDLP_PATH").filter(|s| !s.is_empty()) {
            let p = PathBuf::from(val);
            return p.is_file().then_some(p);
        }
        if let Some(home) = &self.home_dir {
            let local_bin = home.join(".local").join("bin").join("yt-dlp");
            if local_bin.is_file() {
                return Some(local_bin);
            }
        }
        if let Some(path_var) = (self.get_env)("PATH") {
            for dir in env::split_paths(&path_var) {
                let cand = dir.join("yt-dlp");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }

    fn discover_js_runtime(&self, ytdlp_dir: Option<&Path>) -> Option<(String, PathBuf)> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(d) = ytdlp_dir.filter(|p| !p.as_os_str().is_empty()) {
            dirs.push(d.to_path_buf());
        }
        if let Some(home) = &self.home_dir {
            dirs.push(home.join(".local").join("bin"));
        }
        if let Some(path_var) = (self.get_env)("PATH") {
            dirs.extend(env::split_paths(&path_var));
        }
        for dir in &dirs {
            for name in JS_RUNTIME_NAMES {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some((name.to_string(), cand));
                }
            }
        }
        None
    }

    fn check_mpv(&self, explicit: Option<&Path>) -> DepCheckItem {
        let Some(path) = self.discover_mpv(explicit) else {
            let detail = match explicit {
                Some(p) => format!("未找到指定 mpv: {}", p.display()),
                None => {
                    "未找到 mpv 可执行文件（检查 BILIYT_MPV_PATH、exe 同级 mpv-portable/ 或 PATH）"
                        .to_string()
                }
            };
            return DepCheckItem {
                id: "mpv".to_string(),
                label: "mpv".to_string(),
                ok: false,
                detail,
                required: true,
                remediation: Some(MPV_INSTALL_HINT.to_string()),
            };
        };

        let prog = path.to_string_lossy();
        match self
            .runner
            .run_simple(&prog, &["--version"], self.version_timeout)
        {
            Ok(out) if out.success() => {
                let stdout = out.stdout_lossy();
                let first_line = first_nonempty_line(&stdout, &out.stderr_lossy());
                match parse_mpv_version(&stdout) {
                    Some((maj, min)) if (maj, min) < MIN_MPV_VERSION => DepCheckItem {
                        id: "mpv".to_string(),
                        label: "mpv".to_string(),
                        ok: false,
                        detail: format!(
                            "{} | {first_line}（版本 {maj}.{min} 低于最低要求 {}.{}）",
                            path.display(),
                            MIN_MPV_VERSION.0,
                            MIN_MPV_VERSION.1
                        ),
                        required: true,
                        remediation: Some(MPV_UPGRADE_HINT.to_string()),
                    },
                    Some(_) => DepCheckItem {
                        id: "mpv".to_string(),
                        label: "mpv".to_string(),
                        ok: true,
                        detail: format!("{} | {first_line}", path.display()),
                        required: true,
                        remediation: None,
                    },
                    None => DepCheckItem {
                        id: "mpv".to_string(),
                        label: "mpv".to_string(),
                        ok: true,
                        detail: format!(
                            "{} | {first_line}（未解析出版本号，按可用处理）",
                            path.display()
                        ),
                        required: true,
                        remediation: None,
                    },
                }
            }
            Ok(out) => {
                let first_line = first_nonempty_line(&out.stdout_lossy(), &out.stderr_lossy());
                DepCheckItem {
                    id: "mpv".to_string(),
                    label: "mpv".to_string(),
                    ok: false,
                    detail: format!(
                        "{} | 版本探测退出码非零 ({}): {first_line}",
                        path.display(),
                        out.status.unwrap_or(-1)
                    ),
                    required: true,
                    remediation: Some(MPV_INSTALL_HINT.to_string()),
                }
            }
            Err(CmdError::Timeout { timeout, .. }) => DepCheckItem {
                id: "mpv".to_string(),
                label: "mpv".to_string(),
                ok: false,
                detail: format!(
                    "{} | 版本探测超时 ({}ms)",
                    path.display(),
                    timeout.as_millis()
                ),
                required: true,
                remediation: Some(MPV_UPGRADE_HINT.to_string()),
            },
            Err(err) => DepCheckItem {
                id: "mpv".to_string(),
                label: "mpv".to_string(),
                ok: false,
                detail: format!("{} | 版本探测失败: {err}", path.display()),
                required: true,
                remediation: Some(MPV_INSTALL_HINT.to_string()),
            },
        }
    }

    fn check_ytdlp(&self, explicit: Option<&Path>) -> (Option<PathBuf>, DepCheckItem) {
        let Some(path) = self.discover_ytdlp(explicit) else {
            let detail = match explicit {
                Some(p) => format!("未找到指定 yt-dlp: {}", p.display()),
                None => "未找到 yt-dlp 可执行文件（检查 BILIYT_YTDLP_PATH、~/.local/bin/yt-dlp 或 PATH）"
                    .to_string(),
            };
            return (
                None,
                DepCheckItem {
                    id: "yt-dlp".to_string(),
                    label: "yt-dlp".to_string(),
                    ok: false,
                    detail,
                    required: true,
                    remediation: Some(YTDLP_INSTALL_HINT.to_string()),
                },
            );
        };

        let prog = path.to_string_lossy();
        let item = match self
            .runner
            .run_simple(&prog, &["--version"], self.version_timeout)
        {
            Ok(out) if out.success() => {
                let stdout = out.stdout_lossy();
                let first_line = first_nonempty_line(&stdout, &out.stderr_lossy());
                match parse_ytdlp_date_version(&stdout) {
                    Some((y, m, d)) if (y, m, d) < MIN_YTDLP_DATE => DepCheckItem {
                        id: "yt-dlp".to_string(),
                        label: "yt-dlp".to_string(),
                        ok: false,
                        detail: format!(
                            "{} | {first_line}（版本 {y:04}.{m:02}.{d:02} 早于最低要求 {:04}.{:02}.{:02}）",
                            path.display(),
                            MIN_YTDLP_DATE.0,
                            MIN_YTDLP_DATE.1,
                            MIN_YTDLP_DATE.2
                        ),
                        required: true,
                        remediation: Some(YTDLP_UPGRADE_HINT.to_string()),
                    },
                    Some(_) => DepCheckItem {
                        id: "yt-dlp".to_string(),
                        label: "yt-dlp".to_string(),
                        ok: true,
                        detail: format!("{} | {first_line}", path.display()),
                        required: true,
                        remediation: None,
                    },
                    None => DepCheckItem {
                        id: "yt-dlp".to_string(),
                        label: "yt-dlp".to_string(),
                        ok: true,
                        detail: format!("{} | {first_line}（未解析出版本号，按可用处理）", path.display()),
                        required: true,
                        remediation: None,
                    },
                }
            }
            Ok(out) => {
                let first_line = first_nonempty_line(&out.stdout_lossy(), &out.stderr_lossy());
                DepCheckItem {
                    id: "yt-dlp".to_string(),
                    label: "yt-dlp".to_string(),
                    ok: false,
                    detail: format!(
                        "{} | 版本探测退出码非零 ({}): {first_line}",
                        path.display(),
                        out.status.unwrap_or(-1)
                    ),
                    required: true,
                    remediation: Some(YTDLP_INSTALL_HINT.to_string()),
                }
            }
            Err(CmdError::Timeout { timeout, .. }) => DepCheckItem {
                id: "yt-dlp".to_string(),
                label: "yt-dlp".to_string(),
                ok: false,
                detail: format!(
                    "{} | 版本探测超时 ({}ms)",
                    path.display(),
                    timeout.as_millis()
                ),
                required: true,
                remediation: Some(YTDLP_UPGRADE_HINT.to_string()),
            },
            Err(err) => DepCheckItem {
                id: "yt-dlp".to_string(),
                label: "yt-dlp".to_string(),
                ok: false,
                detail: format!("{} | 版本探测失败: {err}", path.display()),
                required: true,
                remediation: Some(YTDLP_INSTALL_HINT.to_string()),
            },
        };
        (Some(path), item)
    }
}

impl DepChecker for LinuxDepChecker {
    fn check(&self, req: &DepCheckRequest) -> PlatformResult<DepsReport> {
        let mut items = Vec::new();

        items.push(self.check_mpv(req.mpv_path.as_deref()));

        let (ytdlp_path, ytdlp_item) = self.check_ytdlp(req.ytdlp_path.as_deref());
        items.push(ytdlp_item);

        // 非必需项：JS 运行时
        let ytdlp_dir = ytdlp_path.as_deref().and_then(Path::parent);
        match self.discover_js_runtime(ytdlp_dir) {
            Some((name, path)) => items.push(DepCheckItem {
                id: "js-runtime".to_string(),
                label: "JS 运行时".to_string(),
                ok: true,
                detail: format!("{name} | {}", path.display()),
                required: false,
                remediation: None,
            }),
            None => items.push(DepCheckItem {
                id: "js-runtime".to_string(),
                label: "JS 运行时".to_string(),
                ok: false,
                detail: "未检测到 deno/node/bun/qjs（非必需，缺少可能影响 YouTube 格式完整度）"
                    .to_string(),
                required: false,
                remediation: Some(JS_RUNTIME_HINT.to_string()),
            }),
        }

        // 以下三项仅在调用方显式传入路径时检查，绝不猜测全局目录
        if let Some(cfg_dir) = req.config_dir.as_deref() {
            let exists = cfg_dir.is_dir();
            items.push(DepCheckItem {
                id: "mpv-conf".to_string(),
                label: "mpv 配置目录".to_string(),
                ok: exists,
                detail: if exists {
                    cfg_dir.display().to_string()
                } else {
                    format!("目录不存在: {}", cfg_dir.display())
                },
                required: true,
                remediation: (!exists)
                    .then(|| "请确认配置目录路径正确或重新安装应用资源".to_string()),
            });
        }

        if let Some(lua_path) = req.lua_script_path.as_deref() {
            let exists = lua_path.is_file();
            items.push(DepCheckItem {
                id: "bili-ipc-lua".to_string(),
                label: "bili-ipc.lua".to_string(),
                ok: exists,
                detail: if exists {
                    lua_path.display().to_string()
                } else {
                    format!("脚本不存在: {}", lua_path.display())
                },
                required: true,
                remediation: (!exists).then(|| "请确认 bili-ipc.lua 与配置目录完整".to_string()),
            });
        }

        if let Some(env_path) = req.env_path.as_deref() {
            // 只查存在性，绝不读取 .env 内容
            let exists = env_path.is_file();
            items.push(DepCheckItem {
                id: "env".to_string(),
                label: ".env 登录凭据".to_string(),
                ok: exists,
                detail: if exists {
                    format!("存在（未读取内容）: {}", env_path.display())
                } else {
                    format!("不存在: {}", env_path.display())
                },
                required: false,
                remediation: (!exists)
                    .then(|| "播放 B 站高画质视频前请在应用内扫码登录".to_string()),
            });
        }

        Ok(DepsReport { items })
    }
}

fn first_nonempty_line(stdout: &str, stderr: &str) -> String {
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("(无版本输出)")
        .to_string()
}

/// 解析 `mpv --version` 输出中的 `(major, minor)`（如 `mpv v0.38.0` / `mpv 0.35.1-dirty`）。
pub fn parse_mpv_version(output: &str) -> Option<(u32, u32)> {
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("mpv ")
            .or_else(|| trimmed.strip_prefix("MPV "))
        else {
            continue;
        };
        let token = rest.split_whitespace().next()?;
        let ver = token
            .strip_prefix('v')
            .or_else(|| token.strip_prefix('V'))
            .unwrap_or(token);
        let mut parts = ver.split('.');
        let maj_s = parts.next()?;
        let min_s = parts.next()?;
        let maj = parse_leading_digits(maj_s)?;
        let min = parse_leading_digits(min_s)?;
        return Some((maj, min));
    }
    None
}

/// 解析 `yt-dlp --version` 输出中的日期版本号 `(year, month, day)`（如 `2024.12.23`）。
pub fn parse_ytdlp_date_version(output: &str) -> Option<(u32, u32, u32)> {
    for line in output.lines() {
        let token = line.split_whitespace().next()?;
        let mut parts = token.split('.');
        let y_s = parts.next()?;
        let m_s = parts.next()?;
        let d_s = parts.next()?;
        if y_s.len() == 4
            && y_s.chars().all(|c| c.is_ascii_digit())
            && m_s.chars().all(|c| c.is_ascii_digit())
            && !m_s.is_empty()
        {
            let y: u32 = y_s.parse().ok()?;
            let m: u32 = m_s.parse().ok()?;
            let d = parse_leading_digits(d_s)?;
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                return Some((y, m, d));
            }
        }
    }
    None
}

fn parse_leading_digits(s: &str) -> Option<u32> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}
