//! 跨平台通用协调器：时间源抽象、旧 mpv 三步清退、管道就绪验证、单实例启动协调、
//! 剧集切集并发代次锁（复用 `biliyt_core::episode::EpisodeState`）与 mpv IPC 事件监听。
//!
//! 本模块完全平台无关，只依赖 `biliyt-core` 与 [`crate::traits`]，不打印任何标准输出/错误输出，
//! 所有执行结果均通过结构化返回值交由调用方（GUI / CLI）决定日志与用户提示。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use biliyt_core::episode::{mpv_event_action_json, Episode, EpisodeState, SwitchError};
use biliyt_core::link::ProtocolLaunch;
use biliyt_core::mpv::ipc_loadfile_cmds;
use serde_json::Value;

use crate::ipc::{validate_http_url, ActivationMessage};
use crate::traits::{
    filter_owned_mpv_pids, paths_match_executable, MpvCommand, MpvEventRead, MpvEventStream,
    MpvIpc, PlatformResult, ProcessGuard, SingleInstance, SingleInstanceListener,
    SingleInstanceOutcome, WorkerHandle,
};

/// `observe_property` 订阅 `eof-reached` 使用的固定整数 ID（对照 legacy 与 core）。
pub const EOF_OBSERVE_ID: i64 = 2;

// ============================================================================
// 可注入时间源与超时配置
// ============================================================================

/// 单调时钟与休眠抽象（供超时轮询、音轨等待与 IPC 重连注入，测试可零真实等待）。
pub trait Clock: Send + Sync {
    /// 返回自时钟起点以来的单调递增时长（仅用于差值计算）。
    fn now(&self) -> Duration;

    /// 休眠指定时长。
    fn sleep(&self, dur: Duration);
}

/// 基于 `std::time::Instant` 与 `std::thread::sleep` 的系统单调时钟。
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep(&self, dur: Duration) {
        thread::sleep(dur);
    }
}

/// 协调器各项超时与轮询间隔配置（默认值全部对齐 legacy 实测参数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorTimeouts {
    /// 清退旧 mpv：发 `quit` 后等待管道释放的总超时（默认 4s）。
    pub quit_wait_pipe_gone: Duration,
    /// 清退旧 mpv：等待管道释放的轮询间隔（默认 150ms）。
    pub pipe_gone_poll_interval: Duration,
    /// 清退旧 mpv：强杀匹配进程后再次等待管道释放的超时（默认 2s）。
    pub force_kill_wait_pipe_gone: Duration,
    /// 清退旧 mpv：对跟踪进程发 terminate 后等待退出的超时（默认 1s）。
    pub tracked_terminate_wait: Duration,
    /// 清退旧 mpv：跟踪进程收尾后补等管道释放的超时（默认 1s）。
    pub tracked_wait_pipe_gone: Duration,
    /// 起播后：等待新 mpv 管道建立的总超时（默认 4s）。
    pub pipe_ready_timeout: Duration,
    /// 起播后：轮询新 mpv 管道就绪的间隔（默认 200ms）。
    pub pipe_ready_poll_interval: Duration,
    /// 切集：`loadfile` 成功后挂 `audio-add` 前的等待时长（默认 1s，红线 1）。
    pub audio_add_delay: Duration,
    /// IPC 事件监听：连不上或断开后的重连等待间隔（默认 1.5s）。
    pub ipc_reconnect_interval: Duration,
    /// 单次 IPC 端点探测超时（默认 200ms）。
    pub ipc_probe_timeout: Duration,
    /// 单次 IPC 命令发送超时（默认 2s）。
    pub ipc_send_timeout: Duration,
    /// 建立 IPC 事件订阅长连接的超时（默认 3s）。
    pub ipc_connect_timeout: Duration,
}

impl Default for CoordinatorTimeouts {
    fn default() -> Self {
        Self {
            quit_wait_pipe_gone: Duration::from_secs(4),
            pipe_gone_poll_interval: Duration::from_millis(150),
            force_kill_wait_pipe_gone: Duration::from_secs(2),
            tracked_terminate_wait: Duration::from_secs(1),
            tracked_wait_pipe_gone: Duration::from_secs(1),
            pipe_ready_timeout: Duration::from_secs(4),
            pipe_ready_poll_interval: Duration::from_millis(200),
            audio_add_delay: Duration::from_secs(1),
            ipc_reconnect_interval: Duration::from_millis(1500),
            ipc_probe_timeout: Duration::from_millis(200),
            ipc_send_timeout: Duration::from_secs(2),
            ipc_connect_timeout: Duration::from_secs(3),
        }
    }
}

