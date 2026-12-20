//! `play` 子命令：按链接类型分流 B 站（BV/EP/SS/MD）与 YouTube。
//!
//! 硬红线：
//! - `MpvLaunch.log_file` 始终为 `None`，且绝不生成 `--cookies-file`。
//! - 不打印、不回显任何 `SESSDATA` / `Cookie`。
//! - 不假装已接 `client-message` 切集事件循环（留待报告尾巴）。

use crate::cli::PlayArgs;
use crate::config_merge::prepare_runtime_config_dir;
use crate::deps::platform_mpv_conf_name;
use crate::env_store::{
    discover_mpv_executable, load_sessdata, resolve_config_dir, resolve_env_path,
    resolve_ipc_path, resolve_lua_script_for_config, resolve_ytdlp_executable,
    validate_loopback_base_url,
};
use crate::probe::{apply_max_height_override, probe_device};
use biliyt_core::api::pick_streams_from_result;
use biliyt_core::link::{match_link, LinkKind, MatchedLink};
use biliyt_core::mpv::{redact_proxy_url, MpvLaunch, MpvMode};
use biliyt_core::proxy::{pick_env_proxy, probe_ports_with, resolve as resolve_proxy};
use biliyt_core::throttle::{plan_probe_range_from_fmt, ProxyKey, ThrottleCache};
use biliyt_core::yt::{build_ytdl_format, pick_yt_streams, YtPickResult};
use biliyt_net::{
    BiliClient, BiliClientConfig, BiliNetError, MpvProcess, YtProbeClient, YtProbeConfig,
    YtdlpError, YtdlpRunner,
};
use std::env;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ANDROID_CLIENT_ARGS: [&str; 2] = ["--extractor-args", "youtube:player_client=android"];

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn can_connect_tcp(host: &str, port: u16) -> bool {
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

fn resolve_cli_proxy(args: &PlayArgs) -> (Option<String>, Option<String>) {
    let disable = args.no_proxy
        || env::var("BILIYT_NO_PROXY")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);
    if disable {
        return (None, None);
    }
    let raw = args
        .proxy
        .clone()
        .or_else(|| env::var("BILIYT_PROXY").ok())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| pick_env_proxy(|k| env::var(k).ok()));
    resolve_proxy(raw, |host| probe_ports_with(host, can_connect_tcp))
}

fn spawn_and_wait_mpv(launch: &MpvLaunch) -> i32 {
    // 红线兜底：CLI 强制静默，绝不传 --log-file
    let mut safe_launch = launch.clone();
    safe_launch.log_file = None;

    let proc = match MpvProcess::spawn(&safe_launch) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[!] {e}");
            return 1;
        }
    };
    println!("[*] 已启动 mpv (pid={})", proc.pid());
    match proc.wait() {
        Ok(exit) => {
            if let Some(report) = exit.early_exit {
                eprintln!(
                    "[!] mpv 早期退出 (code={}, elapsed={:.1}s):\n        {}",
                    report.code_str, exit.elapsed_secs, report.summary
                );
            }
            if exit.exit_code == 0 {
                0
            } else {
                exit.exit_code.clamp(1, 255) as i32
            }
        }
        Err(e) => {
            eprintln!("[!] 等待 mpv 退出失败: {e}");
            1
        }
    }
}

