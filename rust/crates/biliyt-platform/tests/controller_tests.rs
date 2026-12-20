//! 跨平台协调器全量测试（mock trait + 假时钟，零真网络、零真 mpv、零真 sleep）。
//!
//! 覆盖需求第 6 节第 1~9 类（并发切集、途中切新视频、钉子② 1 秒等待中途改代次、正常切集顺序与时长、
//! loadfile 失败、边界态、事件解析与 IPC 会话、钉子① 清退四种下场 + 跟踪进程两种下场、管道就绪轮询）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use biliyt_core::episode::Episode;
use biliyt_platform::{
    evict_previous_mpv, format_evict_warning, format_pipe_ready_warning, parse_mpv_nav_event,
    wait_pipe_ready, Clock, CoordinatorTimeouts, EpisodeController, EpisodeStreamResolver,
    IpcMonitorStep, MpvCommand, MpvEventRead, MpvEventStream, MpvIpc, PlatformError,
    PlatformResult, ProcessGuard, ProcessInfo, ResolvedEpisodeStream, StaleStage, SwitchOutcome,
    TrackedProcessOutcome, EOF_OBSERVE_ID,
};
use serde_json::{json, Value};

// ============================================================================
// 测试夹具：FakeClock / MockMpvIpc / MockEventStream / MockProcessGuard
// ============================================================================

type SleepHook = Box<dyn FnMut(usize, Duration) + Send>;

struct FakeClockInner {
    now: Duration,
    sleeps: Vec<Duration>,
    hook: Option<SleepHook>,
}

struct FakeClock {
    inner: Mutex<FakeClockInner>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(FakeClockInner {
                now: Duration::ZERO,
                sleeps: Vec::new(),
                hook: None,
            }),
        })
    }

    fn set_sleep_hook(&self, hook: impl FnMut(usize, Duration) + Send + 'static) {
        self.inner.lock().unwrap().hook = Some(Box::new(hook));
    }

    fn sleeps(&self) -> Vec<Duration> {
        self.inner.lock().unwrap().sleeps.clone()
    }

    fn total_slept(&self) -> Duration {
        self.inner.lock().unwrap().sleeps.iter().copied().sum()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        self.inner.lock().unwrap().now
    }

    fn sleep(&self, dur: Duration) {
        // 先推进时钟、记录本次休眠，再在释放时钟锁的情况下执行回调，避免回调内再读时钟死锁
        let (call_idx, mut hook) = {
            let mut g = self.inner.lock().unwrap();
            g.now += dur;
            g.sleeps.push(dur);
            (g.sleeps.len(), g.hook.take())
        };
        if let Some(ref mut cb) = hook {
            cb(call_idx, dur);
        }
        if let Some(cb) = hook {
            let mut g = self.inner.lock().unwrap();
            if g.hook.is_none() {
                g.hook = Some(cb);
            }
        }
    }
}

struct MockEventStream {
    sent: Arc<Mutex<Vec<MpvCommand>>>,
    incoming: VecDeque<PlatformResult<MpvEventRead>>,
}

impl MpvEventStream for MockEventStream {
    fn send_command(&mut self, cmd: &MpvCommand) -> PlatformResult<()> {
        self.sent.lock().unwrap().push(cmd.clone());
        Ok(())
    }

    fn read_event(&mut self) -> PlatformResult<MpvEventRead> {
        match self.incoming.pop_front() {
            Some(res) => res,
            None => Ok(MpvEventRead::Eof),
        }
    }
}

struct MockMpvIpc {
    endpoint: String,
    sent: Mutex<Vec<MpvCommand>>,
    fail_on_cmd: Mutex<Option<String>>,
    probe_script: Mutex<VecDeque<PlatformResult<bool>>>,
    pipe_occupied: Arc<AtomicBool>,
    quit_clears_after_probes: Mutex<Option<usize>>,
    connect_queue: Mutex<VecDeque<PlatformResult<Box<dyn MpvEventStream>>>>,
}

impl MockMpvIpc {
    fn new(endpoint: &str) -> Arc<Self> {
        Arc::new(Self {
            endpoint: endpoint.to_string(),
            sent: Mutex::new(Vec::new()),
            fail_on_cmd: Mutex::new(None),
            probe_script: Mutex::new(VecDeque::new()),
            pipe_occupied: Arc::new(AtomicBool::new(false)),
            quit_clears_after_probes: Mutex::new(None),
            connect_queue: Mutex::new(VecDeque::new()),
        })
    }

    fn sent_commands(&self) -> Vec<MpvCommand> {
        self.sent.lock().unwrap().clone()
    }

    fn fail_command(&self, cmd_name: &str) {
        *self.fail_on_cmd.lock().unwrap() = Some(cmd_name.to_string());
    }

    fn push_probe_results(&self, results: impl IntoIterator<Item = PlatformResult<bool>>) {
        self.probe_script.lock().unwrap().extend(results);
    }

    fn push_connect_result(&self, res: PlatformResult<Box<dyn MpvEventStream>>) {
        self.connect_queue.lock().unwrap().push_back(res);
    }
}

impl MpvIpc for MockMpvIpc {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn probe_endpoint(&self, _timeout: Duration) -> PlatformResult<bool> {
        if let Some(res) = self.probe_script.lock().unwrap().pop_front() {
            return res;
        }
        let mut countdown = self.quit_clears_after_probes.lock().unwrap();
        if let Some(left) = countdown.as_mut() {
            if *left == 0 {
                self.pipe_occupied.store(false, Ordering::Release);
                *countdown = None;
            } else {
                *left -= 1;
            }
        }
        Ok(self.pipe_occupied.load(Ordering::Acquire))
    }