// ============================================================================
// 钉子①：旧 mpv 三步清退与管道就绪验证
// ============================================================================

/// 调用方跟踪中的旧 mpv 进程收尾状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedProcessOutcome {
    /// 未传入跟踪进程 PID。
    None,
    /// 跟踪进程已自行退出（未出现在候选 mpv 列表中，或在管道清退阶段已退出）。
    AlreadyExited { pid: u32 },
    /// 跟踪 PID 在候选列表中但路径不匹配、无法获取路径，或枚举候选进程失败：
    /// 为防止 PID 复用误杀其他程序，已跳过 terminate 与 force_kill 并记录告警。
    SkippedUnverified { pid: u32, reason: String },
    /// 经路径安全绳核实后，温和终止（terminate）在超时内退出。
    Terminated { pid: u32 },
    /// 经路径安全绳核实后，温和终止超时并执行强杀（force kill）。
    ForceKilled { pid: u32 },
    /// 查询已核实跟踪进程存活状态失败。
    CheckFailed { pid: u32 },
}

/// 旧 mpv 三步清退详细报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictReport {
    /// IPC 端点最终是否已释放；`false` 表示新 mpv 拿不到管道，切集/连播会静默失效，调用方必须提示用户。
    pub released: bool,
    /// 清退开始时 IPC 端点是否正被占用。
    pub pipe_initially_occupied: bool,
    /// 是否向旧 mpv 发送了优雅退出命令 `["quit"]`（可释放独占音频设备）。
    pub quit_sent: bool,
    /// 通过路径安全绳校验并执行强杀的本软件 mpv PID 列表。
    pub force_killed_pids: Vec<u32>,
    /// 候选进程中被安全绳跳过的数量（路径不匹配独立 mpv 或无法获取路径）。
    pub skipped_foreign_count: usize,
    /// 跟踪中 mpv 进程的收尾结果。
    pub tracked_outcome: TrackedProcessOutcome,
    /// 被清退的 IPC 端点名称。
    pub endpoint: String,
    /// 清退期间遇到的非致命告警信息。
    pub warnings: Vec<String>,
}

/// 新 mpv 起播后管道就绪验证结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeReadyResult {
    /// IPC 端点是否在超时内成功建立。
    pub ready: bool,
    /// 实际探测次数。
    pub attempts: usize,
    /// 总耗时（按注入时钟计算）。
    pub elapsed: Duration,
    /// 被验证的 IPC 端点名称。
    pub endpoint: String,
}

fn wait_pipe_gone(
    ipc: &dyn MpvIpc,
    clock: &dyn Clock,
    timeout: Duration,
    poll_interval: Duration,
    probe_timeout: Duration,
) -> bool {
    let start = clock.now();
    loop {
        if matches!(ipc.probe_endpoint(probe_timeout), Ok(false)) {
            return true;
        }
        let elapsed = clock.now().saturating_sub(start);
        if elapsed >= timeout {
            return false;
        }
        let remaining = timeout.saturating_sub(elapsed);
        clock.sleep(poll_interval.min(remaining));
    }
}

fn wait_pid_exit(
    guard: &dyn ProcessGuard,
    pid: u32,
    clock: &dyn Clock,
    timeout: Duration,
    poll_interval: Duration,
) -> bool {
    let start = clock.now();
    loop {
        if matches!(guard.is_pid_alive(pid), Ok(false)) {
            return true;
        }
        let elapsed = clock.now().saturating_sub(start);
        if elapsed >= timeout {
            return false;
        }
        let remaining = timeout.saturating_sub(elapsed);
        clock.sleep(poll_interval.min(remaining));
    }
}

