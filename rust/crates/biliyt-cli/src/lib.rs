//! `biliyt-cli` 无头 CLI 库入口（暴露给集成测试复用）。

pub mod cli;
pub mod config_check;
pub mod config_merge;
pub mod deps;
pub mod env_store;
pub mod login;
pub mod play;
pub mod probe;

use cli::{help_text, parse_args, Command, VERSION};

pub fn run_with_args<S: AsRef<str>>(raw_args: &[S]) -> i32 {
    let cmd = match parse_args(raw_args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[!] 参数错误: {e}");
            return 2;
        }
    };

    match cmd {
        Command::Help => {
            print!("{}", help_text());
            0
        }
        Command::Version => {
            println!("biliyt-cli {VERSION}");
            0
        }
        Command::Play(args) => play::run_play(&args),
        Command::Login(args) => login::run_login(&args),
        Command::ProbeDevice(args) => probe::run_probe_device(args.force_fallback),
        Command::CheckDeps(args) => deps::run_check_deps(&args),
    }
}
