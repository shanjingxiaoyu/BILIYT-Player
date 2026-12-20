//! `login` 子命令：接 `biliyt_net::BiliQrTransport` 与 `biliyt_core::qr::QrLogin`。
//! 全程绝不向 stdout/stderr 回显 SESSDATA。

use crate::cli::LoginArgs;
use biliyt_core::qr::{
    PollOutcome, QrLogin, QrTransport, STATUS_SCANNED, STATUS_SUCCESS, STATUS_WAIT_SCAN,
};
use biliyt_net::{BiliQrConfig, BiliQrTransport};
use biliyt_runtime::env_store::{resolve_env_path, save_sessdata, validate_loopback_base_url};
use std::env;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// 核心登录循环（可注入任意 `QrTransport` 便于单测与 mock 验收）。
pub fn execute_qr_login<T: QrTransport>(
    transport: T,
    env_path: &Path,
    timeout: Duration,
    poll_interval: Duration,
    out: &mut impl std::io::Write,
) -> Result<(), String> {
    let mut qr = QrLogin::new(transport);
    let _ = writeln!(out, "[*] 正在申请 B 站登录二维码…");
    let qr_url = qr.start()?.to_string();

    let _ = writeln!(out, "[*] {STATUS_WAIT_SCAN}：");
    let _ = writeln!(out, "    登录链接: {qr_url}");
    let _ = writeln!(
        out,
        "    （当前无头 CLI 未引入二维码矩阵渲染依赖，请用支持二维码的工具打开/转换以上链接）"
    );
    let _ = out.flush();

    let deadline = Instant::now() + timeout;
    let mut announced_scanned = false;

    loop {
        if Instant::now() >= deadline {
            return Err("扫码登录超时，请重新运行 biliyt-cli login".into());
        }

        match qr.step() {
            Ok(PollOutcome::Success(sessdata)) => {
                save_sessdata(env_path, &sessdata)
                    .map_err(|e| format!("保存登录态到 {} 失败: {e}", env_path.display()))?;
                let _ = writeln!(out, "[+] {STATUS_SUCCESS}");
                let _ = writeln!(
                    out,
                    "[+] 扫码登录成功，SESSDATA 已保存到 {}（不回显凭证）。",
                    env_path.display()
                );
                return Ok(());
            }
            Ok(PollOutcome::Expired) => {
                return Err("二维码已失效，请重新运行 biliyt-cli login".into());
            }
            Ok(PollOutcome::MissingSessdata) => {
                return Err("登录成功但未解析到 SESSDATA，请重试。".into());
            }
            Ok(PollOutcome::ScannedWaiting) => {
                if !announced_scanned {
                    let _ = writeln!(out, "[*] {STATUS_SCANNED}");
                    let _ = out.flush();
                    announced_scanned = true;
                }
            }
            Ok(PollOutcome::NotScanned) | Ok(PollOutcome::Unknown(_)) => {}
            Err(e) => {
                let _ = writeln!(out, "[!] poll 请求失败: {e}，重试…");
                let _ = out.flush();
            }
        }

        if Instant::now() >= deadline {
            return Err("扫码登录超时，请重新运行 biliyt-cli login".into());
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        let sleep_dur = poll_interval.min(remain);
        if !sleep_dur.is_zero() {
            thread::sleep(sleep_dur);
        }
    }
}

pub fn run_login(args: &LoginArgs) -> i32 {
    let env_path = resolve_env_path(args.env_path.as_deref());
    let mut cfg = BiliQrConfig::default();
    if let Some(base) = args
        .passport_base
        .clone()
        .or_else(|| env::var("BILIYT_PASSPORT_BASE").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        match validate_loopback_base_url(&base, "BILIYT_PASSPORT_BASE/--passport-base") {
            Ok(valid) => cfg.base_url = valid,
            Err(msg) => {
                eprintln!("[!] {msg}");
                return 1;
            }
        }
    }

    let transport = match BiliQrTransport::new(cfg) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[!] {e}");
            return 1;
        }
    };

    let mut stdout = std::io::stdout().lock();
    match execute_qr_login(
        transport,
        &env_path,
        Duration::from_secs(args.timeout_secs),
        Duration::from_millis(args.poll_interval_ms),
        &mut stdout,
    ) {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("[!] {msg}");
            1
        }
    }
}