/// 新播放前清退旧 mpv（含上次关闭工具后留下的孤儿实例），对照 legacy `_quit_previous_mpv`（红线 13）。
///
/// 三步顺序：
/// 1. 探测 IPC 端点是否被占：未占直接视为已释放，不发 `quit`、不杀进程；
/// 2. 已占则发 `["quit"]`（优雅退出可释放独占音频设备），轮询等待管道释放至 `quit_wait_pipe_gone`；
/// 3. 仍被占则枚举候选进程，仅对通过 [`filter_owned_mpv_pids`] 路径安全绳的本软件 mpv 执行强杀，
///    再等待管道释放至 `force_kill_wait_pipe_gone`。
///
/// 跟踪进程兜底（防 PID 复用误杀）：若调用方传入 `tracked_pid`，必须先经
/// `guard.list_candidate_processes()` 核实——PID 不在候选列表中按 `AlreadyExited` 处理；
/// PID 存在但可执行路径不匹配本软件播放器、无法获取路径，或枚举本身失败，一律跳过不杀并返回
/// [`TrackedProcessOutcome::SkippedUnverified`] + 记告警；仅当路径精确匹配本软件播放器且存活时，
/// 才执行温和 `terminate` → 等待 `tracked_terminate_wait` → 超时仍存活再 `force_kill`。
///
/// **路径规范化约定**：调用方应尽量传入规范化（如已展开符号链接）后的 `expected_player` 路径，
/// 后端上报 `ProcessInfo.exe_path` 时也应尽量规范化，否则符号链接差异会让安全绳漏认本软件 mpv。
///
/// **调用方前置契约（对照 legacy L1291-1295）**：调用本函数前，调用方**必须先把自身持有的当前 mpv
/// 跟踪引用摘除/清空**，再将旧 PID 传入 `tracked_pid`；否则本函数主动清退（含强杀）造成的非 0 退出
/// 会被后台输出监控线程误报为「mpv 加载失败退出」。
pub fn evict_previous_mpv(
    ipc: &dyn MpvIpc,
    guard: &dyn ProcessGuard,
    expected_player: &Path,
    tracked_pid: Option<u32>,
    clock: &dyn Clock,
    timeouts: &CoordinatorTimeouts,
) -> EvictReport {
    let endpoint = ipc.endpoint().to_string();
    let mut warnings = Vec::new();
    let mut pipe_initially_occupied = false;
    let mut quit_sent = false;
    let mut force_killed_pids = Vec::new();
    let mut skipped_foreign_count = 0usize;

    let mut released = match ipc.probe_endpoint(timeouts.ipc_probe_timeout) {
        Ok(true) => {
            pipe_initially_occupied = true;
            match ipc.send_command(&MpvCommand::quit(), timeouts.ipc_send_timeout) {
                Ok(()) => quit_sent = true,
                Err(err) => warnings.push(format!("向旧 mpv 发送 quit 命令失败: {err}")),
            }

            let mut pipe_free = wait_pipe_gone(
                ipc,
                clock,
                timeouts.quit_wait_pipe_gone,
                timeouts.pipe_gone_poll_interval,
                timeouts.ipc_probe_timeout,
            );

            if !pipe_free {
                match guard.list_candidate_processes() {
                    Ok(candidates) => {
                        let owned = filter_owned_mpv_pids(
                            &candidates,
                            expected_player,
                            guard.path_case_sensitive(),
                        );
                        skipped_foreign_count = candidates.len().saturating_sub(owned.len());
                        for pid in owned {
                            match guard.force_kill_pid(pid) {
                                Ok(()) => force_killed_pids.push(pid),
                                Err(err) => {
                                    warnings.push(format!("强杀残留 mpv (pid={pid}) 失败: {err}"));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warnings.push(format!("枚举候选 mpv 进程失败: {err}"));
                    }
                }
                pipe_free = wait_pipe_gone(
                    ipc,
                    clock,
                    timeouts.force_kill_wait_pipe_gone,
                    timeouts.pipe_gone_poll_interval,
                    timeouts.ipc_probe_timeout,
                );
            }
            pipe_free
        }
        Ok(false) => true,
        Err(err) => {
            warnings.push(format!("探测旧 mpv IPC 端点失败: {err}"));
            false
        }
    };

    let tracked_outcome = match tracked_pid {
        None => TrackedProcessOutcome::None,
        Some(pid) => match guard.list_candidate_processes() {
            Err(err) => {
                let reason = format!("枚举候选进程失败，无法核实跟踪 PID {pid}: {err}");
                warnings.push(reason.clone());
                TrackedProcessOutcome::SkippedUnverified { pid, reason }
            }
            Ok(candidates) => match candidates.iter().find(|info| info.pid == pid) {
                None => TrackedProcessOutcome::AlreadyExited { pid },
                Some(info) => {
                    let verified = info.exe_path.as_deref().is_some_and(|exe| {
                        paths_match_executable(exe, expected_player, guard.path_case_sensitive())
                    });
                    if !verified {
                        let reason = match &info.exe_path {
                            Some(_) => format!(
                                "跟踪 PID {pid} 可执行路径与本软件播放器不匹配（疑似 PID 复用），已跳过终止"
                            ),
                            None => format!(
                                "无法获取跟踪 PID {pid} 的可执行路径，为防误杀已跳过终止"
                            ),
                        };
                        warnings.push(reason.clone());
                        TrackedProcessOutcome::SkippedUnverified { pid, reason }
                    } else {
                        match guard.is_pid_alive(pid) {
                            Ok(false) => TrackedProcessOutcome::AlreadyExited { pid },
                            Ok(true) => {
                                if let Err(err) = guard.terminate_pid(pid) {
                                    warnings
                                        .push(format!("温和终止跟踪 mpv (pid={pid}) 失败: {err}"));
                                }
                                let outcome = if wait_pid_exit(
                                    guard,
                                    pid,
                                    clock,
                                    timeouts.tracked_terminate_wait,
                                    timeouts.pipe_gone_poll_interval,
                                ) {
                                    TrackedProcessOutcome::Terminated { pid }
                                } else {
                                    if let Err(err) = guard.force_kill_pid(pid) {
                                        warnings
                                            .push(format!("强杀跟踪 mpv (pid={pid}) 失败: {err}"));
                                    }
                                    TrackedProcessOutcome::ForceKilled { pid }
                                };
                                if !released {
                                    released = wait_pipe_gone(
                                        ipc,
                                        clock,
                                        timeouts.tracked_wait_pipe_gone,
                                        timeouts.pipe_gone_poll_interval,
                                        timeouts.ipc_probe_timeout,
                                    );
                                }
                                outcome
                            }
                            Err(err) => {
                                warnings
                                    .push(format!("检查跟踪 mpv (pid={pid}) 存活状态失败: {err}"));
                                TrackedProcessOutcome::CheckFailed { pid }
                            }
                        }
                    }
                }
            },
        },
    };

    EvictReport {
        released,
        pipe_initially_occupied,
        quit_sent,
        force_killed_pids,
        skipped_foreign_count,
        tracked_outcome,
        endpoint,
        warnings,
    }
}

/// 起播新 mpv 后验证 IPC 端点是否真正建立（对照 legacy `_wait_pipe_ready`，红线 13）。
///
/// 仅确认进程活着不够：管道未建立时画面照播但切集/自动连播/鼠标交互全废，必须明确探测端点可达。
pub fn wait_pipe_ready(
    ipc: &dyn MpvIpc,
    clock: &dyn Clock,
    timeouts: &CoordinatorTimeouts,
) -> PipeReadyResult {
    let start = clock.now();
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        if matches!(ipc.probe_endpoint(timeouts.ipc_probe_timeout), Ok(true)) {
            return PipeReadyResult {
                ready: true,
                attempts,
                elapsed: clock.now().saturating_sub(start),
                endpoint: ipc.endpoint().to_string(),
            };
        }
        let elapsed = clock.now().saturating_sub(start);
        if elapsed >= timeouts.pipe_ready_timeout {
            return PipeReadyResult {
                ready: false,
                attempts,
                elapsed,
                endpoint: ipc.endpoint().to_string(),
            };
        }
        let remaining = timeouts.pipe_ready_timeout.saturating_sub(elapsed);
        clock.sleep(timeouts.pipe_ready_poll_interval.min(remaining));
    }
}

/// 将旧 mpv 清退失败转为面向用户的中文提示（参考 legacy L2432-2436）；成功释放返回 `None`。
pub fn format_evict_warning(report: &EvictReport) -> Option<String> {
    if report.released {
        return None;
    }
    Some(format!(
        "上一个 mpv 没能清退，{} 仍被占用；新 mpv 可能拿不到 IPC 管道，切集(Ctrl+←/→)、自动连播与鼠标交互会失效，请先手动关闭残留 mpv。",
        report.endpoint
    ))
}

/// 将管道就绪验证超时转为面向用户的中文提示（参考 legacy L2478-2482）；就绪返回 `None`。
pub fn format_pipe_ready_warning(result: &PipeReadyResult) -> Option<String> {
    if result.ready {
        return None;
    }
    Some(format!(
        "mpv 已启动，但 {} 没能建立：切集(Ctrl+←/→)、自动连播、鼠标交互会失效；通常是残留 mpv 占着同名管道，关掉它再复制一次链接即可。",
        result.endpoint
    ))
}

// ============================================================================
// 单实例启动与热唤起协调（绝不触碰剪贴板）
// ============================================================================

/// 进程启动时单实例抢占/转发的协调结果。
#[derive(Debug)]
pub enum StartupAction {
    /// 当前进程成为主实例，持有监听端与可选冷启动唤起参数。
    Primary {
        listener: SingleInstanceListener,
        initial_url: Option<ProtocolLaunch>,
    },
    /// 已有主实例在运行，热唤起消息已通过本机 IPC 转发完毕，当前进程可直接退出。
    Forwarded(ActivationMessage),
}

/// 执行单实例抢占或热唤起转发（仅依赖 [`SingleInstance`]，绝不触碰剪贴板）。
///
/// - 若 `launch` 为 `Some`，会先校验 URL 仅放行 `http(s)://`，并原样保留 `page_paused` 标志；
/// - 成为主实例时返回监听端与校验后的 `initial_url`；
/// - 已有实例在跑时构造 `OpenUrl` 或 `ShowWindow` 经 `SingleInstance::forward_activation` 转发。
pub fn acquire_or_forward_activation(
    instance: &dyn SingleInstance,
    launch: Option<&ProtocolLaunch>,
) -> PlatformResult<StartupAction> {
    let validated = match launch {
        Some(raw) => Some(ProtocolLaunch {
            url: validate_http_url(&raw.url)?,
            page_paused: raw.page_paused,
        }),
        None => None,
    };

    match instance.acquire()? {
        SingleInstanceOutcome::Primary(listener) => Ok(StartupAction::Primary {
            listener,
            initial_url: validated,
        }),
        SingleInstanceOutcome::AlreadyRunning => {
            let msg = match validated {
                Some(launch) => ActivationMessage::OpenUrl {
                    url: launch.url,
                    page_paused: launch.page_paused,
                },
                None => ActivationMessage::ShowWindow,
            };
            instance.forward_activation(&msg)?;
            Ok(StartupAction::Forwarded(msg))
        }
    }
}

// ============================================================================
// mpv IPC 事件解析（复用 core + 补齐 client-message）
// ============================================================================

/// 解析 mpv IPC JSON 事件为切集方向（`+1` 下一集，`-1` 上一集，`None` 忽略）。
///
/// - `property-change`（`id == 2` 且 `data` 严格为布尔 `true`）与 `end-file`（`reason == "eof"`）
///   直接复用 `biliyt_core::episode::mpv_event_action_json`；
/// - `client-message` 的 `["bili-nav", "next" | "prev"]`（来自 `bili-ipc.lua`）在此层解析；
/// - 其余未知事件或参数形状异常一律返回 `None` 且不崩溃。
pub fn parse_mpv_nav_event(ev: &Value) -> Option<i64> {
    if let Some(dir) = mpv_event_action_json(ev) {
        return Some(dir);
    }
    if ev.get("event").and_then(Value::as_str) == Some("client-message") {
        let args = ev.get("args").and_then(Value::as_array)?;
        if args.len() == 2 && args[0].as_str() == Some("bili-nav") {
            return match args[1].as_str() {
                Some("next") => Some(1),
                Some("prev") => Some(-1),
                _ => None,
            };
        }
    }
    None
}

// ============================================================================
// 钉子②：切集并发协调器（复用 EpisodeState<C>）
// ============================================================================

/// 切集取流返回的可播放流信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEpisodeStream {
    /// 视频直链（为空时协调器判定为无可播放流）。
    pub video_url: String,
    /// 可选独立音轨直链（存在且非空时在 `loadfile` 后等待 `audio_add_delay` 再挂轨）。
    pub audio_url: Option<String>,
    /// 视频流描述（供 GUI 日志展示）。
    pub video_desc: String,
    /// 可选音轨描述（供 GUI 日志展示）。
    pub audio_desc: Option<String>,
}

/// 切集取流回调抽象（由调用方注入网络取流逻辑，调用期间不持有剧集状态锁）。
///
/// 已为满足 `Fn(&Episode, Option<&C>) -> Result<ResolvedEpisodeStream, String> + Send + Sync`
/// 的闭包提供默认实现。
pub trait EpisodeStreamResolver<C>: Send + Sync {
    fn resolve(&self, episode: &Episode, ctx: Option<&C>) -> Result<ResolvedEpisodeStream, String>;
}

impl<C, F> EpisodeStreamResolver<C> for F
where
    F: Fn(&Episode, Option<&C>) -> Result<ResolvedEpisodeStream, String> + Send + Sync,
{
    fn resolve(&self, episode: &Episode, ctx: Option<&C>) -> Result<ResolvedEpisodeStream, String> {
        (self)(episode, ctx)
    }
}

/// 代次过期被拦截的具体阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleStage {
    /// 慢速取流返回后、发送 `loadfile` 之前。
    BeforeLoadfile,
    /// `loadfile` 成功后等待音轨挂载期间（已放弃 `audio-add` 且未推进索引）。
    BeforeAudioAdd,
    /// 推进剧集索引 `commit` 之前。
    BeforeCommit,
}