    fn send_command(&self, cmd: &MpvCommand, _timeout: Duration) -> PlatformResult<()> {
        let name = cmd.args.first().and_then(Value::as_str).unwrap_or("");
        self.sent.lock().unwrap().push(cmd.clone());
        if self.fail_on_cmd.lock().unwrap().as_deref() == Some(name) {
            return Err(PlatformError::Other(format!("mock ipc fail on {name}")));
        }
        Ok(())
    }

    fn connect_events(&self, _timeout: Duration) -> PlatformResult<Box<dyn MpvEventStream>> {
        self.connect_queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(PlatformError::Other("no mock event connection".to_string())))
    }
}

type ForceKillHook = Box<dyn Fn(u32) + Send + Sync>;

struct MockProcessGuard {
    case_sensitive: bool,
    candidates: Mutex<Vec<ProcessInfo>>,
    fail_list: AtomicBool,
    list_calls: AtomicUsize,
    terminated: Mutex<Vec<u32>>,
    force_killed: Mutex<Vec<u32>>,
    alive_map: Mutex<Vec<(u32, usize)>>, // (pid, remaining alive checks after terminate)
    on_force_kill: Mutex<Option<ForceKillHook>>,
}

impl MockProcessGuard {
    fn new(case_sensitive: bool, candidates: Vec<ProcessInfo>) -> Self {
        Self {
            case_sensitive,
            candidates: Mutex::new(candidates),
            fail_list: AtomicBool::new(false),
            list_calls: AtomicUsize::new(0),
            terminated: Mutex::new(Vec::new()),
            force_killed: Mutex::new(Vec::new()),
            alive_map: Mutex::new(Vec::new()),
            on_force_kill: Mutex::new(None),
        }
    }

    fn set_fail_list(&self) {
        self.fail_list.store(true, Ordering::Release);
    }

    fn set_pid_alive_ticks(&self, pid: u32, ticks_after_terminate: usize) {
        self.alive_map
            .lock()
            .unwrap()
            .push((pid, ticks_after_terminate));
    }

    fn set_on_force_kill(&self, f: impl Fn(u32) + Send + Sync + 'static) {
        *self.on_force_kill.lock().unwrap() = Some(Box::new(f));
    }

    fn terminated_pids(&self) -> Vec<u32> {
        self.terminated.lock().unwrap().clone()
    }

    fn force_killed_pids(&self) -> Vec<u32> {
        self.force_killed.lock().unwrap().clone()
    }
}

impl ProcessGuard for MockProcessGuard {
    fn path_case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    fn list_candidate_processes(&self) -> PlatformResult<Vec<ProcessInfo>> {
        self.list_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_list.load(Ordering::Acquire) {
            return Err(PlatformError::Other(
                "mock list candidates failed".to_string(),
            ));
        }
        Ok(self.candidates.lock().unwrap().clone())
    }

    fn terminate_pid(&self, pid: u32) -> PlatformResult<()> {
        self.terminated.lock().unwrap().push(pid);
        Ok(())
    }

    fn force_kill_pid(&self, pid: u32) -> PlatformResult<()> {
        self.force_killed.lock().unwrap().push(pid);
        if let Some(cb) = self.on_force_kill.lock().unwrap().as_ref() {
            cb(pid);
        }
        for (p, left) in self.alive_map.lock().unwrap().iter_mut() {
            if *p == pid {
                *left = 0;
            }
        }
        Ok(())
    }