fn play_bili(
    args: &PlayArgs,
    mpv_exe: &Path,
    config_dir: &Path,
    ipc: String,
    lua_script: Option<String>,
    matched: &MatchedLink,
) -> i32 {
    let env_path = resolve_env_path(args.env_path.as_deref());
    let sessdata = match load_sessdata(&env_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[!] 读取 .env 失败 ({}): {e}", env_path.display());
            return 1;
        }
    };
    if sessdata.is_empty() {
        println!("[*] 未检测到 SESSDATA（可先运行 biliyt-cli login 获取高画质权限）。");
    } else {
        println!("[*] 已从 {} 加载 SESSDATA（不回显）。", env_path.display());
    }

    let mut cfg = BiliClientConfig::default();
    if let Some(base) = args
        .bili_api_base
        .clone()
        .or_else(|| env::var("BILIYT_API_BASE").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        match validate_loopback_base_url(&base, "BILIYT_API_BASE/--bili-api-base") {
            Ok(valid) => cfg.base_url = valid,
            Err(msg) => {
                eprintln!("[!] {msg}");
                return 1;
            }
        }
    }

    let client = match BiliClient::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[!] {e}");
            return 1;
        }
    };

    // 1) nav 初始化：验证 SESSDATA 并拿 WBI key（网络异常不删除 .env）
    let (img_key, sub_key) = match client.init_session(&sessdata) {
        Ok(keys) => keys,
        Err(BiliNetError::Api(e)) => {
            eprintln!("[!] {e}");
            eprintln!("    提示: 请运行 biliyt-cli login 重新扫码登录。");
            return 1;
        }
        Err(e) => {
            eprintln!("[!] {e}");
            return 1;
        }
    };

    // 2) 解析 BV / EP / SS / MD
    let (bvid, cid, title, is_pgc) = match matched.kind {
        LinkKind::Bili => {
            let p = matched.page.unwrap_or(1);
            match client.get_cid_and_title(&sessdata, &matched.id, p) {
                Ok((cid, title)) => (matched.id.clone(), cid, title, false),
                Err(e) => {
                    eprintln!("[!] {e}");
                    return 1;
                }
            }
        }
        LinkKind::Episode => {
            let Ok(ep_id) = matched.id.parse::<i64>() else {
                eprintln!("[!] 无效 EP ID: {}", matched.id);
                return 1;
            };
            match client.resolve_episode(&sessdata, ep_id) {
                Ok((bv, cid, title)) => (bv, cid, title, true),
                Err(e) => {
                    eprintln!("[!] {e}");
                    return 1;
                }
            }
        }
        LinkKind::Season => {
            let Ok(ss_id) = matched.id.parse::<i64>() else {
                eprintln!("[!] 无效 SS ID: {}", matched.id);
                return 1;
            };
            match client.resolve_ss(&sessdata, ss_id) {
                Ok((bv, cid, title)) => (bv, cid, title, true),
                Err(e) => {
                    eprintln!("[!] {e}");
                    return 1;
                }
            }
        }
        LinkKind::Media => {
            let Ok(md_id) = matched.id.parse::<i64>() else {
                eprintln!("[!] 无效 MD ID: {}", matched.id);
                return 1;
            };
            match client.resolve_md(&sessdata, md_id) {
                Ok((bv, cid, title)) => (bv, cid, title, true),
                Err(e) => {
                    eprintln!("[!] {e}");
                    return 1;
                }
            }
        }
        LinkKind::Youtube => unreachable!(),
    };

    println!("[+] {title} (BV={bvid}, cid={cid})");
    if matched.kind == LinkKind::Media {
        println!("[*] 媒体详情页无 season id，不支持切集连播。");
    } else {
        println!("[*] 说明: 当前无头 CLI 未接入 client-message 切集/连播循环，仅播放目标集。");
    }

    // 3) playurl（番剧走 PGC API）
    let playurl_result = if is_pgc {
        client.get_playurl_pgc(&sessdata, &bvid, cid)
    } else {
        client.get_playurl(&sessdata, &bvid, cid, &img_key, &sub_key)
    };
    let result_json = match playurl_result {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[!] {e}");
            return 1;
        }
    };

    // 4) core 选流
    let picked = match pick_streams_from_result(&result_json) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[!] {e}");
            return 1;
        }
    };
    let Some(video_url) = picked.video_url.filter(|s| !s.is_empty()) else {
        eprintln!("[!] 选流结果缺少可用视频地址");
        return 1;
    };
    println!("[+] 选流: {} | {}", picked.vdesc, picked.adesc);

    let launch = MpvLaunch {
        player: mpv_exe.to_string_lossy().into_owned(),
        url: video_url,
        title,
        config_dir: config_dir.to_string_lossy().into_owned(),
        ipc,
        log_file: None,
        lua_script,
        mode: MpvMode::BiliDirect {
            sessdata,
            audio_url: picked.audio_url,
        },
    };
    spawn_and_wait_mpv(&launch)
}