/// 单次切集执行结果（供 GUI/CLI 记录日志与更新状态，库内部不打印）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// 切集成功且索引已推进。
    Switched {
        direction: i64,
        target_index: usize,
        episode: Episode,
        video_desc: String,
        audio_desc: Option<String>,
        audio_attached: bool,
    },
    /// 已有另一次切集正在执行，本次请求非阻塞忽略（不排队，防止连跳两集）。
    BusyIgnored,
    /// 当前无剧集上下文（如 YouTube 或清空状态）。
    NoContext,
    /// 已在开头或末尾，保持原位。
    AtEdge { direction: i64 },
    /// 切集途中发生了新播放（`gen` 递增），旧切集已作废。
    Stale {
        expected_gen: u64,
        current_gen: u64,
        stage: StaleStage,
    },
    /// 取流失败。
    ResolveFailed { episode: Episode, reason: String },
    /// 返回的视频直链为空，无流可播。
    NoPlayableStream { episode: Episode },
    /// 发送 `loadfile` IPC 命令失败（未推进集数、未挂音轨）。
    IpcFailed { episode: Episode, reason: String },
}

/// 剧集状态只读快照（供 GUI 展示或测试断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeSnapshot {
    pub len: usize,
    pub index: i64,
    pub gen: u64,
    pub current: Option<Episode>,
}

