//! Windows 配置目录、`.env` 凭据存储入口与便携包依赖检查（实现 [`DepChecker`]）。
//!
//! - [`config_dir`]：`%APPDATA%\BiliYTPlayer`（`APPDATA` 缺失时回退 exe 同级目录，对齐 legacy）；
//! - [`credential_store`]：直接复用通用层 [`DotEnvCredentialStore`]（保证升级免重登）；
//! - [`WindowsDepChecker`]：按 Windows 便携包布局检查 `mpv`、`yt-dlp`、`js-runtime`、
//!   `mpv-conf`、`bili-ipc-lua` 与 `.env`（只查存在性，绝不读内容）；
//! - 版本探测全程启用 `CREATE_NO_WINDOW` 并强制带超时（默认 2 秒），探测超时/失败仅作说明，
//!   绝不把已找到的可执行文件判为缺失。

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::env_store::{resolve_env_path, DotEnvCredentialStore, ENV_PATH_VAR};
use crate::traits::{DepCheckItem, DepCheckRequest, DepChecker, DepsReport, PlatformResult};
use crate::win::ffi::CREATE_NO_WINDOW;

const APP_DIR_NAME: &str = "BiliYTPlayer";
const JS_RUNTIME_NAMES: [&str; 4] = ["deno", "node", "bun", "qjs"];
const DEFAULT_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const VERSION_PIPE_JOIN_TIMEOUT: Duration = Duration::from_millis(300);

/// 纯路径计算：Windows 配置目录（`%APPDATA%\BiliYTPlayer`，缺失回退 `exe_dir\BiliYTPlayer`）。
pub fn config_dir_with(appdata: Option<&OsStr>, exe_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = appdata.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join(APP_DIR_NAME);
    }
    if let Some(dir) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        return dir.join(APP_DIR_NAME);
    }
    PathBuf::from(APP_DIR_NAME)
}

/// 返回 Windows 默认配置目录：`%APPDATA%\BiliYTPlayer`（`APPDATA` 缺失时回退当前 exe 所在目录）。
pub fn config_dir() -> PathBuf {
    let appdata = env::var_os("APPDATA");
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    config_dir_with(appdata.as_deref(), exe_dir.as_deref())
}

/// 构造 Windows 默认 `.env` 凭据存储（复用通用 [`DotEnvCredentialStore`]，尊重 `BILIYT_ENV_PATH`）。
pub fn credential_store() -> DotEnvCredentialStore {
    let cfg = config_dir();
    DotEnvCredentialStore::from_config_dir(None, Some(&cfg))
}

/// 按注入路径与环境变量构造 `.env` 凭据存储（供气密并行测试使用，不读进程环境）。
pub fn credential_store_with(
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    appdata: Option<&OsStr>,
    exe_dir: Option<&Path>,
) -> DotEnvCredentialStore {
    let cfg = config_dir_with(appdata, exe_dir);
    let path = resolve_env_path(explicit, env_override, Some(&cfg));
    DotEnvCredentialStore::new(path)
}

/// 按 Windows 便携布局发现指定 `.exe`（顺序：显式 → 环境变量 → `exe_dir\mpv-portable\<bin>` → `exe_dir\<bin>` → `PATH`）。
///
/// 显式路径或环境变量一旦传入但文件不存在，严格返回 `None` 不静默回退。
pub fn discover_win_executable(
    bin_name: &str,
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    exe_dir: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(ev) = env_override.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(ev);
        return p.is_file().then_some(p);
    }
    if let Some(dir) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        let portable = dir.join("mpv-portable").join(bin_name);
        if portable.is_file() {
            return Some(portable);
        }
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(pv) = path_var.filter(|s| !s.is_empty()) {
        for dir in env::split_paths(pv) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 发现 JS 运行时（`yt-dlp` 同目录优先，其次 `PATH`，按 `deno/node/bun/qjs` 顺序）。
pub fn discover_win_js_runtime(
    ytdlp_dir: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<(String, PathBuf)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = ytdlp_dir.filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(d.to_path_buf());
    }
    if let Some(pv) = path_var.filter(|s| !s.is_empty()) {
        dirs.extend(env::split_paths(pv));
    }
    for dir in &dirs {
        for name in JS_RUNTIME_NAMES {
            let cand = dir.join(format!("{name}.exe"));
            if cand.is_file() {
                return Some((name.to_string(), cand));
            }
        }
    }
    None
}

