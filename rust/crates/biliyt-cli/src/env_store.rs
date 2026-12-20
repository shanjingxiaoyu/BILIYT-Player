//! 路径发现与 `.env` 登录态读写（严禁回显 SESSDATA）。

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// 默认 `.env` 路径：
/// - 优先 `BILIYT_ENV_PATH`
/// - Windows: `%APPDATA%\BiliYTPlayer\.env`
/// - Unix: `$XDG_CONFIG_HOME/BiliYTPlayer/.env` 或 `~/.config/BiliYTPlayer/.env`
pub fn resolve_env_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(p) = env::var_os("BILIYT_ENV_PATH").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = env::var_os("APPDATA").filter(|s| !s.is_empty()) {
            return PathBuf::from(appdata).join("BiliYTPlayer").join(".env");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(xdg).join("BiliYTPlayer").join(".env");
        }
        if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(home)
                .join(".config")
                .join("BiliYTPlayer")
                .join(".env");
        }
    }
    PathBuf::from(".env")
}

/// 从 `.env` 读取 `SESSDATA`（支持注释行、空行、成对引号；缺失返回空串）。
/// 绝不打印返回的值。
pub fn load_sessdata(path: &Path) -> io::Result<String> {
    if !path.is_file() {
        return Ok(String::new());
    }
    let content = fs::read_to_string(path)?;
    Ok(parse_sessdata_from_dotenv(&content))
}

pub fn parse_sessdata_from_dotenv(content: &str) -> String {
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
            return unquoted.trim().to_string();
        }
    }
    String::new()
}

/// 按现版约定写入 `.env`（含说明注释 + `SESSDATA=...`）。
/// Unix 下以 `mode(0o600)` 创建临时文件，并在已存在时显式收紧权限为 `0600`（失败直接报错，不吞）。
pub fn save_sessdata(path: &Path, sessdata: &str) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let body = format!(
        "# B 站登录态 Cookie — 扫码登录自动保存，请勿分享。\nSESSDATA={}\n",
        sessdata.trim()
    );
    let tmp_path = path.with_extension("env.tmp");
    #[cfg(unix)]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        // 若 tmp 文件已存在，OpenOptions::mode 不会修改旧权限，必须显式收紧且不吞错误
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

/// 校验测试用 API 基础地址覆盖仅允许 loopback（`127.0.0.1` / `::1` / `localhost`，可带端口，`http`/`https`）。
pub fn validate_loopback_base_url(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return Err(format!(
            "{label} 仅允许测试用的 loopback 地址（http/https + 127.0.0.1 / ::1 / localhost）: {trimmed}"
        ));
    };
    let scheme = trimmed[..scheme_end].to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "{label} 仅允许测试用的 http/https loopback 地址（不支持协议 {scheme}）"
        ));
    }
    let rest = &trimmed[scheme_end + 3..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() {
        return Err(format!("{label} 地址缺少主机名"));
    }
    if authority.contains('@') {
        return Err(format!(
            "{label} 仅允许测试用的 loopback 地址，禁止携带 userinfo (@)"
        ));
    }

    let is_loopback = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, port_part)) = after_bracket.split_once(']') else {
            return Err(format!("{label} IPv6 地址格式无效"));
        };
        if !port_part.is_empty() {
            let Some(port_str) = port_part.strip_prefix(':') else {
                return Err(format!("{label} 端口格式无效"));
            };
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return Err(format!("{label} 端口号无效: {port_str}"));
            }
        }
        host.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback())
    } else {
        let (host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if let Some(port_str) = port_opt {
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return Err(format!("{label} 端口号无效: {port_str}"));
            }
        }
        host.eq_ignore_ascii_case("localhost")
            || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
    };

    if !is_loopback {
        return Err(format!(
            "{label} 是测试专用覆盖选项，仅允许 loopback 地址（127.0.0.1 / ::1 / localhost），拒绝: {trimmed}"
        ));
    }
    Ok(trimmed.to_string())
}

