//! 手写 CLI 参数解析（零外部依赖）。

use std::fmt;
use std::path::PathBuf;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Play(PlayArgs),
    Login(LoginArgs),
    ProbeDevice(ProbeArgs),
    CheckDeps(CheckDepsArgs),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayArgs {
    pub url: String,
    pub mpv: Option<PathBuf>,
    pub ytdlp: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub env_path: Option<PathBuf>,
    pub ipc: Option<String>,
    pub lua_script: Option<PathBuf>,
    pub bili_api_base: Option<String>,
    pub max_height: Option<u32>,
    pub proxy: Option<String>,
    pub no_proxy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginArgs {
    pub env_path: Option<PathBuf>,
    pub passport_base: Option<String>,
    pub timeout_secs: u64,
    pub poll_interval_ms: u64,
}

impl Default for LoginArgs {
    fn default() -> Self {
        Self {
            env_path: None,
            passport_base: None,
            timeout_secs: 180,
            poll_interval_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeArgs {
    pub force_fallback: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckDepsArgs {
    pub mpv: Option<PathBuf>,
    pub ytdlp: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub env_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError(pub String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CliError {}

pub fn help_text() -> String {
    format!(
        "biliyt-cli {VERSION} — BiliYTPlayer 无头命令行工具

用法:
  biliyt-cli <子命令> [选项]

子命令:
  play <url>       解析 B 站 (BV/EP/SS/MD) 或 YouTube 链接并拉起 mpv 播放
  login            B 站扫码登录并将 SESSDATA 写入 .env（全程不回显凭证）
  probe-device     探测当前设备分辨率 / 刷新率 / GPU 并输出选流画像
  check-deps       检查 mpv、yt-dlp、配置文件与 .env 状态

全局选项:
  -h, --help       显示本帮助信息
  -V, --version    显示版本号

常用注入环境变量（也可通过对应命令行选项覆盖）:
  BILIYT_MPV_PATH       mpv 可执行文件路径
  BILIYT_YTDLP_PATH     yt-dlp 可执行文件路径
  BILIYT_CONFIG_DIR     mpv 配置目录路径
  BILIYT_RUNTIME_CONFIG_DIR 运行时合并 mpv.conf 输出目录（不回写源配置目录）
  BILIYT_ENV_PATH       .env 登录态文件路径
  BILIYT_IPC_PATH       mpv IPC socket / 命名管道地址
  BILIYT_LUA_SCRIPT     bili-ipc.lua 脚本路径
  BILIYT_MPRIS_PATH     Linux: mpv-mpris 的 mpris.so 路径（可选，媒体键用）
  BILIYT_API_BASE       B 站 API 基础地址（测试 mock 用）
  BILIYT_PASSPORT_BASE  B 站扫码 API 基础地址（测试 mock 用）
  BILIYT_PROXY          显式覆盖代理 URL
  BILIYT_NO_PROXY       设为 1 时禁用代理探测（直连）

play 选项:
  --mpv <path>            指定 mpv 可执行文件
  --ytdlp <path>          指定 yt-dlp 可执行文件
  --config-dir <path>     指定 mpv 配置目录
  --env <path>            指定 .env 文件路径
  --ipc <addr>            指定 IPC socket / 命名管道路径
  --lua-script <path>     指定 bili-ipc.lua 路径
  --bili-api-base <url>   覆盖 B 站 API 地址（仅限测试 loopback）
  --max-height <n>        覆盖 YouTube 选流短边上限（144..=4320）
  --proxy <url>           显式指定代理 URL
  --no-proxy              禁用代理探测（直连）

login 选项:
  --env <path>            指定 .env 写入路径
  --passport-base <url>   覆盖 B 站扫码 API 地址
  --timeout <secs>        轮询超时秒数（默认 180）
  --poll-interval-ms <ms> 轮询间隔毫秒数（默认 2000）

probe-device 选项:
  --fallback              跳过硬件探测，直接输出 core 默认画像

check-deps 选项:
  --mpv <path>            指定 mpv 可执行文件
  --ytdlp <path>          指定 yt-dlp 可执行文件
  --config-dir <path>     指定 mpv 配置目录
  --env <path>            指定 .env 文件路径
"
    )
}

fn take_value<'a>(
    flag: &str,
    iter: &mut impl Iterator<Item = &'a str>,
) -> Result<String, CliError> {
    let val = iter
        .next()
        .ok_or_else(|| CliError(format!("选项 {flag} 缺少参数值")))?;
    if val.is_empty() {
        return Err(CliError(format!("选项 {flag} 的参数值不能为空")));
    }
    Ok(val.to_string())
}

fn split_eq(arg: &str) -> (&str, Option<&str>) {
    if let Some((k, v)) = arg.split_once('=') {
        (k, Some(v))
    } else {
        (arg, None)
    }
}

fn next_val<'a>(
    flag: &str,
    inline: Option<&str>,
    iter: &mut impl Iterator<Item = &'a str>,
) -> Result<String, CliError> {
    match inline {
        Some(v) if !v.is_empty() => Ok(v.to_string()),
        Some(_) => Err(CliError(format!("选项 {flag} 的参数值不能为空"))),
        None => take_value(flag, iter),
    }
}

pub fn parse_args<S: AsRef<str>>(raw_args: &[S]) -> Result<Command, CliError> {
    let args: Vec<&str> = raw_args.iter().map(AsRef::as_ref).collect();
    let Some((&first, rest)) = args.split_first() else {
        return Err(CliError(
            "缺少子命令。运行 biliyt-cli --help 查看用法。".into(),
        ));
    };

    match first {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" => Ok(Command::Version),
        "play" => parse_play(rest),
        "login" => parse_login(rest),
        "probe-device" => parse_probe(rest),
        "check-deps" => parse_check_deps(rest),
        other => Err(CliError(format!(
            "未知子命令或参数: {other}。运行 biliyt-cli --help 查看用法。"
        ))),
    }
}

fn parse_play(args: &[&str]) -> Result<Command, CliError> {
    let mut out = PlayArgs::default();
    let mut url: Option<String> = None;
    let mut iter = args.iter().copied();
    let mut positional_only = false;

    while let Some(arg) = iter.next() {
        if !positional_only && (arg == "-h" || arg == "--help") {
            return Ok(Command::Help);
        }
        if !positional_only && arg == "--" {
            positional_only = true;
            continue;
        }
        if !positional_only && arg.starts_with('-') {
            let (flag, inline) = split_eq(arg);
            match flag {
                "--mpv" => out.mpv = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
                "--ytdlp" => out.ytdlp = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
                "--config-dir" => {
                    out.config_dir = Some(PathBuf::from(next_val(flag, inline, &mut iter)?))
                }
                "--env" => out.env_path = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
                "--ipc" => out.ipc = Some(next_val(flag, inline, &mut iter)?),
                "--lua-script" => {
                    out.lua_script = Some(PathBuf::from(next_val(flag, inline, &mut iter)?))
                }
                "--bili-api-base" => out.bili_api_base = Some(next_val(flag, inline, &mut iter)?),
                "--max-height" => {
                    let raw = next_val(flag, inline, &mut iter)?;
                    let h: u32 = raw
                        .parse()
                        .map_err(|_| CliError(format!("--max-height 必须是整数: {raw}")))?;
                    if !(144..=4320).contains(&h) {
                        return Err(CliError(format!(
                            "--max-height 必须在 144..=4320 范围内: {h}"
                        )));
                    }
                    out.max_height = Some(h);
                }
                "--proxy" => out.proxy = Some(next_val(flag, inline, &mut iter)?),
                "--no-proxy" if inline.is_none() => out.no_proxy = true,
                _ => return Err(CliError(format!("play 未知选项: {arg}"))),
            }
        } else if url.is_none() {
            url = Some(arg.to_string());
        } else {
            return Err(CliError(format!(
                "play 只接受一个 URL 参数，多余参数: {arg}"
            )));
        }
    }

    let Some(u) = url.filter(|s| !s.trim().is_empty()) else {
        return Err(CliError(
            "play 缺少 <url> 参数。用法: biliyt-cli play <url>".into(),
        ));
    };
    out.url = u;
    Ok(Command::Play(out))
}

fn parse_login(args: &[&str]) -> Result<Command, CliError> {
    let mut out = LoginArgs::default();
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(Command::Help);
        }
        let (flag, inline) = split_eq(arg);
        match flag {
            "--env" => out.env_path = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
            "--passport-base" => out.passport_base = Some(next_val(flag, inline, &mut iter)?),
            "--timeout" => {
                let raw = next_val(flag, inline, &mut iter)?;
                let secs: u64 = raw
                    .parse()
                    .map_err(|_| CliError(format!("--timeout 必须是正整数秒: {raw}")))?;
                if secs == 0 {
                    return Err(CliError("--timeout 必须大于 0".into()));
                }
                out.timeout_secs = secs;
            }
            "--poll-interval-ms" => {
                let raw = next_val(flag, inline, &mut iter)?;
                let ms: u64 = raw.parse().map_err(|_| {
                    CliError(format!("--poll-interval-ms 必须是非负整数毫秒: {raw}"))
                })?;
                out.poll_interval_ms = ms;
            }
            _ => return Err(CliError(format!("login 未知选项: {arg}"))),
        }
    }
    Ok(Command::Login(out))
}

fn parse_probe(args: &[&str]) -> Result<Command, CliError> {
    let mut out = ProbeArgs::default();
    for &arg in args {
        match arg {
            "-h" | "--help" => return Ok(Command::Help),
            "--fallback" => out.force_fallback = true,
            _ => return Err(CliError(format!("probe-device 未知选项: {arg}"))),
        }
    }
    Ok(Command::ProbeDevice(out))
}

fn parse_check_deps(args: &[&str]) -> Result<Command, CliError> {
    let mut out = CheckDepsArgs::default();
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(Command::Help);
        }
        let (flag, inline) = split_eq(arg);
        match flag {
            "--mpv" => out.mpv = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
            "--ytdlp" => out.ytdlp = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
            "--config-dir" => {
                out.config_dir = Some(PathBuf::from(next_val(flag, inline, &mut iter)?))
            }
            "--env" => out.env_path = Some(PathBuf::from(next_val(flag, inline, &mut iter)?)),
            _ => return Err(CliError(format!("check-deps 未知选项: {arg}"))),
        }
    }
    Ok(Command::CheckDeps(out))
}