/// 判定给定目录是否包含有效的 mpv 配置（单文件 `mpv.conf` 或分层 `mpv-common.conf` + `mpv-windows.conf`）。
fn describe_mpv_conf_in(dir: &Path) -> Option<String> {
    let single = dir.join("mpv.conf");
    if single.is_file() {
        return Some(single.display().to_string());
    }
    let common = dir.join("mpv-common.conf");
    let win = dir.join("mpv-windows.conf");
    if common.is_file() && win.is_file() {
        return Some(format!("{} + {}", common.display(), win.display()));
    }
    None
}

/// 按便携布局与分层配置布局查找 mpv 配置目录。
pub fn discover_win_mpv_conf(
    explicit_config_dir: Option<&Path>,
    env_config_dir: Option<&OsStr>,
    exe_dir: Option<&Path>,
) -> Option<(PathBuf, String)> {
    if let Some(dir) = explicit_config_dir {
        return describe_mpv_conf_in(dir).map(|desc| (dir.to_path_buf(), desc));
    }
    if let Some(ev) = env_config_dir.filter(|s| !s.is_empty()) {
        let dir = PathBuf::from(ev);
        return describe_mpv_conf_in(&dir).map(|desc| (dir, desc));
    }
    if let Some(ed) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        let candidates = [
            ed.join("mpv-portable").join("portable_config"),
            ed.join("config"),
            ed.join("..").join("config"),
            ed.join("..").join("..").join("config"),
            ed.join("..").join("..").join("..").join("config"),
        ];
        for cand in candidates {
            if let Some(desc) = describe_mpv_conf_in(&cand) {
                return Some((cand, desc));
            }
        }
    }
    None
}

/// 按红线 5/19 发现 `bili-ipc.lua`（显式 → 环境变量 → `exe_dir\bili-ipc.lua` 优先 → 配置目录 `scripts\`）。
pub fn discover_win_lua_script(
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    exe_dir: Option<&Path>,
    config_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(ev) = env_override.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(ev);
        return p.is_file().then_some(p);
    }
    if let Some(ed) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        let sibling = ed.join("bili-ipc.lua");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(cfg) = config_dir.filter(|p| !p.as_os_str().is_empty()) {
        let in_cfg = cfg.join("scripts").join("bili-ipc.lua");
        if in_cfg.is_file() {
            return Some(in_cfg);
        }
    }
    if let Some(ed) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        let in_portable = ed
            .join("mpv-portable")
            .join("portable_config")
            .join("scripts")
            .join("bili-ipc.lua");
        if in_portable.is_file() {
            return Some(in_portable);
        }
    }
    None
}