    fn is_pid_alive(&self, pid: u32) -> PlatformResult<bool> {
        let mut map = self.alive_map.lock().unwrap();
        for (p, left) in map.iter_mut() {
            if *p == pid {
                if *left == 0 {
                    return Ok(false);
                }
                // 只有在 terminate 已被调用后才递减，模拟 terminate 后数次轮询退出
                if self.terminated.lock().unwrap().contains(&pid) && *left != usize::MAX {
                    *left -= 1;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn sample_episodes(n: usize) -> Vec<Episode> {
    (0..n)
        .map(|i| Episode {
            bvid: format!("BV1TEST{i}"),
            cid: 1000 + i as i64,
            title: format!("第{i}集,测试标题"),
        })
        .collect()
}

// ============================================================================
// 测试 1：并发切集不连跳
// ============================================================================

#[test]
fn concurrent_switch_does_not_double_skip() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(release_rx);
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let resolve_count_ref = Arc::clone(&resolve_count);

    let resolver: Arc<dyn EpisodeStreamResolver<String>> = Arc::new(
        move |ep: &Episode, _ctx: Option<&String>| -> Result<ResolvedEpisodeStream, String> {
            resolve_count_ref.fetch_add(1, Ordering::Relaxed);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
            Ok(ResolvedEpisodeStream {
                video_url: format!("https://cdn.invalid/{}.m4s", ep.bvid),
                audio_url: None,
                video_desc: "1080p".to_string(),
                audio_desc: None,
            })
        },
    );

    let ctrl = Arc::new(EpisodeController::new(
        ipc,
        clock,
        resolver,
        CoordinatorTimeouts::default(),
    ));
    ctrl.set_episodes(sample_episodes(4), 0, Some("ctx".to_string()));

    let ctrl_t1 = Arc::clone(&ctrl);
    let t1 = thread::spawn(move || ctrl_t1.switch_episode(1));

    // 等待线程 1 进入取流慢操作（此时持有 switch_lock）
    entered_rx.recv().unwrap();

    // 第二次并发切集必须非阻塞立即返回 BusyIgnored，不排队
    let second = ctrl.switch_episode(1);
    assert_eq!(second, SwitchOutcome::BusyIgnored);

    // 放行线程 1
    release_tx.send(()).unwrap();
    let first = t1.join().unwrap();
    assert!(matches!(
        first,
        SwitchOutcome::Switched {
            target_index: 1,
            direction: 1,
            ..
        }
    ));
    assert_eq!(ctrl.current_index(), 1, "index must advance by exactly 1");
    assert_eq!(resolve_count.load(Ordering::Relaxed), 1);
}

// ============================================================================
// 测试 2：取流途中切了新视频（gen 变化），一条 loadfile 都不许发
// ============================================================================

#[test]
fn stale_gen_during_resolve_sends_zero_ipc_commands() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();

    let ctrl_slot: Arc<Mutex<Option<Arc<EpisodeController<()>>>>> = Arc::new(Mutex::new(None));
    let ctrl_slot_ref = Arc::clone(&ctrl_slot);

    let resolver: Arc<dyn EpisodeStreamResolver<()>> =
        Arc::new(move |ep: &Episode, _: Option<&()>| {
            // 模拟用户在取流期间复制了 YouTube 链接导致 clear_episodes
            let c = ctrl_slot_ref.lock().unwrap().as_ref().unwrap().clone();
            c.clear_episodes();
            Ok(ResolvedEpisodeStream {
                video_url: format!("https://cdn.invalid/{}.m4s", ep.bvid),
                audio_url: Some("https://cdn.invalid/audio.m4s".to_string()),
                video_desc: "4K".to_string(),
                audio_desc: Some("FLAC".to_string()),
            })
        });

    let ctrl = Arc::new(EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    ));
    *ctrl_slot.lock().unwrap() = Some(Arc::clone(&ctrl));
    let old_gen = ctrl.set_episodes(sample_episodes(3), 0, None);

    let outcome = ctrl.switch_episode(1);
    assert_eq!(
        outcome,
        SwitchOutcome::Stale {
            expected_gen: old_gen,
            current_gen: old_gen + 1,
            stage: StaleStage::BeforeLoadfile,
        }
    );
    assert!(
        ipc.sent_commands().is_empty(),
        "stale resolve must not send any IPC command"
    );
    assert!(clock.sleeps().is_empty());
    assert_eq!(ctrl.current_index(), -1);
}

// ============================================================================
// 测试 3：钉子②正身——1 秒等待途中切了新视频，不发 audio-add、不推进 index
// ============================================================================

#[test]
fn nail2_stale_gen_during_audio_add_delay_skips_audio_add_and_commit() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();

    let resolver: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.m4s", ep.bvid),
            audio_url: Some(format!("https://cdn.invalid/{}_audio.m4s", ep.bvid)),
            video_desc: "4K".to_string(),
            audio_desc: Some("Hi-Res".to_string()),
        })
    });

    let ctrl = Arc::new(EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    ));
    let old_gen = ctrl.set_episodes(sample_episodes(3), 0, None);

    // 假时钟在 1 秒等待回调中切了新视频（gen + 1）
    let ctrl_in_sleep = Arc::clone(&ctrl);
    clock.set_sleep_hook(move |call_idx, dur| {
        assert_eq!(call_idx, 1);
        assert_eq!(dur, Duration::from_secs(1));
        ctrl_in_sleep.set_episodes(
            vec![Episode {
                bvid: "BV1NEWVIDEO".to_string(),
                cid: 9999,
                title: "新视频".to_string(),
            }],
            0,
            None,
        );
    });

    let outcome = ctrl.switch_episode(1);
    assert_eq!(
        outcome,
        SwitchOutcome::Stale {
            expected_gen: old_gen,
            current_gen: old_gen + 1,
            stage: StaleStage::BeforeAudioAdd,
        }
    );

    // 精确断言：只发了 set_property 与 loadfile，绝未发 audio-add，也绝未补 pause no
    assert_eq!(
        ipc.sent_commands(),
        vec![
            MpvCommand::set_property_str("force-media-title", "第1集，测试标题"),
            MpvCommand::loadfile_replace("https://cdn.invalid/BV1TEST1.m4s"),
        ]
    );
    assert_eq!(clock.sleeps(), vec![Duration::from_secs(1)]);

    // index 仍指向新视频第 0 集，未被旧切集改写为 1
    let snap = ctrl.snapshot();
    assert_eq!(snap.index, 0);
    assert_eq!(snap.current.unwrap().bvid, "BV1NEWVIDEO");
}

// ============================================================================
// 测试 4：正常切集的顺序与时长（有音轨等 1s 挂轨；无音轨不 sleep 不挂轨）
// ============================================================================

