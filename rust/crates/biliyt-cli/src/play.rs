//! `play` 子命令：基于 `biliyt-runtime::playback::PlaybackSession` 的一次性阻塞 CLI 适配层。
//!
//! 保留全部 CLI 语义：
//! - 未知链接返回退出码 2；缺 mpv/yt-dlp/配置失败返回 1；mpv 非零退出码透传（clamp 1..=255）；
//! - stdout/stderr 分流与文案逐项保留；
//! - Linux / Windows 接入平台层硬件探测与系统代理（不建运行时目录；禁用代理时不读系统代理）；
//! - 强制 `LaunchMode::Blocking` 与 `log_file = None`，绝不回显 SESSDATA。

use std::env;
use std::path::{Path, PathBuf};

use biliyt_core::link::match_link;
use biliyt_core::throttle::ThrottleCache;
use biliyt_platform::Sessdata;
use biliyt_runtime::env_store::{load_sessdata, resolve_env_path};
use biliyt_runtime::playback::{
    LaunchMode, PlaybackEvent, PlaybackSession, PlaybackSink, SessdataLoadOutcome, SessionConfig,
};
use biliyt_runtime::proxy::default_system_proxy;

use crate::cli::PlayArgs;

struct CliPlaybackSink {
    env_path: Option<PathBuf>,
}

impl PlaybackSink for CliPlaybackSink {
    fn load_sessdata_for_bili(&mut self) -> SessdataLoadOutcome {
        let env_path = resolve_env_path(self.env_path.as_deref());
        match load_sessdata(&env_path) {
            Ok(s) if s.is_empty() => SessdataLoadOutcome::Loaded(Sessdata::empty()),
            Ok(s) => {
                println!("[*] 已从 {} 加载 SESSDATA（不回显）。", env_path.display());
                SessdataLoadOutcome::Loaded(Sessdata::new(s))
            }
            Err(e) => {
                eprintln!("[!] 读取 .env 失败 ({}): {e}", env_path.display());
                SessdataLoadOutcome::Abort
            }
        }
    }

