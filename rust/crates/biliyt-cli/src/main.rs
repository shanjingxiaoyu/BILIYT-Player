//! CLI 程序入口。

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = biliyt_cli::run_with_args(&args);
    std::process::exit(code);
}