#[test]
fn normal_switch_sequence_with_and_without_audio() {
    // 4a. 有音轨：set_title → loadfile replace → 恰好 sleep 1s → audio-add select，推进 index
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();
    let resolver: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.m4s", ep.bvid),
            audio_url: Some(format!("https://cdn.invalid/{}_a.m4s", ep.bvid)),
            video_desc: "4K HEVC".to_string(),
            audio_desc: Some("FLAC".to_string()),
        })
    });
    let ctrl = EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    );
    ctrl.set_episodes(sample_episodes(3), 0, None);

    let out = ctrl.switch_episode(1);
    assert!(matches!(
        out,
        SwitchOutcome::Switched {
            direction: 1,
            target_index: 1,
            audio_attached: true,
            ..
        }
    ));
    assert_eq!(ctrl.current_index(), 1);
    assert_eq!(clock.sleeps(), vec![Duration::from_secs(1)]);
    assert_eq!(
        ipc.sent_commands(),
        vec![
            MpvCommand::set_property_str("force-media-title", "第1集，测试标题"),
            MpvCommand::loadfile_replace("https://cdn.invalid/BV1TEST1.m4s"),
            MpvCommand::audio_add_select("https://cdn.invalid/BV1TEST1_a.m4s"),
        ]
    );

    // 4b. 无音轨（None 或空串）：不 sleep、不发 audio-add、正常推进 index
    let ipc2 = MockMpvIpc::new("mock://ipc");
    let clock2 = FakeClock::new();
    let resolver2: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.mp4", ep.bvid),
            audio_url: None,
            video_desc: "1080p durl".to_string(),
            audio_desc: None,
        })
    });
    let ctrl2 = EpisodeController::new(
        ipc2.clone(),
        clock2.clone(),
        resolver2,
        CoordinatorTimeouts::default(),
    );
    ctrl2.set_episodes(sample_episodes(3), 0, None);

    let out2 = ctrl2.switch_episode(1);
    assert!(matches!(
        out2,
        SwitchOutcome::Switched {
            target_index: 1,
            audio_attached: false,
            ..
        }
    ));
    assert_eq!(ctrl2.current_index(), 1);
    assert!(clock2.sleeps().is_empty(), "no audio must not sleep");
    assert_eq!(
        ipc2.sent_commands(),
        vec![
            MpvCommand::set_property_str("force-media-title", "第1集，测试标题"),
            MpvCommand::loadfile_replace("https://cdn.invalid/BV1TEST1.mp4"),
        ]
    );
}

// ============================================================================
// 测试 5：loadfile 发送失败——index 不动、audio-add 不发、返回 IpcFailed
// ============================================================================

#[test]
fn loadfile_failure_keeps_index_and_skips_audio_add() {
    let ipc = MockMpvIpc::new("mock://ipc");
    ipc.fail_command("loadfile");
    let clock = FakeClock::new();

    let resolver: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.m4s", ep.bvid),
            audio_url: Some("https://cdn.invalid/a.m4s".to_string()),
            video_desc: "4K".to_string(),
            audio_desc: None,
        })
    });

    let ctrl = EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    );
    ctrl.set_episodes(sample_episodes(3), 0, None);

    let out = ctrl.switch_episode(1);
    assert!(matches!(out, SwitchOutcome::IpcFailed { .. }));
    assert_eq!(
        ctrl.current_index(),
        0,
        "index must not advance on IPC error"
    );
    assert!(
        clock.sleeps().is_empty(),
        "must not sleep after loadfile error"
    );
    assert_eq!(
        ipc.sent_commands(),
        vec![
            MpvCommand::set_property_str("force-media-title", "第1集，测试标题"),
            MpvCommand::loadfile_replace("https://cdn.invalid/BV1TEST1.m4s"),
        ]
    );
}

// ============================================================================
// 测试 6：无上下文、到开头、到末尾——不调 resolver、不发命令
// ============================================================================

#[test]
fn no_context_and_edges_do_not_call_resolver_or_ipc() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let resolver: Arc<dyn EpisodeStreamResolver<()>> =
        Arc::new(move |_: &Episode, _: Option<&()>| {
            calls_ref.fetch_add(1, Ordering::Relaxed);
            Err("should never be called".to_string())
        });

    let ctrl = EpisodeController::new(ipc.clone(), clock, resolver, CoordinatorTimeouts::default());

    assert_eq!(ctrl.switch_episode(1), SwitchOutcome::NoContext);
    assert_eq!(ctrl.switch_episode(-1), SwitchOutcome::NoContext);

    ctrl.set_episodes(sample_episodes(2), 0, None);
    assert_eq!(
        ctrl.switch_episode(-1),
        SwitchOutcome::AtEdge { direction: -1 }
    );

    ctrl.set_episodes(sample_episodes(2), 1, None);
    assert_eq!(
        ctrl.switch_episode(1),
        SwitchOutcome::AtEdge { direction: 1 }
    );

    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(ipc.sent_commands().is_empty());
}

// ============================================================================
// 测试 7：事件解析 + IPC 会话（observe_property + 分发 + 断线重连）
// ============================================================================

