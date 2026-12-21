//! mpv 3 模式参数拼装、IPC 切流命令与早期异常退出报错行过滤。
//!
//! 对照 `legacy/bili_clipboard_dolby.py` 的 `launch_player`、`_ipc_loadfile` 与 `_drain_mpv_output`：
//! 1. **B 站直链**（`MpvMode::BiliDirect`）：CDN 直链 + `Referer`/`Cookie: SESSDATA=...` + DASH 音视频分离。
//! 2. **YouTube 直链**（`MpvMode::YoutubeDirect`）：代理 + 头清洗（去 CRLF、去 hop-by-hop、
//!    含逗号头丢弃、`User-Agent` 拆到 `--user-agent=`）+ 独立音轨 + 字幕直链。
//! 3. **YouTube 回退**（`MpvMode::YoutubeYtdl`）：`ytdl_hook` + 动态 `--ytdl-format` +
//!    `--ytdl-raw-options=socket-timeout=8[,proxy=...][,extractor-args=youtube:player_client=android]`。
//!
//! 安全红线（原项目 AGENTS.md）：
//! - 凭证绝不落盘：SESSDATA 仅走 `--http-header-fields` 直传，绝不生成 `--cookies-file`。
//! - 发布版静默：`log_file` 仅开发态或显式开启时填 `Some`，静默态绝不输出 `--log-file`。

pub const REFERER: &str = "https://www.bilibili.com";
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";
/// Windows 命名管道 IPC 地址（mpv input-ipc-server 不支持 tcp:// 前缀）。
pub const IPC_PIPE: &str = r"\\.\pipe\bili-mpv-ipc";

const HOP_BY_HOP_DROP: [&str; 4] = ["host", "range", "content-length", "accept-encoding"];
const EARLY_ERROR_KEYWORDS: [&str; 4] = ["ERROR", "Error", "Failed", "Cannot open"];
pub const MPV_OUTPUT_TAIL_MAX: usize = 50;
pub const MPV_EARLY_EXIT_WINDOW_SECS: f64 = 30.0;
pub const MPV_SUMMARY_MAX_CHARS: usize = 400;

/// 标题清洗：逗号换中文逗号（IPC set_property 显示安全）。
pub fn sanitize_title(title: &str) -> String {
    title.replace(',', "，")
}

