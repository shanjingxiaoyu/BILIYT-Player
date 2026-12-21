//! `probe-device` 子命令：委托 `biliyt-runtime::probe`（Linux / Windows 走平台层，其余平台降级回退）。

use biliyt_runtime::probe::{format_probe_report, probe_device};

pub fn run_probe_device(force_fallback: bool) -> i32 {
    let report = probe_device(force_fallback);
    print!("{}", format_probe_report(&report));
    0
}