#[test]
fn event_parsing_and_ipc_monitor_session() {
    // 纯事件解析断言
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "property-change", "id": 2, "data": true})),
        Some(1)
    );
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "property-change", "id": 2, "data": false})),
        None
    );
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "property-change", "id": 2, "data": "true"})),
        None
    );
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "end-file", "reason": "eof"})),
        Some(1)
    );
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "end-file", "reason": "stop"})),
        None
    );
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "client-message", "args": ["bili-nav", "next"]})),
        Some(1)
    );
    assert_eq!(
        parse_mpv_nav_event(&json!({"event": "client-message", "args": ["bili-nav", "prev"]})),
        Some(-1)
    );
    // 坏 args 和未知事件一律忽略
    for ignored in [
        json!({"event": "client-message", "args": ["bili-nav"]}),
        json!({"event": "client-message", "args": ["bili-nav", "jump"]}),
        json!({"event": "client-message", "args": ["bili-nav", "next", "extra"]}),
        json!({"event": "client-message", "args": ["other", "next"]}),
        json!({"event": "client-message", "args": "not-array"}),
        json!({"event": "client-message", "args": [1, 2]}),
        json!({"event": "unknown-event"}),
        json!({}),
    ] {
        assert_eq!(parse_mpv_nav_event(&ignored), None);
    }

    // 端到端 IPC 单步监听循环：连不上重连等 1.5s → 连上发 observe_property(2, eof-reached) → 消费事件
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();
    let resolver: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.mp4", ep.bvid),
            audio_url: None,
            video_desc: "1080p".to_string(),
            audio_desc: None,
        })
    });
    let ctrl = EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    );
    ctrl.set_episodes(sample_episodes(4), 1, None);

    let stop = AtomicBool::new(false);
    let mut outcomes = Vec::new();

    // 第 1 步：连不上 → 休眠 1.5s
    let step1 = ctrl.poll_ipc_monitor_once(&stop, |o| outcomes.push(o));
    assert_eq!(step1, IpcMonitorStep::ConnectFailedReconnecting);
    assert_eq!(clock.sleeps(), vec![Duration::from_millis(1500)]);

    // 第 2 步：连上，先发 observe_property(2, "eof-reached")，再消费 next / prev / end-file eof / 坏事件，断开后睡重连间隔
    let session_sent = Arc::new(Mutex::new(Vec::new()));
    let mock_stream = MockEventStream {
        sent: Arc::clone(&session_sent),
        incoming: VecDeque::from([
            Ok(MpvEventRead::Timeout),
            Ok(MpvEventRead::Event(
                json!({"event": "property-change", "id": 2, "data": false}),
            )),
            Ok(MpvEventRead::Event(
                json!({"event": "client-message", "args": ["bili-nav", "prev"]}),
            )), // 1 -> 0
            Ok(MpvEventRead::Event(
                json!({"event": "property-change", "id": 2, "data": true}),
            )), // 0 -> 1
            Ok(MpvEventRead::Event(
                json!({"event": "end-file", "reason": "eof"}),
            )), // 1 -> 2
            Ok(MpvEventRead::Event(
                json!({"event": "client-message", "args": ["bad"]}),
            )),
            Ok(MpvEventRead::Eof),
        ]),
    };
    ipc.push_connect_result(Ok(Box::new(mock_stream)));

    let step2 = ctrl.poll_ipc_monitor_once(&stop, |o| outcomes.push(o));
    assert_eq!(step2, IpcMonitorStep::Disconnected);
    assert_eq!(
        clock.sleeps(),
        vec![Duration::from_millis(1500), Duration::from_millis(1500)],
        "disconnect path must sleep reconnect interval to avoid busy-spin"
    );
    assert_eq!(
        *session_sent.lock().unwrap(),
        vec![MpvCommand::observe_property(EOF_OBSERVE_ID, "eof-reached")]
    );
    assert_eq!(outcomes.len(), 3);
    assert!(matches!(
        outcomes[0],
        SwitchOutcome::Switched {
            direction: -1,
            target_index: 0,
            ..
        }
    ));
    assert!(matches!(
        outcomes[1],
        SwitchOutcome::Switched {
            direction: 1,
            target_index: 1,
            ..
        }
    ));
    assert!(matches!(
        outcomes[2],
        SwitchOutcome::Switched {
            direction: 1,
            target_index: 2,
            ..
        }
    ));
    assert_eq!(ctrl.current_index(), 2);
}

// ============================================================================
// 测试 8：钉子①——清退四种下场 + 跟踪进程 terminate/kill 两种下场
// ============================================================================