pub fn play_youtube_with_cache(
    args: &PlayArgs,
    mpv_exe: &Path,
    config_dir: &Path,
    ipc: String,
    lua_script: Option<String>,
    yt_id: &str,
    cache: &mut ThrottleCache,
) -> i32 {
    let Some(ytdlp_exe) = resolve_ytdlp_executable(args.ytdlp.as_deref()) else {
        eprintln!(
            "[!] 未找到 yt-dlp 可执行文件（检查 --ytdlp、BILIYT_YTDLP_PATH、exe 同级 mpv-portable/、~/.local/bin/yt-dlp 或 PATH）"
        );
        return 1;
    };

    let page_url = format!("https://www.youtube.com/watch?v={yt_id}");
    let probe = probe_device(false);
    let mut profile = probe.profile;
    if is_display_fallback(&probe.display_source) {
        println!(
            "[*] 提示: 显示器探测回退 ({})，可通过 --max-height <n> 手动覆盖选流上限。",
            probe.display_source
        );
    }
    if let Some(max_h) = args.max_height {
        apply_max_height_override(&mut profile, max_h);
    }
    let ytdl_fmt = build_ytdl_format(&profile);
    println!("[*] 设备适配: {}", profile.summary);

    let (mpv_proxy, ytdlp_proxy) = resolve_cli_proxy(args);
    if let Some(p) = &mpv_proxy {
        println!("[→] mpv 代理: {}", redact_proxy_url(p));
    }
    if let Some(p) = &ytdlp_proxy {
        if ytdlp_proxy != mpv_proxy {
            println!("[→] yt-dlp 代理: {}", redact_proxy_url(p));
        }
    }
    #[cfg(windows)]
    if mpv_proxy.is_none() && ytdlp_proxy.is_none() {
        println!(
            "[*] 提示: 未探测到代理（Windows 注册表系统代理读取归 T10），当前直连，可用 --proxy 指定。"
        );
    }

    let runner = YtdlpRunner::new(&ytdlp_exe);
    let proxy_key = ProxyKey::new(ytdlp_proxy.as_deref(), mpv_proxy.as_deref());

    let fallback_launch = |title: String, force_android: bool| MpvLaunch {
        player: mpv_exe.to_string_lossy().into_owned(),
        url: page_url.clone(),
        title,
        config_dir: config_dir.to_string_lossy().into_owned(),
        ipc: ipc.clone(),
        log_file: None,
        lua_script: lua_script.clone(),
        mode: MpvMode::YoutubeYtdl {
            ytdlp_path: ytdlp_exe.to_string_lossy().into_owned(),
            ytdl_format: ytdl_fmt.clone(),
            http_proxy: mpv_proxy.clone(),
            ytdlp_proxy: ytdlp_proxy.clone(),
            force_android,
        },
    };

    // 先查限流缓存：命中限流直接 android 首发 + 回退 force_android；命中不限流跳过探测；未命中走探测
    let cached_throttled = cache.lookup(&proxy_key, now_unix_secs());
    let force_android_init = cached_throttled == Some(true);
    let first_extra: &[&str] = if force_android_init {
        println!("[*] 当前代理处于限流缓存期，使用 android client 解析…");
        &ANDROID_CLIENT_ARGS
    } else {
        println!("[*] 正在解析 YouTube 流信息并按设备配比…");
        &[]
    };

    // 单次调用 yt-dlp -J
    let info = match runner.fetch_json(&page_url, ytdlp_proxy.as_deref(), first_extra) {
        Ok(v) => v,
        Err(YtdlpError::BotCheck { message }) => {
            eprintln!(
                "[!] 建议更换干净代理节点：当前节点触发 YouTube 人机验证 ({message})，回退 ytdl_hook。"
            );
            return spawn_and_wait_mpv(&fallback_launch(page_url.clone(), force_android_init));
        }
        Err(e) => {
            eprintln!("[!] yt-dlp 预解析失败 ({e})，回退 ytdl_hook。");
            return spawn_and_wait_mpv(&fallback_launch(page_url.clone(), force_android_init));
        }
    };

    let mut picked = match pick_yt_streams(&info, &profile) {
        YtPickResult::FallbackYtdl { reason, title } => {
            println!("[*] {reason}");
            let t = if title.is_empty() {
                page_url.clone()
            } else {
                title
            };
            return spawn_and_wait_mpv(&fallback_launch(t, force_android_init));
        }
        YtPickResult::Direct(p) => *p,
    };

    // 仅缓存未命中时执行中段 Range 限流探测（接 ThrottleCache）
    if cached_throttled.is_none() {
        if let Some(range) = plan_probe_range_from_fmt(&picked.video_fmt) {
            let probe_cfg = YtProbeConfig {
                proxy: mpv_proxy.clone(),
                timeout: Duration::from_secs(15),
            };
            if let Ok(probe_client) = YtProbeClient::new(probe_cfg) {
                let (status, decision) = probe_client.probe_and_record(
                    cache,
                    proxy_key.clone(),
                    &range,
                    &picked.http_headers,
                    now_unix_secs(),
                );
                if decision.is_throttled() {
                    println!(
                        "[!] 检测到 YouTube CDN 限流(HTTP {status})，切换 android client 重新配比…"
                    );
                    match runner.fetch_json(
                        &page_url,
                        ytdlp_proxy.as_deref(),
                        &ANDROID_CLIENT_ARGS,
                    ) {
                        Ok(info2) => match pick_yt_streams(&info2, &profile) {
                            YtPickResult::Direct(p2) => {
                                picked = *p2;
                            }
                            YtPickResult::FallbackYtdl { reason, title } => {
                                println!("[*] android client 回退 ytdl_hook: {reason}");
                                let t = if title.is_empty() {
                                    picked.title.clone()
                                } else {
                                    title
                                };
                                return spawn_and_wait_mpv(&fallback_launch(t, true));
                            }
                        },
                        Err(e) => {
                            eprintln!(
                                "[!] android client 预解析失败 ({e})，回退 ytdl_hook(android)。"
                            );
                            return spawn_and_wait_mpv(&fallback_launch(
                                picked.title.clone(),
                                true,
                            ));
                        }
                    }
                } else if status != 0 {
                    println!("[*] 限流探测完成 (HTTP {status})。");
                }
            }
        }
    }

    let sub_hint = if picked.sub_urls.is_empty() {
        String::new()
    } else {
        format!(" | 字幕×{}", picked.sub_urls.len())
    };
    println!(
        "[+] 选流配比: {} | {}{}",
        picked.vdesc, picked.adesc, sub_hint
    );

    let title = if picked.title.is_empty() {
        page_url.clone()
    } else {
        picked.title
    };
    let launch = MpvLaunch {
        player: mpv_exe.to_string_lossy().into_owned(),
        url: picked.video_url,
        title,
        config_dir: config_dir.to_string_lossy().into_owned(),
        ipc,
        log_file: None,
        lua_script,
        mode: MpvMode::YoutubeDirect {
            http_proxy: mpv_proxy,
            http_headers: picked.http_headers,
            audio_url: picked.audio_url,
            sub_urls: picked.sub_urls,
        },
    };
    spawn_and_wait_mpv(&launch)
}