/// IPC 监听循环单步执行结果（便于单元测试验证重连、断线与停止路径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcMonitorStep {
    /// 已收到停止标志，未继续执行。
    Stopped,
    /// 连接 mpv IPC 失败，已按重连间隔等待后准备下次重试。
    ConnectFailedReconnecting,
    /// 事件长连接正常断开（对端 EOF），可立即进入下一轮重连。
    Disconnected,
    /// 事件会话期间发生 I/O 错误，已按重连间隔等待后准备下次重试。
    SessionErrorReconnecting,
}

/// 跨平台剧集切集与 IPC 事件监听协调器。
///
/// 并发模型严格对齐 legacy（红线 1、2、20）：
/// - `state` 短锁仅保护 `EpisodeState<C>` 读写，锁中毒通过 `into_inner()` 恢复而不崩溃；
/// - `switch_lock` 非阻塞 `try_lock`，并发切集直接返回 [`SwitchOutcome::BusyIgnored`]；
/// - 取流慢操作不持 `state` 锁（要求上下文 `C: Clone`）；
/// - `gen` 在取流后发 `loadfile` 前、等待 1 秒挂音轨前、以及 `commit` 推进索引前三处全部核对；
/// - 切流命令按 `biliyt_core::mpv::ipc_loadfile_cmds` 拆开发送：`set_property` → `loadfile` →
///   （若有音轨）`sleep(audio_add_delay)` → 核对 `gen` → `audio-add ... select`，且绝不补 `set pause no`。
pub struct EpisodeController<C> {
    state: Mutex<EpisodeState<C>>,
    switch_lock: Mutex<()>,
    ipc: Arc<dyn MpvIpc>,
    clock: Arc<dyn Clock>,
    resolver: Arc<dyn EpisodeStreamResolver<C>>,
    timeouts: CoordinatorTimeouts,
}

