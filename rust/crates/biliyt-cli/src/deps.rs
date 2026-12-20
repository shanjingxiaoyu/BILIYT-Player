//! `check-deps` 子命令：检查 mpv、yt-dlp、配置文件及 `.env` 状态（不读 `.env` 内容）。

use crate::cli::CheckDepsArgs;
use crate::env_store::{
    discover_mpv_executable, resolve_config_dir, resolve_env_path, resolve_ytdlp_executable,
};
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

const JS_RUNTIME_NAMES: [&str; 4] = ["deno", "node", "bun", "qjs"];

/// 在 `yt-dlp` 同目录及 `PATH` 中探测可用 JS 运行时（`deno` / `node` / `bun` / `qjs`）。
pub fn discover_js_runtime(
    ytdlp_dir: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<(String, PathBuf)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = ytdlp_dir.filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(d.to_path_buf());
    }
    if let Some(pv) = path_var {
        dirs.extend(env::split_paths(pv));
    }
    for dir in &dirs {
        for name in JS_RUNTIME_NAMES {
            let bin = if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            };
            let cand = dir.join(&bin);
            if cand.is_file() {
                return Some((name.to_string(), cand));
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepCheckItem {
    pub label: String,
    pub ok: bool,
    pub detail: String,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepsReport {
    pub items: Vec<DepCheckItem>,
}

impl DepsReport {
    pub fn all_required_ok(&self) -> bool {
        self.items.iter().all(|it| !it.required || it.ok)
    }

    pub fn missing_required(&self) -> Vec<&DepCheckItem> {
        self.items
            .iter()
            .filter(|it| it.required && !it.ok)
            .collect()
    }
}

fn probe_version(exe: &Path) -> String {
    match Command::new(exe).arg("--version").output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|s| !s.is_empty())
                .unwrap_or("(无版本输出)");
            if out.status.success() {
                first.to_string()
            } else {
                format!("{first} (exit={})", out.status.code().unwrap_or(-1))
            }
        }
        Err(e) => format!("读取版本失败: {e}"),
    }
}

pub fn platform_mpv_conf_name() -> &'static str {
    if cfg!(windows) {
        "mpv-windows.conf"
    } else {
        "mpv-linux.conf"
    }
}

pub fn inspect_deps(args: &CheckDepsArgs) -> DepsReport {
    let mut items = Vec::new();

    // 1) mpv
    match discover_mpv_executable(args.mpv.as_deref()) {
        Some(path) => {
            let ver = probe_version(&path);
            items.push(DepCheckItem {
                label: "mpv".into(),
                ok: true,
                detail: format!("{} | {ver}", path.display()),
                required: true,
            });
        }
        None => {
            let hint = args
                .mpv
                .as_ref()
                .map(|p| format!("未找到指定 mpv: {}", p.display()))
                .unwrap_or_else(|| "未找到 mpv 可执行文件（检查 PATH 或 BILIYT_MPV_PATH）".into());
            items.push(DepCheckItem {
                label: "mpv".into(),
                ok: false,
                detail: hint,
                required: true,
            });
        }
    }

    // 2) yt-dlp
    let ytdlp_found = resolve_ytdlp_executable(args.ytdlp.as_deref());
    match &ytdlp_found {
        Some(path) => {
            let ver = probe_version(path);
            items.push(DepCheckItem {
                label: "yt-dlp".into(),
                ok: true,
                detail: format!("{} | {ver}", path.display()),
                required: true,
            });
        }
        None => {
            let hint = args
                .ytdlp
                .as_ref()
                .map(|p| format!("未找到指定 yt-dlp: {}", p.display()))
                .unwrap_or_else(|| {
                    "未找到 yt-dlp 可执行文件（检查 BILIYT_YTDLP_PATH、exe 同级 mpv-portable/、~/.local/bin/yt-dlp 或 PATH）"
                        .into()
                });
            items.push(DepCheckItem {
                label: "yt-dlp".into(),
                ok: false,
                detail: hint,
                required: true,
            });
        }
    }

    // 2b) JS 运行时（非必需：yt-dlp 提取 YouTube 完整格式建议配 QuickJS / deno 等）
    let ytdlp_dir = ytdlp_found.as_deref().and_then(Path::parent);
    match discover_js_runtime(ytdlp_dir, env::var_os("PATH").as_deref()) {
        Some((name, path)) => {
            items.push(DepCheckItem {
                label: "js-runtime".into(),
                ok: true,
                detail: format!("{name} | {}", path.display()),
                required: false,
            });
        }
        None => {
            items.push(DepCheckItem {
                label: "js-runtime".into(),
                ok: false,
                detail: "未检测到 deno/node/bun/qjs（yt-dlp 无 JS 运行时可能导致 YouTube 格式不完整，建议配置 QuickJS 或安装 deno）".into(),
                required: false,
            });
        }
    }

    // 3) 配置文件检查
    let cfg_dir = resolve_config_dir(args.config_dir.as_deref());
    let platform_conf = platform_mpv_conf_name();
    let required_files = [
        "mpv-common.conf",
        platform_conf,
        "input.conf",
        "scripts/click-handler.lua",
        "scripts/bili-ipc.lua",
    ];
    for rel in required_files {
        let full = cfg_dir.join(rel);
        let exists = full.is_file();
        items.push(DepCheckItem {
            label: format!("config:{rel}"),
            ok: exists,
            detail: if exists {
                full.display().to_string()
            } else {
                format!("缺失: {}", full.display())
            },
            required: true,
        });
    }

    // 4) .env 登录态（只查存在性，绝不读/回显内容）
    let env_path = resolve_env_path(args.env_path.as_deref());
    let env_exists = env_path.is_file();
    items.push(DepCheckItem {
        label: ".env".into(),
        ok: env_exists,
        detail: if env_exists {
            format!("存在（未读取内容）: {}", env_path.display())
        } else {
            format!(
                "不存在（播放 B 站视频前需运行 biliyt-cli login）: {}",
                env_path.display()
            )
        },
        required: false,
    });

    DepsReport { items }
}

pub fn run_check_deps(args: &CheckDepsArgs) -> i32 {
    let report = inspect_deps(args);
    for it in &report.items {
        let mark = if it.ok {
            "[OK]"
        } else if it.required {
            "[MISSING]"
        } else {
            "[WARN]"
        };
        println!("{mark:<9} {:<30} {}", it.label, it.detail);
    }
    let missing = report.missing_required();
    if missing.is_empty() {
        println!("[+] 必需依赖检查通过。");
        0
    } else {
        let names: Vec<&str> = missing.iter().map(|i| i.label.as_str()).collect();
        eprintln!("[!] 缺失必需依赖: {}", names.join(", "));
        1
    }
}