/// 清洗 YouTube 直链 HTTP 请求头，对照 `launch_player` L2366-L2381：
/// - 跳过空键；剥离值中的 `\r`、`\n`。
/// - `User-Agent`（大小写不敏感）单独提取返回（空值视作 None；值含逗号照常保留）。
/// - 丢弃 `host` / `range` / `content-length` / `accept-encoding`（大小写不敏感）。
/// - 其余头若清洗后的值含逗号 `,` 则丢弃（防止破坏 mpv `--http-header-fields` 逗号分隔）。
pub fn sanitize_yt_headers(headers: &[(String, String)]) -> (Option<String>, Vec<String>) {
    let mut ua_val: Option<String> = None;
    let mut extra_hdrs: Vec<String> = Vec::new();
    for (k, v) in headers {
        if k.is_empty() {
            continue;
        }
        let kl = k.trim().to_lowercase();
        let sv = v.replace(['\r', '\n'], "");
        if kl == "user-agent" {
            ua_val = Some(sv);
        } else if !HOP_BY_HOP_DROP.contains(&kl.as_str()) && !sv.contains(',') {
            extra_hdrs.push(format!("{k}: {sv}"));
        }
    }
    let ua_val = ua_val.filter(|s| !s.is_empty());
    (ua_val, extra_hdrs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvMode {
    /// 模式 1：B 站 CDN 直链 + 鉴权头 + 可选独立音轨。
    BiliDirect {
        sessdata: String,
        audio_url: Option<String>,
    },
    /// 模式 2：YouTube 直链（Python/Rust 侧主动选流配比后的 CDN 地址 + 头清洗 + 音轨 + 字幕）。
    YoutubeDirect {
        http_proxy: Option<String>,
        http_headers: Vec<(String, String)>,
        audio_url: Option<String>,
        sub_urls: Vec<String>,
    },
    /// 模式 3：YouTube 回退（ytdl_hook + 动态 `--ytdl-format` + 代理 + 可选 android 限流兜底）。
    YoutubeYtdl {
        ytdlp_path: String,
        ytdl_format: String,
        http_proxy: Option<String>,
        ytdlp_proxy: Option<String>,
        force_android: bool,
    },
}

impl Default for MpvMode {
    fn default() -> Self {
        Self::BiliDirect {
            sessdata: String::new(),
            audio_url: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MpvLaunch {
    pub player: String,
    pub url: String,
    pub title: String,
    pub config_dir: String,
    pub ipc: String,
    /// 仅开发态或显式覆盖时为 Some（发布版静默，防 Cookie 随命令行落盘）。
    pub log_file: Option<String>,
    /// bili-ipc.lua 路径；组装层确认文件存在才填，缺失则切集键静默失效。
    pub lua_script: Option<String>,
    /// 额外显式加载的 mpv 脚本/插件（目前只有 Linux 的 mpv-mpris `mpris.so`）。
    /// 必须显式传 `--script=`：本程序带 `--config-dir`，mpv 因此忽略
    /// `/etc/mpv/scripts/` 里的发行版软链，光装包不会自动生效。
    pub extra_scripts: Vec<String>,
    pub mode: MpvMode,
}

impl MpvLaunch {
    /// 按 3 种模式拼装 mpv 启动命令行参数列表。
    pub fn build_cmd(&self) -> Vec<String> {
        let mut cmd = vec![
            self.player.clone(),
            self.url.clone(),
            format!("--force-media-title={}", self.title),
            format!("--config-dir={}", self.config_dir),
            format!("--input-ipc-server={}", self.ipc),
        ];
        if let Some(log) = self.log_file.as_deref().filter(|s| !s.is_empty()) {
            cmd.push(format!("--log-file={log}"));
        }
        if let Some(lua) = self.lua_script.as_deref().filter(|s| !s.is_empty()) {
            cmd.push(format!("--script={lua}"));
        }
        for script in &self.extra_scripts {
            // 空串和重复项都跳过：mpv 把同一个 C 插件加载两遍会抢同一个
            // D-Bus 名字，后一份只会报错。
            if script.is_empty() || self.lua_script.as_deref() == Some(script.as_str()) {
                continue;
            }
            let arg = format!("--script={script}");
            if !cmd.contains(&arg) {
                cmd.push(arg);
            }
        }

        match &self.mode {
            MpvMode::BiliDirect {
                sessdata,
                audio_url,
            } => {
                // 空串按原版 falsy 处理：仅非空 sessdata 输出 B 站直链头
                if !sessdata.is_empty() {
                    // SESSDATA 是 URL 编码的（逗号为 %2C），不会破坏 mpv 按逗号切分头部
                    cmd.push(format!(
                        "--http-header-fields=Referer: {REFERER},Cookie: SESSDATA={sessdata}"
                    ));
                    cmd.push(format!("--user-agent={UA}"));
                    if let Some(audio) = audio_url.as_deref().filter(|s| !s.is_empty()) {
                        cmd.push(format!("--audio-file={audio}"));
                    }
                }
            }
            MpvMode::YoutubeDirect {
                http_proxy,
                http_headers,
                audio_url,
                sub_urls,
            } => {
                if let Some(proxy) = http_proxy.as_deref().filter(|s| !s.is_empty()) {
                    cmd.push(format!("--http-proxy={proxy}"));
                }
                if !http_headers.is_empty() {
                    let (ua_val, extra_hdrs) = sanitize_yt_headers(http_headers);
                    if let Some(ua) = ua_val {
                        cmd.push(format!("--user-agent={ua}"));
                    }
                    if !extra_hdrs.is_empty() {
                        cmd.push(format!("--http-header-fields={}", extra_hdrs.join(",")));
                    }
                }
                if let Some(audio) = audio_url.as_deref().filter(|s| !s.is_empty()) {
                    cmd.push(format!("--audio-file={audio}"));
                }
                for su in sub_urls {
                    if !su.is_empty() {
                        cmd.push(format!("--sub-file={su}"));
                    }
                }
            }
            MpvMode::YoutubeYtdl {
                ytdlp_path,
                ytdl_format,
                http_proxy,
                ytdlp_proxy,
                force_android,
            } => {
                let mut ytdl_opts = String::from("socket-timeout=8");
                if let Some(p) = ytdlp_proxy.as_deref().filter(|s| !s.is_empty()) {
                    ytdl_opts.push_str(",proxy=");
                    ytdl_opts.push_str(p);
                }
                if let Some(p) = http_proxy.as_deref().filter(|s| !s.is_empty()) {
                    cmd.push(format!("--http-proxy={p}"));
                }
                if *force_android {
                    ytdl_opts.push_str(",extractor-args=youtube:player_client=android");
                }
                cmd.push(format!("--script-opts=ytdl_hook-ytdl_path={ytdlp_path}"));
                cmd.push(format!("--ytdl-format={ytdl_format}"));
                cmd.push(format!("--ytdl-raw-options={ytdl_opts}"));
            }
        }
        cmd
    }
}

/// IPC 切流命令序列（不含传输与等待）：标题 → loadfile → audio-add。
pub fn ipc_loadfile_cmds(
    video_url: &str,
    audio_url: Option<&str>,
    title: &str,
) -> Vec<Vec<String>> {
    let mut cmds = vec![
        vec![
            "set_property".into(),
            "force-media-title".into(),
            sanitize_title(title),
        ],
        vec!["loadfile".into(), video_url.into(), "replace".into()],
    ];
    if let Some(audio) = audio_url.filter(|s| !s.is_empty()) {
        cmds.push(vec!["audio-add".into(), audio.into(), "select".into()]);
    }
    cmds
}

/// 判断是否为 mpv 实时播放进度行（`V:` / `AV:` / `A:`），对照 `_drain_mpv_output` L2278。
pub fn is_mpv_progress_line(trimmed: &str) -> bool {
    trimmed.starts_with("V:") || trimmed.starts_with("AV:") || trimmed.starts_with("A:")
}

/// 过滤空行与进度行，仅保留末尾最多 `max_len` 条有效输出（对照 `deque(maxlen=50)`）。
pub fn collect_mpv_tail_lines<S: AsRef<str>>(lines: &[S], max_len: usize) -> Vec<String> {
    let filtered: Vec<String> = lines
        .iter()
        .map(|s| s.as_ref().trim())
        .filter(|s| !s.is_empty() && !is_mpv_progress_line(s))
        .map(ToString::to_string)
        .collect();
    if filtered.len() > max_len {
        filtered[filtered.len() - max_len..].to_vec()
    } else {
        filtered
    }
}

/// 从输出尾部提取包含早期错误关键字的行（对照 `_drain_mpv_output` L2288-L2291）。
pub fn filter_mpv_error_lines<S: AsRef<str>>(tail: &[S]) -> Vec<String> {
    tail.iter()
        .map(|s| s.as_ref())
        .filter(|x| EARLY_ERROR_KEYWORDS.iter().any(|k| x.contains(k)))
        .map(ToString::to_string)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyExitReport {
    pub code_str: String,
    pub err_lines: Vec<String>,
    pub summary: String,
}

/// 脱敏日志与报错文本中的敏感信息：
/// - 任意 URL（含 `http://` / `https://` 等 `<scheme>://`）从 `?` 起整段替换至空白或引号为止
///   （贪婪吞掉逗号、分号、`&` 等，防止 B 站/CDN 签名查询串泄漏）。
/// - `SESSDATA=`（大小写不敏感）后的凭证值替换为 `<redacted>`（遇空白、`;`、`,`、`&`、引号停止）。
pub fn redact_sensitive_text(input: &str) -> String {
    let url_redacted = redact_url_queries(input);
    redact_sessdata_values(&url_redacted)
}

fn is_scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

fn is_url_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'')
}

fn redact_url_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i..].starts_with(b"://") {
            // 确认前面存在合法 URL scheme
            let mut s = out.len();
            while s > 0 && is_scheme_char(out.as_bytes()[s - 1]) {
                s -= 1;
            }
            let has_scheme = s < out.len() && out.as_bytes()[s].is_ascii_alphabetic();
            out.push_str("://");
            i += 3;
            if has_scheme {
                while i < bytes.len() {
                    let ch = input[i..].chars().next().unwrap();
                    if is_url_terminator(ch) {
                        break;
                    }
                    if ch == '?' {
                        out.push_str("?<redacted>");
                        i += 1;
                        while i < bytes.len() {
                            let qc = input[i..].chars().next().unwrap();
                            if is_url_terminator(qc) {
                                break;
                            }
                            i += qc.len_utf8();
                        }
                        break;
                    }
                    out.push(ch);
                    i += ch.len_utf8();
                }
                continue;
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_sessdata_values(input: &str) -> String {
    const NEEDLE: &[u8] = b"sessdata=";
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if i + NEEDLE.len() <= bytes.len()
            && bytes[i..i + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE)
        {
            out.push_str(&input[i..i + NEEDLE.len()]);
            out.push_str("<redacted>");
            i += NEEDLE.len();
            while i < bytes.len() {
                let ch = input[i..].chars().next().unwrap();
                if ch.is_whitespace() || matches!(ch, ';' | ',' | '&' | '"' | '\'') {
                    break;
                }
                i += ch.len_utf8();
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 脱敏代理 URL 中的 `user:pass@` 凭据与查询串（无凭据时原样保留）。
pub fn redact_proxy_url(url: &str) -> String {
    let redacted = if let Some(scheme_pos) = url.find("://") {
        let rest_start = scheme_pos + 3;
        let rest = &url[rest_start..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            format!("{}***{}", &url[..rest_start], &rest[at_pos..])
        } else {
            url.to_string()
        }
    } else {
        url.to_string()
    };
    redact_sensitive_text(&redacted)
}

/// 对照 `_drain_mpv_output` L2286-L2300：评估 mpv 退出是否属于起播早期加载失败并生成摘要。
///
/// 返回 `None` 的情况：
/// - `exit_code == 0`（正常退出）
/// - `elapsed_secs >= 30.0`（超出起播早期窗口）
/// - 无错误行且已出现 `VO:`（已正常出画面，多为外部强关窗口）
///
/// 输出行在写入报告前统一脱敏，避免签名直链查询串与 `SESSDATA` 外泄。
pub fn format_early_exit_report<S: AsRef<str>>(
    raw_lines: &[S],
    exit_code: i64,
    elapsed_secs: f64,
) -> Option<EarlyExitReport> {
    if exit_code == 0 || elapsed_secs >= MPV_EARLY_EXIT_WINDOW_SECS {
        return None;
    }
    let tail = collect_mpv_tail_lines(raw_lines, MPV_OUTPUT_TAIL_MAX);
    let err_lines: Vec<String> = filter_mpv_error_lines(&tail)
        .into_iter()
        .map(|s| redact_sensitive_text(&s))
        .collect();
    if err_lines.is_empty() && tail.iter().any(|x| x.starts_with("VO:")) {
        return None;
    }
    let code_str = if exit_code > 255 {
        format!("0x{:08X}", exit_code as u64)
    } else {
        exit_code.to_string()
    };
    let tail_redacted: Vec<String>;
    let source: &[String] = if !err_lines.is_empty() {
        &err_lines
    } else {
        tail_redacted = tail.iter().map(|s| redact_sensitive_text(s)).collect();
        &tail_redacted
    };
    let start = source.len().saturating_sub(3);
    let joined = source[start..].join("\n        ");
    let summary: String = joined.chars().take(MPV_SUMMARY_MAX_CHARS).collect();
    Some(EarlyExitReport {
        code_str,
        err_lines,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(mode: MpvMode) -> MpvLaunch {
        MpvLaunch {
            player: "mpv.exe".into(),
            url: "https://cdn/video.m4s".into(),
            title: "标题".into(),
            config_dir: "mpv-portable/portable_config".into(),
            ipc: IPC_PIPE.into(),
            log_file: None,
            lua_script: None,
            extra_scripts: Vec::new(),
            mode,
        }
    }

    #[test]
    fn bili_cmd_headers_no_cookie_file() {
        let mut l = base(MpvMode::BiliDirect {
            sessdata: "abc%2Cdef".into(),
            audio_url: Some("https://cdn/audio.m4s".into()),
        });
        l.lua_script = Some("bili-ipc.lua".into());
        let cmd = l.build_cmd();
        assert_eq!(cmd[0], "mpv.exe");
        assert!(cmd.contains(&"--force-media-title=标题".to_string()));
        assert!(cmd.iter().any(|a| a.starts_with(
            "--http-header-fields=Referer: https://www.bilibili.com,Cookie: SESSDATA=abc%2Cdef"
        )));
        assert!(cmd.contains(&"--audio-file=https://cdn/audio.m4s".to_string()));
        assert!(cmd.contains(&"--script=bili-ipc.lua".to_string()));
        // 红线：不出现 cookie 文件、不出现 log-file（发布版静默）
        assert!(!cmd
            .iter()
            .any(|a| a.contains("cookies-file") || a.contains("log-file")));
    }

    #[test]
    fn extra_scripts_are_explicit_and_deduplicated() {
        let mut l = base(MpvMode::default());
        l.lua_script = Some("bili-ipc.lua".into());
        // 重复的 mpris、空串、和 lua 撞车的都只该出现一次/不出现
        l.extra_scripts = vec![
            "/usr/lib/mpv-mpris/mpris.so".into(),
            "/usr/lib/mpv-mpris/mpris.so".into(),
            String::new(),
            "bili-ipc.lua".into(),
        ];
        let cmd = l.build_cmd();
        assert_eq!(
            cmd.iter()
                .filter(|a| *a == "--script=/usr/lib/mpv-mpris/mpris.so")
                .count(),
            1
        );
        assert_eq!(cmd.iter().filter(|a| a.starts_with("--script=")).count(), 2);
        // 没装插件时命令行和以前一模一样（Windows 走的就是这条）
        let plain = base(MpvMode::default());
        assert!(!plain.build_cmd().iter().any(|a| a.starts_with("--script=")));
    }

    #[test]
    fn yt_direct_sanitizes_headers_and_redlines() {
        let l = base(MpvMode::YoutubeDirect {
            http_proxy: Some("http://127.0.0.1:7890".into()),
            http_headers: vec![
                (
                    "User-Agent".into(),
                    "Mozilla/5.0 (Win64; x64) Foo, Bar\r\nInjected".into(),
                ),
                ("Host".into(), "rr1.googlevideo.com".into()),
                ("Range".into(), "bytes=0-100".into()),
                ("Content-Length".into(), "123".into()),
                ("Accept-Encoding".into(), "gzip, deflate".into()),
                ("Accept-Language".into(), "en-US,en;q=0.9".into()),
                ("Accept".into(), "*/*\r\n".into()),
                ("X-Trace".into(), "ok\nval".into()),
                ("".into(), "ignored".into()),
            ],
            audio_url: Some("https://cdn.example/opus".into()),
            sub_urls: vec![
                "https://cdn.example/zh.vtt".into(),
                String::new(),
                "https://cdn.example/en.vtt".into(),
            ],
        });
        let cmd = l.build_cmd();
        assert!(cmd.contains(&"--http-proxy=http://127.0.0.1:7890".to_string()));
        assert!(cmd.contains(&"--user-agent=Mozilla/5.0 (Win64; x64) Foo, BarInjected".to_string()));
        assert!(cmd.contains(&"--http-header-fields=Accept: */*,X-Trace: okval".to_string()));
        assert!(cmd.contains(&"--audio-file=https://cdn.example/opus".to_string()));
        assert!(cmd.contains(&"--sub-file=https://cdn.example/zh.vtt".to_string()));
        assert!(cmd.contains(&"--sub-file=https://cdn.example/en.vtt".to_string()));
        assert!(!cmd
            .iter()
            .any(|a| a.contains("cookies-file") || a.contains("log-file") || a.contains("Host:")));
    }

    #[test]
    fn yt_fallback_mode_options_and_android_flag() {
        let l = base(MpvMode::YoutubeYtdl {
            ytdlp_path: "mpv-portable/yt-dlp.exe".into(),
            ytdl_format: "bestvideo[width<=1920][height<=1920]+bestaudio/best".into(),
            http_proxy: Some("http://127.0.0.1:7890".into()),
            ytdlp_proxy: Some("socks5://127.0.0.1:1080".into()),
            force_android: true,
        });
        let cmd = l.build_cmd();
        assert!(cmd.contains(&"--http-proxy=http://127.0.0.1:7890".to_string()));
        assert!(
            cmd.contains(&"--script-opts=ytdl_hook-ytdl_path=mpv-portable/yt-dlp.exe".to_string())
        );
        assert!(cmd.contains(
            &"--ytdl-format=bestvideo[width<=1920][height<=1920]+bestaudio/best".to_string()
        ));
        assert!(cmd.contains(
            &"--ytdl-raw-options=socket-timeout=8,proxy=socks5://127.0.0.1:1080,extractor-args=youtube:player_client=android".to_string()
        ));
        assert!(!cmd
            .iter()
            .any(|a| a.contains("cookies-file") || a.contains("log-file")));
    }

    #[test]
    fn early_exit_filter_behavior() {
        let lines = [
            "Playing: https://youtu.be/abc",
            "V: 00:00:01 / 00:05:00",
            "AV: 00:00:02 / 00:05:00",
            "A: 00:00:02 / 00:05:00",
            "[ytdl_hook] ERROR: Sign in to confirm you're not a bot",
            "Failed to recognize file format.",
        ];
        let rep = format_early_exit_report(&lines, 2, 4.5).unwrap();
        assert_eq!(rep.code_str, "2");
        assert_eq!(rep.err_lines.len(), 2);
        assert!(rep.summary.contains("ERROR: Sign in"));

        // 正常退出或超过 30 秒不报
        assert!(format_early_exit_report(&lines, 0, 4.5).is_none());
        assert!(format_early_exit_report(&lines, 2, 30.0).is_none());

        // 已出画面且无错误行不误报
        let ok_vo = ["Playing: x", "VO: [gpu-next] 1920x1080 nv12"];
        assert!(format_early_exit_report(&ok_vo, 1, 5.0).is_none());

        // 退出码 > 255 按 0x%08X 格式化
        let crash = format_early_exit_report(&["Cannot open file"], 0xC000_0005, 1.0).unwrap();
        assert_eq!(crash.code_str, "0xC0000005");

        // 多字节中文超 400 字符安全截断，且 tail 上限 50 条
        let long_err = format!("ERROR: {}", "错".repeat(500));
        let mut many: Vec<String> = (0..60).map(|i| format!("info {i}")).collect();
        many.push(long_err);
        let tail = collect_mpv_tail_lines(&many, MPV_OUTPUT_TAIL_MAX);
        assert_eq!(tail.len(), 50);
        let rep2 = format_early_exit_report(&many, 2, 1.0).unwrap();
        assert_eq!(rep2.summary.chars().count(), 400);
    }

    #[test]
    fn sanitize_yt_headers_empty_ua_and_mixed_case_hop_by_hop() {
        let (ua, extra) = sanitize_yt_headers(&[
            ("USER-AGENT".into(), "\r\n".into()),
            ("hOsT".into(), "example.com".into()),
            ("RaNgE".into(), "bytes=0-1".into()),
            ("X-Empty".into(), String::new()),
            ("X-Comma".into(), "a,b".into()),
        ]);
        assert_eq!(ua, None);
        assert_eq!(extra, vec!["X-Empty: "]);
    }

    #[test]
    fn ipc_cmds_and_title_sanitize() {
        assert_eq!(sanitize_title("a,b"), "a，b");
        let cmds = ipc_loadfile_cmds("https://v", Some("https://a"), "t,1");
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0][2], "t，1");
        assert_eq!(cmds[1], vec!["loadfile", "https://v", "replace"]);
        assert_eq!(cmds[2], vec!["audio-add", "https://a", "select"]);
        assert_eq!(ipc_loadfile_cmds("https://v", None, "t").len(), 2);
    }

    #[test]
    fn empty_sessdata_does_not_emit_bili_headers() {
        let l = base(MpvMode::BiliDirect {
            sessdata: String::new(),
            audio_url: Some(String::new()),
        });
        let cmd = l.build_cmd();
        assert!(!cmd
            .iter()
            .any(|a| a.contains("SESSDATA=") || a.contains("--audio-file=")));
    }

    #[test]
    fn redact_sensitive_text_and_early_exit_report() {
        let lines = [
            "Failed to open https://xy123.bilivideo.com/upgcxcode/video.m4s?e=123,456&upsig=TOP_SECRET&trid=999",
            "ERROR: bad header \"https://cdn.example/a?sig=XYZ,ABC&foo=1\" Cookie: SESSDATA=FAKE%2CSECRET%2C1; buvid3=OK",
            "Failed sessdata=lower_secret,other=1",
        ];
        let rep = format_early_exit_report(&lines, 2, 3.0).unwrap();
        for forbidden in [
            "TOP_SECRET",
            "XYZ",
            "ABC",
            "FAKE%2CSECRET%2C1",
            "lower_secret",
            "123,456",
        ] {
            assert!(
                !rep.summary.contains(forbidden),
                "summary leaked {forbidden}: {}",
                rep.summary
            );
            assert!(
                !rep.err_lines.iter().any(|l| l.contains(forbidden)),
                "err_lines leaked {forbidden}: {:?}",
                rep.err_lines
            );
        }
        assert!(rep
            .summary
            .contains("https://xy123.bilivideo.com/upgcxcode/video.m4s?<redacted>"));
        assert!(rep.summary.contains("SESSDATA=<redacted>; buvid3=OK"));
        assert!(rep.summary.contains("sessdata=<redacted>,other=1"));

        // 无错误关键字的 fallback tail 也必须脱敏
        let tail_only = ["opening https://cdn.example/v?upsig=TAIL_SECRET,1&e=2"];
        let rep_tail = format_early_exit_report(&tail_only, 1, 2.0).unwrap();
        assert!(!rep_tail.summary.contains("TAIL_SECRET"));
        assert!(rep_tail
            .summary
            .contains("https://cdn.example/v?<redacted>"));
    }

    #[test]
    fn redact_proxy_url_strips_userinfo_and_query() {
        assert_eq!(
            redact_proxy_url("http://user:pass@127.0.0.1:7890"),
            "http://***@127.0.0.1:7890"
        );
        assert_eq!(
            redact_proxy_url("socks5://admin:p@ssword@proxy.local:1080/path?tok=secret"),
            "socks5://***@proxy.local:1080/path?<redacted>"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
    }
}
