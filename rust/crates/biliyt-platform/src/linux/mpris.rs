//! 发现 mpv 的 MPRIS 插件（`mpv-mpris` 包提供的 `mpris.so`）。
//!
//! 为什么要自己找：本程序启动 mpv 时带 `--config-dir`，mpv 因此不会再看
//! `/etc/mpv/scripts/`，发行版在那里放的软链等于不存在。也就是说用户光
//! `sudo apt install mpv-mpris` 是没用的，媒体键还是控不了我们拉起的 mpv。
//! 2026-12-21 在 Ubuntu 上把 .deb 解到临时目录验过：显式 `--script=<mpris.so>`
//! 之后 session bus 上真出现 `org.mpris.MediaPlayer2.mpv`，Pause/Play 真切状态。
//!
//! 找不到就安静跳过——这是可选增强，缺了只是媒体键没反应，播放本身不受影响。
//! 随包带一份 `.so` 不做：它链接系统 glib，和发行版绑死。

use std::path::{Path, PathBuf};

/// 显式指定 `mpris.so` 路径的环境变量（惯例同 `BILIYT_MPV_PATH`）。
pub const MPRIS_PATH_ENV_VAR: &str = "BILIYT_MPRIS_PATH";

/// 各发行版 `mpv-mpris` 的安装位置，按顺序探测。
///
/// - `/usr/lib/mpv-mpris/mpris.so`：Debian/Ubuntu（2026-12-21 实测 .deb 内容）和
///   Arch 都是这个；
/// - `lib64` 两个变体：Fedora/RHEL 系把私有库放 `/usr/lib64`，包里同时有
///   `/etc/mpv`，但具体落在 `mpv-mpris/` 还是 `mpv/` 没在真机上核到，两个都查；
/// - multiarch 变体：Debian 系其它私有插件常见的位置，留着兜底；
/// - `/usr/local/...`：用户自己 `make install` 的；
/// - `/etc/mpv/scripts/mpris.so` 放最后：它通常是指向上面的软链，前面都 miss
///   时它才可能单独存在（比如用户手工放的）。
pub const MPRIS_PLUGIN_CANDIDATES: &[&str] = &[
    "/usr/lib/mpv-mpris/mpris.so",
    "/usr/lib64/mpv-mpris/mpris.so",
    "/usr/lib64/mpv/mpris.so",
    "/usr/lib/mpv/mpris.so",
    "/usr/lib/x86_64-linux-gnu/mpv-mpris/mpris.so",
    "/usr/lib/x86_64-linux-gnu/mpv/mpris.so",
    "/usr/lib/aarch64-linux-gnu/mpv-mpris/mpris.so",
    "/usr/lib/aarch64-linux-gnu/mpv/mpris.so",
    "/usr/local/lib/mpv-mpris/mpris.so",
    "/usr/local/lib/mpv/mpris.so",
    "/etc/mpv/scripts/mpris.so",
];

/// 纯探测逻辑：显式覆盖优先，否则按候选顺序取第一个存在的文件。
///
/// 覆盖值的语义和 `BILIYT_MPV_PATH` 一致——设了就严格用它，指到不存在的路径
/// 就返回 `None`，不再回落到系统路径。这样用户也能用一个不存在的路径把
/// MPRIS 明确关掉。空串当没设。
pub fn discover_mpris_plugin_from(
    override_path: Option<&str>,
    candidates: &[&str],
    is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(val) = override_path.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(val);
        return is_file(&p).then_some(p);
    }
    candidates.iter().map(PathBuf::from).find(|p| is_file(p))
}

/// 从当前进程环境和真实文件系统探测 `mpris.so`。
pub fn discover_mpris_plugin() -> Option<PathBuf> {
    let over = std::env::var(MPRIS_PATH_ENV_VAR).ok();
    discover_mpris_plugin_from(over.as_deref(), MPRIS_PLUGIN_CANDIDATES, |p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn exists<'a>(paths: &'a [&'a str]) -> impl Fn(&Path) -> bool + 'a {
        let set: HashSet<&str> = paths.iter().copied().collect();
        move |p: &Path| p.to_str().is_some_and(|s| set.contains(s))
    }

    #[test]
    fn override_wins_and_missing_override_does_not_fall_back() {
        let present = ["/opt/my/mpris.so", "/usr/lib/mpv-mpris/mpris.so"];
        assert_eq!(
            discover_mpris_plugin_from(
                Some("/opt/my/mpris.so"),
                MPRIS_PLUGIN_CANDIDATES,
                exists(&present)
            ),
            Some(PathBuf::from("/opt/my/mpris.so"))
        );
        // 设了但不存在 = 明确关掉，绝不偷偷用系统那份
        assert_eq!(
            discover_mpris_plugin_from(
                Some("/nonexistent/mpris.so"),
                MPRIS_PLUGIN_CANDIDATES,
                exists(&present)
            ),
            None
        );
        // 空串当没设
        assert_eq!(
            discover_mpris_plugin_from(Some(""), MPRIS_PLUGIN_CANDIDATES, exists(&present)),
            Some(PathBuf::from("/usr/lib/mpv-mpris/mpris.so"))
        );
    }

    #[test]
    fn candidate_order_is_debian_arch_first_then_lib64_then_etc_symlink() {
        // 全在场时取 Debian/Ubuntu/Arch 的真文件，不取 /etc 软链
        let all: Vec<&str> = MPRIS_PLUGIN_CANDIDATES.to_vec();
        assert_eq!(
            discover_mpris_plugin_from(None, MPRIS_PLUGIN_CANDIDATES, exists(&all)),
            Some(PathBuf::from("/usr/lib/mpv-mpris/mpris.so"))
        );
        assert_eq!(
            discover_mpris_plugin_from(
                None,
                MPRIS_PLUGIN_CANDIDATES,
                exists(&["/usr/lib64/mpv/mpris.so", "/etc/mpv/scripts/mpris.so"])
            ),
            Some(PathBuf::from("/usr/lib64/mpv/mpris.so"))
        );
        assert_eq!(
            discover_mpris_plugin_from(
                None,
                MPRIS_PLUGIN_CANDIDATES,
                exists(&["/etc/mpv/scripts/mpris.so"])
            ),
            Some(PathBuf::from("/etc/mpv/scripts/mpris.so"))
        );
        assert_eq!(
            MPRIS_PLUGIN_CANDIDATES.last().copied(),
            Some("/etc/mpv/scripts/mpris.so")
        );
    }

    #[test]
    fn nothing_installed_is_a_quiet_none() {
        assert_eq!(
            discover_mpris_plugin_from(None, MPRIS_PLUGIN_CANDIDATES, exists(&[])),
            None
        );
    }
}