fn read_bounded(mut pipe: impl Read, buf: &Mutex<Vec<u8>>, max_bytes: usize) {
    let mut chunk = [0u8; 2048];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                let rem = max_bytes.saturating_sub(guard.len());
                if rem > 0 {
                    guard.extend_from_slice(&chunk[..n.min(rem)]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// 带超时与 `CREATE_NO_WINDOW` 的版本号探测；失败或超时返回说明字符串，绝不挂死也不判依赖失败。
pub fn probe_version_with_timeout(exe: &Path, timeout: Duration) -> String {
    let mut cmd = Command::new(exe);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("版本探测跳过({e})"),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();

    if let Some(p) = stdout_pipe {
        let buf_c = Arc::clone(&out_buf);
        let _ = thread::spawn(move || {
            read_bounded(p, &buf_c, 8192);
            let _ = out_tx.send(());
        });
    } else {
        let _ = out_tx.send(());
    }
    if let Some(p) = stderr_pipe {
        let buf_c = Arc::clone(&err_buf);
        let _ = thread::spawn(move || {
            read_bounded(p, &buf_c, 8192);
            let _ = err_tx.send(());
        });
    } else {
        let _ = err_tx.send(());
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let join_deadline = Instant::now() + VERSION_PIPE_JOIN_TIMEOUT;
    let _ = out_rx.recv_timeout(join_deadline.saturating_duration_since(Instant::now()));
    let _ = err_rx.recv_timeout(join_deadline.saturating_duration_since(Instant::now()));

    let Some(status) = status else {
        return format!("版本探测超时(>{:.1}s)", timeout.as_secs_f64());
    };

    let stdout_bytes = out_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let stderr_bytes = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let first = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("(无版本输出)");
    if status.success() {
        first.to_string()
    } else {
        format!("{first} (exit={})", status.code().unwrap_or(-1))
    }
}

/// 注入的依赖检查环境快照（装箱以消除 `EnvSource` 枚举变体大小差异）。
#[derive(Debug, Clone)]
struct InjectedEnv {
    exe_dir: Option<PathBuf>,
    appdata: Option<OsString>,
    path_var: Option<OsString>,
    mpv_env: Option<OsString>,
    ytdlp_env: Option<OsString>,
    config_dir_env: Option<OsString>,
    lua_env: Option<OsString>,
    dotenv_env: Option<OsString>,
}

/// 依赖检查环境来源（系统实时环境 vs 测试注入环境）。
#[derive(Debug, Clone)]
enum EnvSource {
    System,
    Injected(Box<InjectedEnv>),
}

/// Windows 便携布局依赖检查器。
#[derive(Debug, Clone)]
pub struct WindowsDepChecker {
    env_source: EnvSource,
    probe_versions: bool,
    version_timeout: Duration,
}

impl WindowsDepChecker {
    /// 构造默认依赖检查器（从当前可执行目录与系统环境变量自动发现）。
    pub fn new() -> Self {
        Self {
            env_source: EnvSource::System,
            probe_versions: true,
            version_timeout: DEFAULT_VERSION_PROBE_TIMEOUT,
        }
    }

    /// 构造完全隔离的依赖检查器（供气密并行测试使用，不读真实进程环境）。
    pub fn with_dirs(
        exe_dir: Option<PathBuf>,
        appdata: Option<OsString>,
        path_var: Option<OsString>,
    ) -> Self {
        Self {
            env_source: EnvSource::Injected(Box::new(InjectedEnv {
                exe_dir,
                appdata,
                path_var,
                mpv_env: None,
                ytdlp_env: None,
                config_dir_env: None,
                lua_env: None,
                dotenv_env: None,
            })),
            probe_versions: true,
            version_timeout: DEFAULT_VERSION_PROBE_TIMEOUT,
        }
    }

    /// 配置是否执行 `--version` 子进程探测（测试摆假空文件时可关闭以加速或保留以测容错）。
    pub fn with_version_probe(mut self, enabled: bool) -> Self {
        self.probe_versions = enabled;
        self
    }

    /// 配置版本探测超时上限。
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }
}

impl Default for WindowsDepChecker {
    fn default() -> Self {
        Self::new()
    }
}

struct SnapshotEnv {
    exe_dir: Option<PathBuf>,
    appdata: Option<OsString>,
    path_var: Option<OsString>,
    mpv_env: Option<OsString>,
    ytdlp_env: Option<OsString>,
    config_dir_env: Option<OsString>,
    lua_env: Option<OsString>,
    dotenv_env: Option<OsString>,
}

impl WindowsDepChecker {
    fn snapshot_env(&self) -> SnapshotEnv {
        match &self.env_source {
            EnvSource::System => SnapshotEnv {
                exe_dir: env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf)),
                appdata: env::var_os("APPDATA"),
                path_var: env::var_os("PATH"),
                mpv_env: env::var_os("BILIYT_MPV_PATH"),
                ytdlp_env: env::var_os("BILIYT_YTDLP_PATH"),
                config_dir_env: env::var_os("BILIYT_CONFIG_DIR"),
                lua_env: env::var_os("BILIYT_LUA_SCRIPT"),
                dotenv_env: env::var_os(ENV_PATH_VAR),
            },
            EnvSource::Injected(inj) => SnapshotEnv {
                exe_dir: inj.exe_dir.clone(),
                appdata: inj.appdata.clone(),
                path_var: inj.path_var.clone(),
                mpv_env: inj.mpv_env.clone(),
                ytdlp_env: inj.ytdlp_env.clone(),
                config_dir_env: inj.config_dir_env.clone(),
                lua_env: inj.lua_env.clone(),
                dotenv_env: inj.dotenv_env.clone(),
            },
        }
    }
}

impl DepChecker for WindowsDepChecker {
    fn check(&self, req: &DepCheckRequest) -> PlatformResult<DepsReport> {
        let env = self.snapshot_env();
        let mut items = Vec::with_capacity(6);

        // 1) mpv
        match discover_win_executable(
            "mpv.exe",
            req.mpv_path.as_deref(),
            env.mpv_env.as_deref(),
            env.exe_dir.as_deref(),
            env.path_var.as_deref(),
        ) {
            Some(path) => {
                let detail = if self.probe_versions {
                    let ver = probe_version_with_timeout(&path, self.version_timeout);
                    format!("{} | {ver}", path.display())
                } else {
                    path.display().to_string()
                };
                items.push(DepCheckItem {
                    id: "mpv".to_string(),
                    label: "mpv".to_string(),
                    ok: true,
                    detail,
                    required: true,
                    remediation: None,
                });
            }
            None => {
                let detail = req
                    .mpv_path
                    .as_ref()
                    .map(|p| format!("未找到指定 mpv: {}", p.display()))
                    .unwrap_or_else(|| {
                        "未找到 mpv.exe（已查 exe 同级 mpv-portable\\、exe 同级与 PATH）"
                            .to_string()
                    });
                items.push(DepCheckItem {
                    id: "mpv".to_string(),
                    label: "mpv".to_string(),
                    ok: false,
                    detail,
                    required: true,
                    remediation: Some(
                        r"请将便携版 mpv.exe 放到程序同级 mpv-portable\ 目录，或加入 PATH / 设置 BILIYT_MPV_PATH"
                            .to_string(),
                    ),
                });
            }
        }

        // 2) yt-dlp
        let ytdlp_found = discover_win_executable(
            "yt-dlp.exe",
            req.ytdlp_path.as_deref(),
            env.ytdlp_env.as_deref(),
            env.exe_dir.as_deref(),
            env.path_var.as_deref(),
        );
        match &ytdlp_found {
            Some(path) => {
                let detail = if self.probe_versions {
                    let ver = probe_version_with_timeout(path, self.version_timeout);
                    format!("{} | {ver}", path.display())
                } else {
                    path.display().to_string()
                };
                items.push(DepCheckItem {
                    id: "yt-dlp".to_string(),
                    label: "yt-dlp".to_string(),
                    ok: true,
                    detail,
                    required: true,
                    remediation: None,
                });
            }
            None => {
                let detail = req
                    .ytdlp_path
                    .as_ref()
                    .map(|p| format!("未找到指定 yt-dlp: {}", p.display()))
                    .unwrap_or_else(|| {
                        "未找到 yt-dlp.exe（已查 exe 同级 mpv-portable\\、exe 同级与 PATH）"
                            .to_string()
                    });
                items.push(DepCheckItem {
                    id: "yt-dlp".to_string(),
                    label: "yt-dlp".to_string(),
                    ok: false,
                    detail,
                    required: true,
                    remediation: Some(
                        r"请将 yt-dlp.exe 放到程序同级 mpv-portable\ 目录，或加入 PATH / 设置 BILIYT_YTDLP_PATH"
                            .to_string(),
                    ),
                });
            }
        }

        // 3) js-runtime（非必需）
        let ytdlp_dir = ytdlp_found.as_deref().and_then(Path::parent);
        match discover_win_js_runtime(ytdlp_dir, env.path_var.as_deref()) {
            Some((name, path)) => {
                items.push(DepCheckItem {
                    id: "js-runtime".to_string(),
                    label: "js-runtime".to_string(),
                    ok: true,
                    detail: format!("{name} | {}", path.display()),
                    required: false,
                    remediation: None,
                });
            }
            None => {
                items.push(DepCheckItem {
                    id: "js-runtime".to_string(),
                    label: "js-runtime".to_string(),
                    ok: false,
                    detail: "未检测到 deno/node/bun/qjs（YouTube 部分高码率格式可能需要 JS 运行时）"
                        .to_string(),
                    required: false,
                    remediation: Some(
                        "建议将 qjs.exe 或 deno.exe 放到 yt-dlp.exe 同目录，或在系统中安装 deno / node"
                            .to_string(),
                    ),
                });
            }
        }

        // 4) mpv-conf
        let mpv_conf_found = discover_win_mpv_conf(
            req.config_dir.as_deref(),
            env.config_dir_env.as_deref(),
            env.exe_dir.as_deref(),
        );
        let resolved_cfg_dir = mpv_conf_found
            .as_ref()
            .map(|(dir, _)| dir.clone())
            .or_else(|| req.config_dir.clone());
        match mpv_conf_found {
            Some((_, desc)) => {
                items.push(DepCheckItem {
                    id: "mpv-conf".to_string(),
                    label: "mpv-conf".to_string(),
                    ok: true,
                    detail: desc,
                    required: true,
                    remediation: None,
                });
            }
            None => {
                items.push(DepCheckItem {
                    id: "mpv-conf".to_string(),
                    label: "mpv-conf".to_string(),
                    ok: false,
                    detail: "未找到 mpv.conf 或分层配置 (mpv-common.conf + mpv-windows.conf)"
                        .to_string(),
                    required: true,
                    remediation: Some(
                        r"请确认 mpv-portable\portable_config\mpv.conf 或配置目录中的 mpv-common.conf + mpv-windows.conf 完整"
                            .to_string(),
                    ),
                });
            }
        }

        // 5) bili-ipc-lua（红线 5/19：exe 同级优先）
        match discover_win_lua_script(
            req.lua_script_path.as_deref(),
            env.lua_env.as_deref(),
            env.exe_dir.as_deref(),
            resolved_cfg_dir.as_deref(),
        ) {
            Some(path) => {
                items.push(DepCheckItem {
                    id: "bili-ipc-lua".to_string(),
                    label: "bili-ipc.lua".to_string(),
                    ok: true,
                    detail: path.display().to_string(),
                    required: true,
                    remediation: None,
                });
            }
            None => {
                items.push(DepCheckItem {
                    id: "bili-ipc-lua".to_string(),
                    label: "bili-ipc.lua".to_string(),
                    ok: false,
                    detail: "未找到 bili-ipc.lua（缺失会导致 Ctrl+←/→ 切集与自动连播静默失效）"
                        .to_string(),
                    required: true,
                    remediation: Some(
                        "请将 bili-ipc.lua 放在可执行文件同级目录（发布包红线 5）或配置目录 scripts\\ 下"
                            .to_string(),
                    ),
                });
            }
        }

        // 6) .env（非必需，只查存在性，严禁打开或读取内容）
        let app_cfg_dir = config_dir_with(env.appdata.as_deref(), env.exe_dir.as_deref());
        let env_path = resolve_env_path(
            req.env_path.as_deref(),
            env.dotenv_env.as_deref(),
            Some(&app_cfg_dir),
        );
        let env_exists = env_path.is_file();
        items.push(DepCheckItem {
            id: "env".to_string(),
            label: ".env".to_string(),
            ok: env_exists,
            detail: if env_exists {
                format!("存在（未读取内容）: {}", env_path.display())
            } else {
                format!("不存在（未登录 B 站前可忽略）: {}", env_path.display())
            },
            required: false,
            remediation: if env_exists {
                None
            } else {
                Some("如需播放 B 站大会员高画质，请扫码登录以自动生成 .env".to_string())
            },
        });

        Ok(DepsReport { items })
    }
}