impl<C> EpisodeController<C> {
    /// 创建切集协调器。
    pub fn new(
        ipc: Arc<dyn MpvIpc>,
        clock: Arc<dyn Clock>,
        resolver: Arc<dyn EpisodeStreamResolver<C>>,
        timeouts: CoordinatorTimeouts,
    ) -> Self {
        Self {
            state: Mutex::new(EpisodeState::new()),
            switch_lock: Mutex::new(()),
            ipc,
            clock,
            resolver,
            timeouts,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, EpisodeState<C>> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 写入新的剧集列表与上下文（`gen + 1`，使在途旧切集自动作废），返回新 `gen`。
    pub fn set_episodes(&self, episodes: Vec<Episode>, index: i64, ctx: Option<C>) -> u64 {
        let mut st = self.lock_state();
        st.set(episodes, index, ctx);
        st.gen
    }

    /// 清空剧集状态（播 YouTube 或无剧集页面前必须调用，`gen + 1`），返回新 `gen`。
    pub fn clear_episodes(&self) -> u64 {
        let mut st = self.lock_state();
        st.clear();
        st.gen
    }

    /// 就地更新上下文（如重新登录后刷新凭据），无上下文时静默忽略。
    pub fn update_ctx(&self, f: impl FnOnce(&mut C)) {
        let mut st = self.lock_state();
        st.update_ctx(f);
    }

    /// 读取当前剧集状态只读快照。
    pub fn snapshot(&self) -> EpisodeSnapshot {
        let st = self.lock_state();
        let current = if st.index >= 0 {
            st.episodes.get(st.index as usize).cloned()
        } else {
            None
        };
        EpisodeSnapshot {
            len: st.episodes.len(),
            index: st.index,
            gen: st.gen,
            current,
        }
    }

    /// 返回当前代次号。
    pub fn current_gen(&self) -> u64 {
        self.lock_state().gen
    }

    /// 返回当前集索引（无上下文时为 `-1`）。
    pub fn current_index(&self) -> i64 {
        self.lock_state().index
    }

    /// 返回超时配置引用。
    pub fn timeouts(&self) -> &CoordinatorTimeouts {
        &self.timeouts
    }
}

impl<C: Clone> EpisodeController<C> {
    /// 执行一次切集（`direction = +1` 下一集，`-1` 上一集）。
    ///
    /// 详见结构体级并发与钉子②契约说明；全过程不输出任何 stdout/stderr，结果完整返还调用方。
    pub fn switch_episode(&self, direction: i64) -> SwitchOutcome {
        let _switch_guard = match self.switch_lock.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return SwitchOutcome::BusyIgnored,
        };

        // 1. 短锁计算目标集并克隆上下文，随即释放状态锁
        let (target, episode, gen, ctx) = {
            let st = self.lock_state();
            match st.switch_target(direction) {
                Ok((target, ep, gen)) => (target, ep, gen, st.ctx.clone()),
                Err(SwitchError::NoContext) => return SwitchOutcome::NoContext,
                Err(SwitchError::AtEdge { direction }) => {
                    return SwitchOutcome::AtEdge { direction };
                }
            }
        };

        // 2. 慢速取流（不持状态锁）
        let stream = match self.resolver.resolve(&episode, ctx.as_ref()) {
            Ok(s) => s,
            Err(reason) => return SwitchOutcome::ResolveFailed { episode, reason },
        };
        if stream.video_url.trim().is_empty() {
            return SwitchOutcome::NoPlayableStream { episode };
        }

        // 3. 代次核对①：发送 loadfile 前
        {
            let st = self.lock_state();
            if st.is_stale(gen) {
                return SwitchOutcome::Stale {
                    expected_gen: gen,
                    current_gen: st.gen,
                    stage: StaleStage::BeforeLoadfile,
                };
            }
        }

        // 4. 钉子②：拆开发送 core 生成的裸序列（标题 → loadfile → 等 1s → 核对 gen → audio-add）
        let raw_cmds = ipc_loadfile_cmds(
            &stream.video_url,
            stream.audio_url.as_deref(),
            &episode.title,
        );
        let mut cmds = raw_cmds.into_iter().map(MpvCommand::from_strings);

        if let Some(title_cmd) = cmds.next() {
            // 标题设置尽力而为，与 legacy L980 一致；以 loadfile 结果为准
            let _ = self
                .ipc
                .send_command(&title_cmd, self.timeouts.ipc_send_timeout);
        }

        if let Some(loadfile_cmd) = cmds.next() {
            if let Err(err) = self
                .ipc
                .send_command(&loadfile_cmd, self.timeouts.ipc_send_timeout)
            {
                return SwitchOutcome::IpcFailed {
                    episode,
                    reason: err.to_string(),
                };
            }
        }

        let mut audio_attached = false;
        if let Some(audio_cmd) = cmds.next() {
            // 实测（红线 1）：loadfile 未完成时 audio-add 会被 mpv 丢弃，必须先等待 ~1 秒
            self.clock.sleep(self.timeouts.audio_add_delay);

            // 代次核对②：等待期间若切换了新视频，立刻作废，禁止把旧音轨挂到新视频上
            {
                let st = self.lock_state();
                if st.is_stale(gen) {
                    return SwitchOutcome::Stale {
                        expected_gen: gen,
                        current_gen: st.gen,
                        stage: StaleStage::BeforeAudioAdd,
                    };
                }
            }

            if self
                .ipc
                .send_command(&audio_cmd, self.timeouts.ipc_send_timeout)
                .is_ok()
            {
                audio_attached = true;
            }
        }
        // 严禁在此补发 set_property pause no：自动续播依赖 mpv.conf 的 keep-open-pause=no，
        // 补发 pause=no 会覆盖用户手动暂停状态，抢夺控制权。

        // 5. 代次核对③：推进集索引
        {
            let mut st = self.lock_state();
            if !st.commit(target, gen) {
                return SwitchOutcome::Stale {
                    expected_gen: gen,
                    current_gen: st.gen,
                    stage: StaleStage::BeforeCommit,
                };
            }
        }

        SwitchOutcome::Switched {
            direction,
            target_index: target,
            episode,
            video_desc: stream.video_desc,
            audio_desc: stream.audio_desc,
            audio_attached,
        }
    }

    /// 消费单条 mpv IPC JSON 事件；若触发切集则返回 `Some(SwitchOutcome)`，否则返回 `None`。
    pub fn handle_mpv_event(&self, ev: &Value) -> Option<SwitchOutcome> {
        let direction = parse_mpv_nav_event(ev)?;
        Some(self.switch_episode(direction))
    }

    /// 在一条已建立的事件长连接上执行监听会话：先订阅 `eof-reached`（`id = 2`），
    /// 随后逐条消费事件直到对端关闭或收到停止信号；遇到 [`MpvEventRead::Timeout`] 时
    /// 立即回头检查 `stop` 标志，确保无事件期间仍可在读超时周期（<= 500ms）内响应停止。
    pub fn run_ipc_session(
        &self,
        stream: &mut dyn MpvEventStream,
        stop: &AtomicBool,
        mut on_outcome: impl FnMut(SwitchOutcome),
    ) -> PlatformResult<()> {
        stream.send_command(&MpvCommand::observe_property(EOF_OBSERVE_ID, "eof-reached"))?;
        while !stop.load(Ordering::Acquire) {
            match stream.read_event()? {
                MpvEventRead::Event(ev) => {
                    if let Some(outcome) = self.handle_mpv_event(&ev) {
                        on_outcome(outcome);
                    }
                }
                MpvEventRead::Timeout => continue,
                MpvEventRead::Eof => break,
            }
        }
        Ok(())
    }

    /// 执行 IPC 事件监听循环的单步迭代（可由单元测试直接用 mock 驱动，无需真线程或真休眠）。
    ///
    /// 无论连接失败、会话报错还是对端正常断开，只要尚未收到 `stop` 信号，都会按
    /// `ipc_reconnect_interval` 退避一轮，防止对端「接受即关闭」引发忙等空转。
    pub fn poll_ipc_monitor_once(
        &self,
        stop: &AtomicBool,
        on_outcome: impl FnMut(SwitchOutcome),
    ) -> IpcMonitorStep {
        if stop.load(Ordering::Acquire) {
            return IpcMonitorStep::Stopped;
        }
        match self.ipc.connect_events(self.timeouts.ipc_connect_timeout) {
            Ok(mut stream) => match self.run_ipc_session(stream.as_mut(), stop, on_outcome) {
                Ok(()) => {
                    if stop.load(Ordering::Acquire) {
                        IpcMonitorStep::Stopped
                    } else {
                        self.clock.sleep(self.timeouts.ipc_reconnect_interval);
                        IpcMonitorStep::Disconnected
                    }
                }
                Err(_) => {
                    if stop.load(Ordering::Acquire) {
                        IpcMonitorStep::Stopped
                    } else {
                        self.clock.sleep(self.timeouts.ipc_reconnect_interval);
                        IpcMonitorStep::SessionErrorReconnecting
                    }
                }
            },
            Err(_) => {
                if stop.load(Ordering::Acquire) {
                    IpcMonitorStep::Stopped
                } else {
                    self.clock.sleep(self.timeouts.ipc_reconnect_interval);
                    IpcMonitorStep::ConnectFailedReconnecting
                }
            }
        }
    }
}

impl<C: Clone + Send + Sync + 'static> EpisodeController<C> {
    /// 启动后台 IPC 事件监听线程并返回显式 [`WorkerHandle`]（调用方持有并在退出时停止）。
    ///
    /// **非幂等契约**：本方法每次调用都会新建一条后台监听线程，**不幂等**；调用方（GUI / CLI）
    /// 只许启动一次并妥善持有返回的 [`WorkerHandle`]，严禁重复调用导致多条线程争抢同一 IPC 端点。
    pub fn start_ipc_monitor(
        self: &Arc<Self>,
        mut on_outcome: impl FnMut(SwitchOutcome) + Send + 'static,
    ) -> WorkerHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let controller = Arc::clone(self);
        let join = thread::spawn(move || {
            while !stop_worker.load(Ordering::Acquire) {
                controller.poll_ipc_monitor_once(&stop_worker, &mut on_outcome);
            }
        });
        WorkerHandle::new(stop, join)
    }
}