#[test]
fn nail1_evict_four_pipe_outcomes_and_two_tracked_process_outcomes() {
    let timeouts = CoordinatorTimeouts::default();
    let expected_player = Path::new(r"C:\Apps\BiliYT\mpv-portable\mpv.exe");

    // 8a. 管道本来就空：不发 quit、不杀进程、不 sleep
    {
        let ipc = MockMpvIpc::new(r"\\.\pipe\bili-mpv-ipc");
        ipc.pipe_occupied.store(false, Ordering::Release);
        let guard = MockProcessGuard::new(false, Vec::new());
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected_player,
            None,
            clock.as_ref(),
            &timeouts,
        );
        assert!(report.released);
        assert!(!report.pipe_initially_occupied);
        assert!(!report.quit_sent);
        assert!(report.force_killed_pids.is_empty());
        assert!(ipc.sent_commands().is_empty());
        assert_eq!(guard.list_calls.load(Ordering::Relaxed), 0);
        assert!(clock.sleeps().is_empty());
        assert_eq!(format_evict_warning(&report), None);
    }

    // 8b. 管道被占，发 quit 后释放：不杀任何进程
    {
        let ipc = MockMpvIpc::new(r"\\.\pipe\bili-mpv-ipc");
        ipc.pipe_occupied.store(true, Ordering::Release);
        *ipc.quit_clears_after_probes.lock().unwrap() = Some(3); // 初始探测 1 次 + 轮询 2 次后释放
        let guard = MockProcessGuard::new(
            false,
            vec![ProcessInfo {
                pid: 101,
                exe_path: Some(expected_player.to_path_buf()),
            }],
        );
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected_player,
            None,
            clock.as_ref(),
            &timeouts,
        );
        assert!(report.released);
        assert!(report.pipe_initially_occupied);
        assert!(report.quit_sent);
        assert_eq!(ipc.sent_commands(), vec![MpvCommand::quit()]);
        assert!(report.force_killed_pids.is_empty());
        assert!(guard.force_killed_pids().is_empty());
        assert_eq!(guard.list_calls.load(Ordering::Relaxed), 0);
        assert_eq!(format_evict_warning(&report), None);
    }

    // 8c. quit 超时后强杀：只杀路径匹配本软件的 mpv（异路径独立 mpv 与无路径进程绝不碰）
    {
        let ipc = MockMpvIpc::new(r"\\.\pipe\bili-mpv-ipc");
        ipc.pipe_occupied.store(true, Ordering::Release);
        let candidates = vec![
            ProcessInfo {
                pid: 101,
                exe_path: Some(PathBuf::from(
                    r"c:/apps/BiliYT/./sub/../mpv-portable/mpv.exe",
                )),
            },
            ProcessInfo {
                pid: 202,
                exe_path: Some(PathBuf::from(r"C:\Program Files\mpv\mpv.exe")),
            },
            ProcessInfo {
                pid: 303,
                exe_path: None,
            },
        ];
        let guard = MockProcessGuard::new(false, candidates);
        let pipe_flag = Arc::clone(&ipc.pipe_occupied);
        guard.set_on_force_kill(move |pid| {
            if pid == 101 {
                pipe_flag.store(false, Ordering::Release);
            }
        });
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected_player,
            None,
            clock.as_ref(),
            &timeouts,
        );
        assert!(report.released);
        assert!(report.pipe_initially_occupied);
        assert!(report.quit_sent);
        assert_eq!(report.force_killed_pids, vec![101]);
        assert_eq!(guard.force_killed_pids(), vec![101]);
        assert_eq!(report.skipped_foreign_count, 2);
        assert_eq!(clock.total_slept(), Duration::from_secs(4));
        assert_eq!(format_evict_warning(&report), None);
    }

    // 8d. 强杀后管道仍被占：released=false 且给出面向用户的中文告警
    {
        let ipc = MockMpvIpc::new(r"\\.\pipe\bili-mpv-ipc");
        ipc.pipe_occupied.store(true, Ordering::Release);
        let guard = MockProcessGuard::new(
            false,
            vec![ProcessInfo {
                pid: 101,
                exe_path: Some(expected_player.to_path_buf()),
            }],
        );
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected_player,
            None,
            clock.as_ref(),
            &timeouts,
        );
        assert!(!report.released);
        assert_eq!(report.force_killed_pids, vec![101]);
        // 4s (quit 等待) + 2s (强杀后再等) = 6s
        assert_eq!(clock.total_slept(), Duration::from_secs(6));
        let warn = format_evict_warning(&report).expect("must produce warning when not released");
        assert!(warn.contains(r"\\.\pipe\bili-mpv-ipc"));
        assert!(warn.contains("切集"));
    }

    // 8e. 跟踪进程（经候选列表路径核实为本软件 mpv）：terminate 后在超时内退出 → 不触发 force_kill
    {
        let ipc = MockMpvIpc::new("mock://ipc");
        ipc.pipe_occupied.store(false, Ordering::Release);
        let guard = MockProcessGuard::new(
            true,
            vec![ProcessInfo {
                pid: 500,
                exe_path: Some(PathBuf::from("/opt/biliyt/mpv")),
            }],
        );
        guard.set_pid_alive_ticks(500, 2); // 初始查活 + terminate 后 2 次查活即退出
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            Path::new("/opt/biliyt/mpv"),
            Some(500),
            clock.as_ref(),
            &timeouts,
        );
        assert!(report.released);
        assert_eq!(
            report.tracked_outcome,
            TrackedProcessOutcome::Terminated { pid: 500 }
        );
        assert_eq!(guard.terminated_pids(), vec![500]);
        assert!(guard.force_killed_pids().is_empty());
    }

    // 8f. 跟踪进程（经候选列表路径核实为本软件 mpv）：terminate 超时 (1s) 仍存活 → 执行 force_kill
    {
        let ipc = MockMpvIpc::new("mock://ipc");
        ipc.pipe_occupied.store(false, Ordering::Release);
        let guard = MockProcessGuard::new(
            true,
            vec![ProcessInfo {
                pid: 600,
                exe_path: Some(PathBuf::from("/opt/biliyt/mpv")),
            }],
        );
        guard.set_pid_alive_ticks(600, usize::MAX); // terminate 不死
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            Path::new("/opt/biliyt/mpv"),
            Some(600),
            clock.as_ref(),
            &timeouts,
        );
        assert!(report.released);
        assert_eq!(
            report.tracked_outcome,
            TrackedProcessOutcome::ForceKilled { pid: 600 }
        );
        assert_eq!(guard.terminated_pids(), vec![600]);
        assert_eq!(guard.force_killed_pids(), vec![600]);
        assert_eq!(clock.total_slept(), Duration::from_secs(1));
    }
}

// ============================================================================
// 测试 9：管道就绪验证（几次探不到后就绪 & 超时轮询次数与总时长精确匹配配置）
// ============================================================================