fn is_display_fallback(source: &str) -> bool {
    crate::probe::is_fallback_display_source(source)
}

fn play_youtube(
    args: &PlayArgs,
    mpv_exe: &Path,
    config_dir: &Path,
    ipc: String,
    lua_script: Option<String>,
    yt_id: &str,
) -> i32 {
    let mut cache = ThrottleCache::new();
    play_youtube_with_cache(args, mpv_exe, config_dir, ipc, lua_script, yt_id, &mut cache)
}

pub fn run_play(args: &PlayArgs) -> i32 {
    let Some(matched) = match_link(&args.url) else {
        eprintln!("[!] 无法识别的链接: {}", args.url);
        eprintln!("    支持: B 站 BV/EP/SS/MD 与 YouTube watch/shorts/live/youtu.be");
        return 2;
    };

    let Some(mpv_exe) = discover_mpv_executable(args.mpv.as_deref()) else {
        eprintln!("[!] 未找到 mpv 可执行文件（检查 --mpv、BILIYT_MPV_PATH 或 PATH）");
        return 1;
    };

    let source_config_dir = resolve_config_dir(args.config_dir.as_deref());
    let prepared_cfg = match prepare_runtime_config_dir(
        &source_config_dir,
        platform_mpv_conf_name(),
        None,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[!] 准备 mpv 运行时配置失败: {e}");
            return 1;
        }
    };
    if prepared_cfg.used_existing_mpv_conf {
        println!(
            "[*] 检测到已有 mpv.conf，沿用用户配置目录: {}",
            prepared_cfg.dir.display()
        );
    } else {
        println!(
            "[*] 已合并 mpv-common.conf + {} → {}/mpv.conf",
            platform_mpv_conf_name(),
            prepared_cfg.dir.display()
        );
    }
    let config_dir = prepared_cfg.dir;
    let ipc = resolve_ipc_path(args.ipc.as_deref());
    let lua_script = resolve_lua_script_for_config(
        args.lua_script.as_deref(),
        &config_dir,
        &source_config_dir,
        prepared_cfg.used_existing_mpv_conf,
    )
    .map(|p| p.to_string_lossy().into_owned());

    match matched.kind {
        LinkKind::Youtube => play_youtube(args, &mpv_exe, &config_dir, ipc, lua_script, &matched.id),
        LinkKind::Bili | LinkKind::Episode | LinkKind::Season | LinkKind::Media => {
            play_bili(args, &mpv_exe, &config_dir, ipc, lua_script, &matched)
        }
    }
}