/// 查找 mpv 可执行文件：显式入参 → `BILIYT_MPV_PATH` → 可执行同级 `mpv-portable/mpv(.exe)` → `PATH`。
pub fn discover_mpv_executable(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(env_p) = env::var_os("BILIYT_MPV_PATH").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(env_p);
        return p.is_file().then_some(p);
    }
    let bin_name = if cfg!(windows) { "mpv.exe" } else { "mpv" };
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("mpv-portable").join(bin_name);
            if portable.is_file() {
                return Some(portable);
            }
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 解析 yt-dlp 可执行文件：委托 `biliyt_net::discover_ytdlp_executable`
/// （显式/环境变量严格校验 → exe 同级 `mpv-portable/` → exe 同级 → `~/.local/bin/yt-dlp` → `PATH`）。
pub fn resolve_ytdlp_executable(explicit: Option<&Path>) -> Option<PathBuf> {
    biliyt_net::discover_ytdlp_executable(explicit)
}

/// 解析配置目录：显式入参 → `BILIYT_CONFIG_DIR` → 可执行文件附近的 `config` / `rust/config` → `./rust/config` → `./config`。
pub fn resolve_config_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(env_p) = env::var_os("BILIYT_CONFIG_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(env_p);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for rel in ["config", "../config", "../../config", "../../../config"] {
                let cand = dir.join(rel);
                if cand.join("mpv-common.conf").is_file() {
                    return cand;
                }
            }
        }
    }
    for rel in ["rust/config", "config"] {
        let cand = PathBuf::from(rel);
        if cand.is_dir() {
            return cand;
        }
    }
    PathBuf::from("rust/config")
}

/// 解析 `bili-ipc.lua` 路径（红线 5：发布包优先 exe 同级，其次 `<config_dir>/scripts/bili-ipc.lua`）。
pub fn discover_lua_script(explicit: Option<&Path>, config_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(env_p) = env::var_os("BILIYT_LUA_SCRIPT").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(env_p);
        return p.is_file().then_some(p);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("bili-ipc.lua");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let in_cfg = config_dir.join("scripts").join("bili-ipc.lua");
    if in_cfg.is_file() {
        return Some(in_cfg);
    }
    None
}

/// 按运行时配置目录模式决定 `--script=` 传入的 `bili-ipc.lua`（确保 mpv 只加载一遍）：
/// - 若沿用用户已有 `mpv.conf` 目录，且该目录 `scripts/bili-ipc.lua` 已存在，mpv 会自动加载它，
///   此时返回 `None` 不再显式传 `--script=`；
/// - 否则（合并目录已排除复制 `bili-ipc.lua`，或用户目录无该脚本），走显式发现
///   （显式 `--lua-script` → `BILIYT_LUA_SCRIPT` → exe 同级 → `source_config_dir/scripts/bili-ipc.lua`）。
pub fn resolve_lua_script_for_config(
    explicit: Option<&Path>,
    runtime_config_dir: &Path,
    source_config_dir: &Path,
    used_existing_mpv_conf: bool,
) -> Option<PathBuf> {
    if used_existing_mpv_conf
        && runtime_config_dir
            .join("scripts")
            .join("bili-ipc.lua")
            .is_file()
    {
        return None;
    }
    discover_lua_script(explicit, source_config_dir)
}

/// 默认 IPC 路径：Windows 走命名管道，Unix 走进程独立 socket 避免并行冲突。
pub fn resolve_ipc_path(explicit: Option<&str>) -> String {
    if let Some(s) = explicit.filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    if let Ok(env_p) = env::var("BILIYT_IPC_PATH") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(windows)]
    {
        biliyt_core::mpv::IPC_PIPE.to_string()
    }
    #[cfg(not(windows))]
    {
        let dir = env::var_os("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        dir.join(format!("bili-mpv-ipc-{}.sock", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }
}