#[test]
fn nail1_wait_pipe_ready_retries_and_timeout_match_config() {
    let timeouts = CoordinatorTimeouts::default();

    // 9a. 前 3 次未就绪，第 4 次就绪：3 次 200ms 休眠，总耗时 600ms
    {
        let ipc = MockMpvIpc::new("/run/user/1000/bili-mpv-ipc.sock");
        ipc.push_probe_results([Ok(false), Ok(false), Ok(false), Ok(true)]);
        let clock = FakeClock::new();

        let res = wait_pipe_ready(ipc.as_ref(), clock.as_ref(), &timeouts);
        assert!(res.ready);
        assert_eq!(res.attempts, 4);
        assert_eq!(res.elapsed, Duration::from_millis(600));
        assert_eq!(
            clock.sleeps(),
            vec![
                Duration::from_millis(200),
                Duration::from_millis(200),
                Duration::from_millis(200),
            ]
        );
        assert_eq!(format_pipe_ready_warning(&res), None);
    }

    // 9b. 一直探不到：按默认 4s / 200ms 轮询 20 次休眠（共 21 次探测），总耗时精确 4000ms
    {
        let ipc = MockMpvIpc::new(r"\\.\pipe\bili-mpv-ipc");
        ipc.pipe_occupied.store(false, Ordering::Release);
        let clock = FakeClock::new();

        let res = wait_pipe_ready(ipc.as_ref(), clock.as_ref(), &timeouts);
        assert!(!res.ready);
        assert_eq!(res.attempts, 21);
        assert_eq!(res.elapsed, Duration::from_secs(4));
        assert_eq!(clock.sleeps().len(), 20);
        assert_eq!(clock.total_slept(), Duration::from_secs(4));

        let warn = format_pipe_ready_warning(&res).expect("timeout must yield user warning");
        assert!(warn.contains(r"\\.\pipe\bili-mpv-ipc"));
        assert!(warn.contains("自动连播"));
    }
}

// ============================================================================
// 补充契约测试：取流失败 / 空视频流 / 上下文更新 / 后台监听句柄可停止
// ============================================================================

#[test]
fn resolve_failed_no_playable_stream_and_update_ctx() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();

    let resolver: Arc<dyn EpisodeStreamResolver<String>> = Arc::new(
        |_ep: &Episode, ctx: Option<&String>| match ctx.map(String::as_str) {
            Some("err") => Err("mock api 412".to_string()),
            Some("empty") => Ok(ResolvedEpisodeStream {
                video_url: "   ".to_string(),
                audio_url: None,
                video_desc: String::new(),
                audio_desc: None,
            }),
            Some("ok") => Ok(ResolvedEpisodeStream {
                video_url: "https://cdn.invalid/ok.mp4".to_string(),
                audio_url: None,
                video_desc: "1080p".to_string(),
                audio_desc: None,
            }),
            _ => Err("missing ctx".to_string()),
        },
    );

    let ctrl = EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    );
    ctrl.set_episodes(sample_episodes(3), 0, Some("err".to_string()));

    let out_err = ctrl.switch_episode(1);
    assert!(matches!(
        out_err,
        SwitchOutcome::ResolveFailed { ref reason, .. } if reason == "mock api 412"
    ));
    assert_eq!(ctrl.current_index(), 0);
    assert!(ipc.sent_commands().is_empty());

    // update_ctx 更新上下文后再次尝试
    ctrl.update_ctx(|c| *c = "empty".to_string());
    let out_empty = ctrl.switch_episode(1);
    assert!(matches!(out_empty, SwitchOutcome::NoPlayableStream { .. }));
    assert_eq!(ctrl.current_index(), 0);
    assert!(ipc.sent_commands().is_empty());

    ctrl.update_ctx(|c| *c = "ok".to_string());
    let out_ok = ctrl.switch_episode(1);
    assert!(matches!(
        out_ok,
        SwitchOutcome::Switched {
            target_index: 1,
            ..
        }
    ));
    assert_eq!(ctrl.current_index(), 1);
}

#[test]
fn start_ipc_monitor_dispatches_event_and_stops_cleanly() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();
    let resolver: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.mp4", ep.bvid),
            audio_url: None,
            video_desc: "1080p".to_string(),
            audio_desc: None,
        })
    });

    let ctrl = Arc::new(EpisodeController::new(
        ipc.clone(),
        clock,
        resolver,
        CoordinatorTimeouts::default(),
    ));
    ctrl.set_episodes(sample_episodes(3), 0, None);

    let session_sent = Arc::new(Mutex::new(Vec::new()));
    ipc.push_connect_result(Ok(Box::new(MockEventStream {
        sent: Arc::clone(&session_sent),
        incoming: VecDeque::from([
            Ok(MpvEventRead::Event(
                json!({"event": "client-message", "args": ["bili-nav", "next"]}),
            )),
            Ok(MpvEventRead::Eof),
        ]),
    })));

    let (tx, rx) = mpsc::channel();
    let handle = ctrl.start_ipc_monitor(move |outcome| {
        let _ = tx.send(outcome);
    });

    let outcome = rx.recv().expect("monitor must forward switch outcome");
    assert!(matches!(
        outcome,
        SwitchOutcome::Switched {
            target_index: 1,
            direction: 1,
            ..
        }
    ));
    handle.stop();
    assert_eq!(ctrl.current_index(), 1);
    assert_eq!(
        *session_sent.lock().unwrap(),
        vec![MpvCommand::observe_property(EOF_OBSERVE_ID, "eof-reached")]
    );
}

// ============================================================================
// P1-1 专项测试：连续超时期间置位停止标志干净退出 & 断开后确实睡重连间隔
// ============================================================================

struct TimeoutThenStopStream {
    stop_flag: Arc<AtomicBool>,
    stop_on_call: usize,
    reads: Arc<AtomicUsize>,
}

impl MpvEventStream for TimeoutThenStopStream {
    fn send_command(&mut self, _cmd: &MpvCommand) -> PlatformResult<()> {
        Ok(())
    }

    fn read_event(&mut self) -> PlatformResult<MpvEventRead> {
        let n = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= self.stop_on_call {
            self.stop_flag.store(true, Ordering::Release);
        }
        Ok(MpvEventRead::Timeout)
    }
}

