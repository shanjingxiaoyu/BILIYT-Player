//! `check-deps` 子命令：委托 `biliyt-runtime::deps` 执行检查，CLI 仅负责输出格式化与退出码。

use crate::cli::CheckDepsArgs;
use biliyt_runtime::deps::{inspect_deps, DepsCheckOptions};

pub fn run_check_deps(args: &CheckDepsArgs) -> i32 {
    let report = inspect_deps(&DepsCheckOptions {
        mpv: args.mpv.clone(),
        ytdlp: args.ytdlp.clone(),
        config_dir: args.config_dir.clone(),
        env_path: args.env_path.clone(),
    });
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
