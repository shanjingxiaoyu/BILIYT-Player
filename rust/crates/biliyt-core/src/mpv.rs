//! mpv 参数拼装（最小可编译形态）：对照 `launch_player` 的 B 站直链 cmd 列表与
//! `_ipc_loadfile` 的命令序列。YouTube 自适应选流与 ytdl 参数拼装留待 T05 补齐。
//!
//! 硬约束（原项目 AGENTS.md）：凭证绝不落盘，SESSDATA 只走
//! `--http-header-fields` 直传；发布版静默，`--log-file` 仅开发态
//! （会把含 Cookie 的完整命令行写盘）。进程拉起/IPC 传输属平台层。

pub const REFERER: &str = "https://www.bilibili.com";
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";
/// Windows 命名管道 IPC 地址（mpv input-ipc-server 不支持 tcp:// 前缀）。
pub const IPC_PIPE: &str = r"\\.\pipe\bili-mpv-ipc";

/// 标题清洗：逗号换中文逗号（IPC set_property 显示安全）。
pub fn sanitize_title(title: &str) -> String {
    title.replace(',', "，")
}

#[derive(Debug, Clone, Default)]
pub struct MpvLaunch {
    pub player: String,
    pub url: String,
    pub title: String,
    pub config_dir: String,
    pub ipc: String,
    /// 仅开发态 Some（发布版静默，防 Cookie 随命令行落盘）。
    pub log_file: Option<String>,
    /// bili-ipc.lua 路径；组装层确认文件存在才填，缺失则切集键静默失效。
    pub lua_script: Option<String>,
    /// Some = B 站 CDN 直链模式；None = 非 B 站直链模式（YouTube 分支留待 T05）。
    pub sessdata: Option<String>,
    pub audio_url: Option<String>,
}

impl MpvLaunch {
    /// 组装 mpv 启动命令行（阶段 1A 实装 B 站直链分支；YouTube 分支留待 T05 补齐）。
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

        // 空串按原版 falsy 处理：仅非空 sessdata 走 B 站直链分支
        if let Some(sessdata) = self.sessdata.as_deref().filter(|s| !s.is_empty()) {
            // SESSDATA 是 URL 编码的（逗号为 %2C），不会破坏 mpv 按逗号切分头部
            cmd.push(format!(
                "--http-header-fields=Referer: {REFERER},Cookie: SESSDATA={sessdata}"
            ));
            cmd.push(format!("--user-agent={UA}"));
            if let Some(audio) = self.audio_url.as_deref().filter(|s| !s.is_empty()) {
                cmd.push(format!("--audio-file={audio}"));
            }
        }
        cmd
    }
}

/// IPC 切流命令序列（不含传输与等待）：标题 → loadfile → audio-add。
/// 实测：audio-file 非可写 property、loadfile options 不生效，
/// `audio-add <url> select` 是唯一运行时挂音轨途径；组装层须在
/// loadfile 后等约 1s 并核对 gen 再发 audio-add（防旧音轨挂新视频）。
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

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> MpvLaunch {
        MpvLaunch {
            player: "mpv.exe".into(),
            url: "https://cdn/video.m4s".into(),
            title: "标题".into(),
            config_dir: "mpv-portable/portable_config".into(),
            ipc: IPC_PIPE.into(),
            ..Default::default()
        }
    }

    #[test]
    fn bili_cmd_headers_no_cookie_file() {
        let mut l = base();
        l.sessdata = Some("abc%2Cdef".into());
        l.audio_url = Some("https://cdn/audio.m4s".into());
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
        let mut l = base();
        l.sessdata = Some(String::new());
        l.audio_url = Some(String::new());
        let cmd = l.build_cmd();
        assert!(!cmd
            .iter()
            .any(|a| a.contains("SESSDATA=") || a.contains("--audio-file=")));
    }
}