#[test]
fn ipc_session_exits_cleanly_on_stop_during_timeouts_and_disconnect_backs_off() {
    let ipc = MockMpvIpc::new("mock://ipc");
    let clock = FakeClock::new();
    let resolver: Arc<dyn EpisodeStreamResolver<()>> = Arc::new(|ep: &Episode, _: Option<&()>| {
        Ok(ResolvedEpisodeStream {
            video_url: format!("https://cdn.invalid/{}.mp4", ep.bvid),
            audio_url: None,
            video_desc: "1080p".to_string(),
            audio_desc: None,
        })
    });
    let ctrl = EpisodeController::new(
        ipc.clone(),
        clock.clone(),
        resolver,
        CoordinatorTimeouts::default(),
    );

    // 1. 连续读超时期间置位 stop：会话在第 3 次超时后立刻退出，且不睡重连间隔
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    ipc.push_connect_result(Ok(Box::new(TimeoutThenStopStream {
        stop_flag: Arc::clone(&stop),
        stop_on_call: 3,
        reads: Arc::clone(&reads),
    })));
    let step_stop = ctrl.poll_ipc_monitor_once(&stop, |_| {});
    assert_eq!(step_stop, IpcMonitorStep::Stopped);
    assert_eq!(reads.load(Ordering::Relaxed), 3);
    assert!(
        clock.sleeps().is_empty(),
        "stopped session must exit immediately without sleeping reconnect interval"
    );

    // 2. 对端连接后立刻 EOF（空转风险场景）：未停止时必须按重连间隔 1.5s 退避
    let stop2 = AtomicBool::new(false);
    let sent_rec = Arc::new(Mutex::new(Vec::new()));
    ipc.push_connect_result(Ok(Box::new(MockEventStream {
        sent: sent_rec,
        incoming: VecDeque::from([Ok(MpvEventRead::Eof)]),
    })));
    let step_disc = ctrl.poll_ipc_monitor_once(&stop2, |_| {});
    assert_eq!(step_disc, IpcMonitorStep::Disconnected);
    assert_eq!(clock.sleeps(), vec![Duration::from_millis(1500)]);
}

// ============================================================================
// P1-2 专项测试：跟踪 PID 安全绳（防 PID 复用误杀）
// ============================================================================

#[test]
fn tracked_pid_safety_rope_prevents_pid_reuse_mis_kill() {
    let timeouts = CoordinatorTimeouts::default();
    let expected = Path::new("/opt/biliyt/mpv-portable/mpv");

    // 1. 跟踪 PID 存活但在候选列表里路径是异路径独立程序：不调 terminate 也不调 force_kill
    {
        let ipc = MockMpvIpc::new("mock://ipc");
        let guard = MockProcessGuard::new(
            true,
            vec![ProcessInfo {
                pid: 700,
                exe_path: Some(PathBuf::from("/usr/bin/mpv")),
            }],
        );
        guard.set_pid_alive_ticks(700, usize::MAX);
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected,
            Some(700),
            clock.as_ref(),
            &timeouts,
        );
        assert!(matches!(
            report.tracked_outcome,
            TrackedProcessOutcome::SkippedUnverified { pid: 700, .. }
        ));
        assert!(guard.terminated_pids().is_empty());
        assert!(guard.force_killed_pids().is_empty());
        assert!(!report.warnings.is_empty());
    }

    // 2. 跟踪 PID 存活但取不到路径（exe_path: None）：同样不碰，记告警
    {
        let ipc = MockMpvIpc::new("mock://ipc");
        let guard = MockProcessGuard::new(
            true,
            vec![ProcessInfo {
                pid: 701,
                exe_path: None,
            }],
        );
        guard.set_pid_alive_ticks(701, usize::MAX);
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected,
            Some(701),
            clock.as_ref(),
            &timeouts,
        );
        assert!(matches!(
            report.tracked_outcome,
            TrackedProcessOutcome::SkippedUnverified { pid: 701, .. }
        ));
        assert!(guard.terminated_pids().is_empty());
        assert!(guard.force_killed_pids().is_empty());
        assert!(!report.warnings.is_empty());
    }

    // 3. 跟踪 PID 不在候选列表中（即使 PID 已被非 mpv 程序复用导致 is_pid_alive=true）：按 AlreadyExited 处理，不碰
    {
        let ipc = MockMpvIpc::new("mock://ipc");
        let guard = MockProcessGuard::new(true, Vec::new());
        guard.set_pid_alive_ticks(702, usize::MAX);
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected,
            Some(702),
            clock.as_ref(),
            &timeouts,
        );
        assert_eq!(
            report.tracked_outcome,
            TrackedProcessOutcome::AlreadyExited { pid: 702 }
        );
        assert!(guard.terminated_pids().is_empty());
        assert!(guard.force_killed_pids().is_empty());
    }

    // 4. 枚举候选进程失败：同样不许杀，返回 SkippedUnverified 并记告警
    {
        let ipc = MockMpvIpc::new("mock://ipc");
        let guard = MockProcessGuard::new(true, Vec::new());
        guard.set_fail_list();
        guard.set_pid_alive_ticks(703, usize::MAX);
        let clock = FakeClock::new();

        let report = evict_previous_mpv(
            ipc.as_ref(),
            &guard,
            expected,
            Some(703),
            clock.as_ref(),
            &timeouts,
        );
        assert!(matches!(
            report.tracked_outcome,
            TrackedProcessOutcome::SkippedUnverified { pid: 703, .. }
        ));
        assert!(guard.terminated_pids().is_empty());
        assert!(guard.force_killed_pids().is_empty());
        assert!(!report.warnings.is_empty());
    }
}