    fn on_event(&mut self, event: PlaybackEvent) {
        match event {
            PlaybackEvent::MissingMpv => {
                eprintln!("[!] 未找到 mpv 可执行文件（检查 --mpv、BILIYT_MPV_PATH 或 PATH）");
            }
            PlaybackEvent::ConfigPrepareFailed(err) => {
                eprintln!("[!] 准备 mpv 运行时配置失败: {err}");
            }
            PlaybackEvent::ConfigPrepared {
                dir,
                used_existing_mpv_conf,
                platform_conf_name,
            } => {
                if used_existing_mpv_conf {
                    println!(
                        "[*] 检测到已有 mpv.conf，沿用用户配置目录: {}",
                        dir.display()
                    );
                } else {
                    println!(
                        "[*] 已合并 mpv-common.conf + {platform_conf_name} → {}/mpv.conf",
                        dir.display()
                    );
                }
            }
            PlaybackEvent::EmptySessdata { .. } => {
                println!("[*] 未检测到 SESSDATA（可先运行 biliyt-cli login 获取高画质权限）。");
            }
            PlaybackEvent::InvalidApiBase(msg)
            | PlaybackEvent::BiliClientError(msg)
            | PlaybackEvent::BiliNetworkError(msg)
            | PlaybackEvent::BiliError(msg) => {
                eprintln!("[!] {msg}");
            }
            PlaybackEvent::BiliAuthError(err) => {
                eprintln!("[!] {err}");
                eprintln!("    提示: 请运行 biliyt-cli login 重新扫码登录。");
            }
            PlaybackEvent::BiliResolved { title, bvid, cid } => {
                println!("[+] {title} (BV={bvid}, cid={cid})");
            }
            PlaybackEvent::MediaNoEpisodes => {
                println!("[*] 媒体详情页无 season id，不支持切集连播。");
            }
            PlaybackEvent::EpisodesUnsupportedByHost => {
                println!(
                    "[*] 说明: 当前无头 CLI 未接入 client-message 切集/连播循环，仅播放目标集。"
                );
            }
            PlaybackEvent::EpisodesLoaded { .. }
            | PlaybackEvent::EpisodesFetchFailed(_)
            | PlaybackEvent::MissingIpcForEpisodes
            | PlaybackEvent::History(_)
            | PlaybackEvent::EvictWarning(_)
            | PlaybackEvent::MissingEvictBackend
            | PlaybackEvent::PipeReadyWarning(_)
            | PlaybackEvent::Cancelled
            | PlaybackEvent::MediaPauseLog(_) => {}
            PlaybackEvent::BiliMissingVideoUrl => {
                eprintln!("[!] 选流结果缺少可用视频地址");
            }
            PlaybackEvent::BiliStreamsPicked { vdesc, adesc } => {
                println!("[+] 选流: {vdesc} | {adesc}");
            }
            PlaybackEvent::MissingYtdlp => {
                eprintln!(
                    "[!] 未找到 yt-dlp 可执行文件（检查 --ytdlp、BILIYT_YTDLP_PATH、exe 同级 mpv-portable/、~/.local/bin/yt-dlp 或 PATH）"
                );
            }
            PlaybackEvent::HardwareProbeFailed(err) => {
                eprintln!("[!] 平台硬件探测失败 ({err})，回退默认画像。");
            }
            PlaybackEvent::DisplayProbeFallback { display_source } => {
                println!(
                    "[*] 提示: 显示器探测回退 ({display_source})，可通过 --max-height <n> 手动覆盖选流上限。"
                );
            }
            PlaybackEvent::DeviceProfileReady { summary } => {
                println!("[*] 设备适配: {summary}");
            }
            PlaybackEvent::ProxyWarning(warn) => {
                eprintln!("[!] {warn}");
            }
            PlaybackEvent::ProxyResolved {
                mpv_proxy_redacted,
                ytdlp_proxy_redacted,
                has_any_proxy,
            } => {
                if let Some(p) = mpv_proxy_redacted {
                    println!("[→] mpv 代理: {p}");
                }
                if let Some(p) = ytdlp_proxy_redacted {
                    println!("[→] yt-dlp 代理: {p}");
                }
                #[cfg(windows)]
                if !has_any_proxy {
                    println!("[*] 提示: 未探测到代理，当前直连，可用 --proxy 指定。");
                }
                #[cfg(not(windows))]
                let _ = has_any_proxy;
            }
            PlaybackEvent::YtUsingCachedAndroid => {
                println!("[*] 当前代理处于限流缓存期，使用 android client 解析…");
            }
            PlaybackEvent::YtFetchingInfo => {
                println!("[*] 正在解析 YouTube 流信息并按设备配比…");
            }
            PlaybackEvent::YtBotCheckFallback { message } => {
                eprintln!(
                    "[!] 建议更换干净代理节点：当前节点触发 YouTube 人机验证 ({message})，回退 ytdl_hook。"
                );
            }
            PlaybackEvent::YtFetchFailedFallback { error } => {
                eprintln!("[!] yt-dlp 预解析失败 ({error})，回退 ytdl_hook。");
            }
            PlaybackEvent::YtPickFallback { reason } => {
                println!("[*] {reason}");
            }
            PlaybackEvent::YtThrottledSwitchingAndroid { status } => {
                println!(
                    "[!] 检测到 YouTube CDN 限流(HTTP {status})，切换 android client 重新配比…"
                );
            }
            PlaybackEvent::YtAndroidPickFallback { reason } => {
                println!("[*] android client 回退 ytdl_hook: {reason}");
            }
            PlaybackEvent::YtAndroidFetchFailedFallback { error } => {
                eprintln!("[!] android client 预解析失败 ({error})，回退 ytdl_hook(android)。");
            }
            PlaybackEvent::YtProbeDone { status } => {
                println!("[*] 限流探测完成 (HTTP {status})。");
            }
            PlaybackEvent::YtStreamsPicked {
                vdesc,
                adesc,
                sub_count,
            } => {
                let sub_hint = if sub_count == 0 {
                    String::new()
                } else {
                    format!(" | 字幕×{sub_count}")
                };
                println!("[+] 选流配比: {vdesc} | {adesc}{sub_hint}");
            }
            PlaybackEvent::MpvSpawnFailed(err) => {
                eprintln!("[!] {err}");
            }
            PlaybackEvent::MpvStarted { pid } => {
                println!("[*] 已启动 mpv (pid={pid})");
            }
            PlaybackEvent::MpvEarlyExit {
                code_str,
                elapsed_secs,
                summary,
            } => {
                eprintln!(
                    "[!] mpv 早期退出 (code={code_str}, elapsed={elapsed_secs:.1}s):\n        {summary}"
                );
            }
            PlaybackEvent::MpvWaitFailed(err) => {
                eprintln!("[!] 等待 mpv 退出失败: {err}");
            }
        }
    }
}

/// 根据 CLI `PlayArgs` 构造共享运行时 [`SessionConfig`]（暴露给集成测试用于注入假系统代理等接缝）。
pub fn build_session_config(args: &PlayArgs) -> SessionConfig {
    let bili_api_base = args
        .bili_api_base
        .clone()
        .or_else(|| env::var("BILIYT_API_BASE").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    SessionConfig {
        system_proxy: default_system_proxy(),
        bili_api_base,
        bili_api_base_label: "BILIYT_API_BASE/--bili-api-base",
        mpv_path: args.mpv.clone(),
        ytdlp_path: args.ytdlp.clone(),
        source_config_dir: args.config_dir.clone(),
        ipc_path: args.ipc.clone(),
        lua_script: args.lua_script.clone(),
        proxy_override: args.proxy.clone(),
        no_proxy: args.no_proxy,
        max_height: args.max_height,
        launch_mode: LaunchMode::Blocking,
        allow_empty_sessdata: true,
        enable_episodes: false,
        mpv_log_file: None,
        ..SessionConfig::default()
    }
}

/// 使用自定义 [`SessionConfig`] 与外部限流缓存执行 CLI YouTube 播放（测试可注入假 `SystemProxy`）。
pub fn play_youtube_with_session_config(
    cfg: SessionConfig,
    mpv_exe: &Path,
    config_dir: &Path,
    ipc: String,
    lua_script: Option<String>,
    yt_id: &str,
    cache: &mut ThrottleCache,
) -> i32 {
    let mut session = PlaybackSession::new(cfg);
    let mut sink = CliPlaybackSink { env_path: None };
    std::mem::swap(session.throttle_cache_mut(), cache);
    let rc = session.play_youtube_prepared(mpv_exe, config_dir, ipc, lua_script, yt_id, &mut sink);
    std::mem::swap(session.throttle_cache_mut(), cache);
    rc
}

/// 保留同签名薄封装：委托共享运行时 [`PlaybackSession::play_youtube_prepared`]。
pub fn play_youtube_with_cache(
    args: &PlayArgs,
    mpv_exe: &Path,
    config_dir: &Path,
    ipc: String,
    lua_script: Option<String>,
    yt_id: &str,
    cache: &mut ThrottleCache,
) -> i32 {
    play_youtube_with_session_config(
        build_session_config(args),
        mpv_exe,
        config_dir,
        ipc,
        lua_script,
        yt_id,
        cache,
    )
}

pub fn run_play(args: &PlayArgs) -> i32 {
    let Some(matched) = match_link(&args.url) else {
        eprintln!("[!] 无法识别的链接: {}", args.url);
        eprintln!("    支持: B 站 BV/EP/SS/MD 与 YouTube watch/shorts/live/youtu.be");
        return 2;
    };

    let mut session = PlaybackSession::new(build_session_config(args));
    let mut sink = CliPlaybackSink {
        env_path: args.env_path.clone(),
    };
    session.play(&matched, &mut sink)
}
