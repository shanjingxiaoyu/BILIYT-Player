//! 播放引擎接缝与串行后台工作线程。
//!
//! 真实播放编排（取流、清退旧 mpv、起播、管道就绪验证、`EpisodeController`）将在后续接入，
//! 届时只需实现 [`PlaybackEngine`] 并注入 [`PlaybackWorker`]。
//! 工作线程串行处理播放队列，慢播放绝不阻塞 GUI 线程或剪贴板监听入队。
//! 退出时只停止工作线程自身，绝不杀 mpv（红线 13）。

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use biliyt_core::link::MatchedLink;
use biliyt_net::CancelToken;
use biliyt_platform::Sessdata;
use biliyt_runtime::playback::PagePausedFlag;

use crate::state::HistoryEntry;

/// 退出停止工作线程时的有界等待上限（超时则放弃 join，防止卡死在 yt-dlp/网络里假死）。
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_millis(250);

/// 同一链接在成功入队后的重复点击合并冷却窗口（默认 1 秒）。
pub const DEFAULT_COALESCE_COOLDOWN: Duration = Duration::from_secs(1);

type LinkKey = (&'static str, String, Option<u32>);

fn link_key(link: &MatchedLink) -> LinkKey {
    (link.kind.as_str(), link.id.clone(), link.page)
}

/// `PlaybackWorker::enqueue` 的入队结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    /// 已成功放入队列等待播放。
    Enqueued,
    /// 同一链接正在排队/处理中，或仍在冷却窗口内，已合并丢弃。
    Coalesced,
}

#[derive(Default)]
struct CoalesceState {
    active: HashMap<LinkKey, PagePausedFlag>,
    last_enqueued: HashMap<LinkKey, Instant>,
}

struct ActiveKeyGuard {
    state: Arc<Mutex<CoalesceState>>,
    key: Option<LinkKey>,
}

impl Drop for ActiveKeyGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active.remove(&key);
        }
    }
}

/// 工作线程/播放引擎回投给 GUI 主线程的纯事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    Log(String),
    History(HistoryEntry),
}

/// 播放编排接缝：由工作线程独占持有（可内部持有 mpv 进程句柄与 `EpisodeController`）。
pub trait PlaybackEngine: Send {
    /// 处理一条已识别的视频链接，过程中通过 `events` 回投日志与历史记录。
    fn play(&mut self, link: &MatchedLink, events: &Sender<EngineEvent>);

    /// 带共享「页面已暂停」标志处理一条链接（默认忽略标志并转发至 [`Self::play`]）。
    fn play_with_page_paused(
        &mut self,
        link: &MatchedLink,
        _page_paused: &PagePausedFlag,
        events: &Sender<EngineEvent>,
    ) {
        self.play(link, events);
    }

    /// 重新登录后热更新登录态凭据（实现方须同步更新切集上下文）。
    fn update_sessdata(&mut self, sessdata: &Sessdata);

    /// 可选暴露协作式取消令牌，供 [`PlaybackWorker::stop`] 在等待前先触发取消。
    fn cancel_token(&self) -> Option<CancelToken> {
        None
    }
}

/// 尚未接入播放编排时的降级引擎实现。
#[derive(Debug, Default)]
pub struct UnavailablePlaybackEngine;

impl PlaybackEngine for UnavailablePlaybackEngine {
    fn play(&mut self, link: &MatchedLink, events: &Sender<EngineEvent>) {
        let _ = events.send(EngineEvent::Log(format!(
            "[*] 当前版本尚未接入播放功能，暂无法起播（已识别 {}:{}）。",
            link.kind.as_str(),
            link.id
        )));
    }

    fn update_sessdata(&mut self, _sessdata: &Sessdata) {}
}

enum WorkerCommand {
    Play(MatchedLink, PagePausedFlag),
    UpdateSessdata(Sessdata),
    Stop,
}

/// 串行播放队列工作线程句柄。
///
/// 退出语义：先置位取消令牌（若引擎提供），再发 `Stop` 并在 `stop_timeout` 内短等；
/// 若工作线程仍卡在慢 I/O 中，超时即放弃句柄（detach），绝不阻塞退出。
pub struct PlaybackWorker {
    cmd_tx: Sender<WorkerCommand>,
    event_rx: Receiver<EngineEvent>,
    done_rx: Option<Receiver<()>>,
    join: Option<JoinHandle<()>>,
    stop_timeout: Duration,
    cancel_token: Option<CancelToken>,
    coalesce: Arc<Mutex<CoalesceState>>,
    coalesce_cooldown: Duration,
}

impl PlaybackWorker {
    /// 启动串行工作线程并把 `engine` 交给它独占持有（使用默认短超时与 1 秒合并冷却）。
    pub fn spawn(engine: Box<dyn PlaybackEngine>, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::spawn_with_options(
            engine,
            wake,
            DEFAULT_STOP_TIMEOUT,
            DEFAULT_COALESCE_COOLDOWN,
        )
    }

    /// 启动串行工作线程并显式指定退出等待上限（便于测试）。
    pub fn spawn_with_stop_timeout(
        engine: Box<dyn PlaybackEngine>,
        wake: impl Fn() + Send + Sync + 'static,
        stop_timeout: Duration,
    ) -> Self {
        Self::spawn_with_options(engine, wake, stop_timeout, DEFAULT_COALESCE_COOLDOWN)
    }

    /// 启动串行工作线程并显式指定退出等待上限与请求合并冷却窗口（便于测试）。
    pub fn spawn_with_options(
        mut engine: Box<dyn PlaybackEngine>,
        wake: impl Fn() + Send + Sync + 'static,
        stop_timeout: Duration,
        coalesce_cooldown: Duration,
    ) -> Self {
        let cancel_token = engine.cancel_token();
        let coalesce = Arc::new(Mutex::new(CoalesceState::default()));
        let coalesce_worker = Arc::clone(&coalesce);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let join = thread::Builder::new()
            .name("biliyt-play-worker".to_string())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WorkerCommand::Play(link, page_paused) => {
                            let _active_guard = ActiveKeyGuard {
                                state: Arc::clone(&coalesce_worker),
                                key: Some(link_key(&link)),
                            };
                            let label = match link.page {
                                Some(p) => format!("{}:{} (P{p})", link.kind.as_str(), link.id),
                                None => format!("{}:{}", link.kind.as_str(), link.id),
                            };
                            let _ = event_tx.send(EngineEvent::Log(format!(">> {label}")));
                            wake();
                            engine.play_with_page_paused(&link, &page_paused, &event_tx);
                            wake();
                        }
                        WorkerCommand::UpdateSessdata(sd) => {
                            engine.update_sessdata(&sd);
                        }
                        WorkerCommand::Stop => break,
                    }
                }
                let _ = done_tx.send(());
            })
            .ok();

        Self {
            cmd_tx,
            event_rx,
            done_rx: Some(done_rx),
            join,
            stop_timeout,
            cancel_token,
            coalesce,
            coalesce_cooldown,
        }
    }

    /// 异步入队一条待播链接（永不阻塞 UI 或监听线程），同键在队列/处理中或冷却期内自动合并。
    /// 无标志入口：用于剪贴板监听、Ctrl+V、「刷新监听」等没有脚本参与的路径。
    pub fn enqueue(&self, link: MatchedLink) -> EnqueueResult {
        self.enqueue_with_page_paused(link, false)
    }

    /// 异步入队一条带「油猴脚本已同步暂停页面」标志的待播链接。
    ///
    /// 若同键仍在活跃中（排队或处理中）且本次 `page_paused` 为真，会把已有请求的共享标志
    /// 原地升为真（只升不降），随后照常返回 [`EnqueueResult::Coalesced`]；
    /// 若请求已跑完、仅处于冷却窗口内，则维持原合并丢弃行为（残余窗口无在途请求可并）。
    pub fn enqueue_with_page_paused(&self, link: MatchedLink, page_paused: bool) -> EnqueueResult {
        let key = link_key(&link);
        let now = Instant::now();
        let flag = {
            let mut guard = self.coalesce.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.active.get(&key) {
                if page_paused {
                    existing.mark_paused();
                }
                return EnqueueResult::Coalesced;
            }
            if let Some(&prev) = guard.last_enqueued.get(&key) {
                if now.saturating_duration_since(prev) < self.coalesce_cooldown {
                    return EnqueueResult::Coalesced;
                }
            }
            if guard.last_enqueued.len() > 64 {
                let cooldown = self.coalesce_cooldown;
                guard
                    .last_enqueued
                    .retain(|_, ts| now.saturating_duration_since(*ts) < cooldown);
            }
            let flag = PagePausedFlag::new(page_paused);
            guard.active.insert(key.clone(), flag.clone());
            guard.last_enqueued.insert(key.clone(), now);
            flag
        };
        if self.cmd_tx.send(WorkerCommand::Play(link, flag)).is_err() {
            let mut guard = self.coalesce.lock().unwrap_or_else(|e| e.into_inner());
            guard.active.remove(&key);
            guard.last_enqueued.remove(&key);
            return EnqueueResult::Coalesced;
        }
        EnqueueResult::Enqueued
    }

    /// 通知播放引擎热更新 `SESSDATA`。
    pub fn update_sessdata(&self, sessdata: Sessdata) {
        let _ = self.cmd_tx.send(WorkerCommand::UpdateSessdata(sessdata));
    }

    /// 非阻塞排空所有引擎回投事件。
    pub fn drain_events(&self) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// 停止工作线程（先置位取消令牌，不杀任何 mpv 进程，且绝不无限阻塞在慢网络/子进程里）。
    pub fn stop(&mut self) {
        if let Some(token) = self.cancel_token.as_ref() {
            token.cancel();
        }
        let _ = self.cmd_tx.send(WorkerCommand::Stop);
        let Some(handle) = self.join.take() else {
            self.done_rx = None;
            return;
        };
        if let Some(done_rx) = self.done_rx.take() {
            match done_rx.recv_timeout(self.stop_timeout) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                }
                Err(RecvTimeoutError::Timeout) => {
                    // 线程正阻塞在慢 I/O / 收尾中：放弃 join（detach），随进程退出。
                    drop(handle);
                }
            }
        } else {
            drop(handle);
        }
    }
}

impl Drop for PlaybackWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliyt_core::link::LinkKind;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct RecordingEngine {
        played: Arc<Mutex<Vec<String>>>,
        sessdata_updates: Arc<Mutex<usize>>,
    }

    impl PlaybackEngine for RecordingEngine {
        fn play(&mut self, link: &MatchedLink, events: &Sender<EngineEvent>) {
            self.played.lock().unwrap().push(link.id.clone());
            let _ = events.send(EngineEvent::History(HistoryEntry {
                time: "12:00".to_string(),
                platform: "B站".to_string(),
                vid: link.id.clone(),
                title: "假测试视频".to_string(),
                quality: "1080P".to_string(),
                audio: "AAC".to_string(),
            }));
        }

        fn update_sessdata(&mut self, _sessdata: &Sessdata) {
            *self.sessdata_updates.lock().unwrap() += 1;
        }
    }

    #[test]
    fn worker_processes_links_serially_and_updates_sessdata() {
        let played = Arc::new(Mutex::new(Vec::new()));
        let updates = Arc::new(Mutex::new(0usize));
        let mut worker = PlaybackWorker::spawn(
            Box::new(RecordingEngine {
                played: Arc::clone(&played),
                sessdata_updates: Arc::clone(&updates),
            }),
            || {},
        );

        worker.enqueue(MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1111111111".to_string(),
            page: Some(1),
        });
        worker.enqueue(MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        });
        worker.update_sessdata(Sessdata::new("FAKE_SESSION_UPDATE"));

        let start = Instant::now();
        let mut history_count = 0usize;
        while start.elapsed() < Duration::from_secs(2) && history_count < 2 {
            for ev in worker.drain_events() {
                if matches!(ev, EngineEvent::History(_)) {
                    history_count += 1;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        worker.stop();
        assert_eq!(
            *played.lock().unwrap(),
            vec!["BV1111111111".to_string(), "dQw4w9WgXcQ".to_string()]
        );
        assert_eq!(history_count, 2);
        assert_eq!(*updates.lock().unwrap(), 1);
    }

    #[test]
    fn unavailable_engine_emits_user_friendly_notice() {
        let mut worker = PlaybackWorker::spawn(Box::new(UnavailablePlaybackEngine), || {});
        worker.enqueue(MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1xx411c7mD".to_string(),
            page: Some(1),
        });

        let start = Instant::now();
        let mut saw_notice = false;
        while start.elapsed() < Duration::from_secs(2) && !saw_notice {
            for ev in worker.drain_events() {
                if let EngineEvent::Log(msg) = ev {
                    if msg.contains("尚未接入播放功能") {
                        assert!(!msg.contains("T11"));
                        saw_notice = true;
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        worker.stop();
        assert!(saw_notice);
    }

    struct BlockingEngine {
        entered_tx: Sender<()>,
        release_rx: Receiver<()>,
    }

    impl PlaybackEngine for BlockingEngine {
        fn play(&mut self, _link: &MatchedLink, _events: &Sender<EngineEvent>) {
            let _ = self.entered_tx.send(());
            let _ = self.release_rx.recv();
        }

        fn update_sessdata(&mut self, _sessdata: &Sessdata) {}
    }

    #[test]
    fn stop_and_drop_return_under_one_second_when_engine_is_blocked() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut worker = PlaybackWorker::spawn_with_stop_timeout(
            Box::new(BlockingEngine {
                entered_tx,
                release_rx,
            }),
            || {},
            Duration::from_millis(120),
        );
        worker.enqueue(MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker did not enter play()");

        let t0 = Instant::now();
        worker.stop();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "stop() took too long: {:?}",
            t0.elapsed()
        );
        // 幂等再调一次也不会等待
        let t1 = Instant::now();
        worker.stop();
        assert!(t1.elapsed() < Duration::from_millis(50));

        // 释放阻塞线程避免测试进程残留睡眠
        let _ = release_tx.send(());

        // 验证 Drop 路径同样不会卡死
        let (entered_tx2, entered_rx2) = mpsc::channel();
        let (release_tx2, release_rx2) = mpsc::channel();
        let worker2 = PlaybackWorker::spawn_with_stop_timeout(
            Box::new(BlockingEngine {
                entered_tx: entered_tx2,
                release_rx: release_rx2,
            }),
            || {},
            Duration::from_millis(120),
        );
        worker2.enqueue(MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        });
        entered_rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        let t2 = Instant::now();
        drop(worker2);
        assert!(t2.elapsed() < Duration::from_secs(1));
        let _ = release_tx2.send(());
    }

    struct CancellableBlockingEngine {
        token: CancelToken,
        entered_tx: Sender<()>,
        release_rx: Receiver<()>,
    }

    impl PlaybackEngine for CancellableBlockingEngine {
        fn play(&mut self, _link: &MatchedLink, _events: &Sender<EngineEvent>) {
            let _ = self.entered_tx.send(());
            let _ = self.release_rx.recv();
        }

        fn update_sessdata(&mut self, _sessdata: &Sessdata) {}

        fn cancel_token(&self) -> Option<CancelToken> {
            Some(self.token.clone())
        }
    }

    #[test]
    fn worker_coalesces_active_and_cooldown_duplicates_and_allows_after_cooldown() {
        let cooldown = Duration::from_millis(400);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut worker = PlaybackWorker::spawn_with_options(
            Box::new(BlockingEngine {
                entered_tx,
                release_rx,
            }),
            || {},
            Duration::from_millis(120),
            cooldown,
        );

        let bv1_p1 = MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1111111111".to_string(),
            page: Some(1),
        };
        let bv1_p2 = MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1111111111".to_string(),
            page: Some(2),
        };
        let yt = MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        };

        // 1) 首条入队成功，等待进入 play()（在入队返回后记下时刻，确保 >= 内部 last_enqueued）
        assert_eq!(worker.enqueue(bv1_p1.clone()), EnqueueResult::Enqueued);
        let first_enqueued_at = Instant::now();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // 2) 处理中同键合并；不同分 P / 不同平台不合并
        assert_eq!(worker.enqueue(bv1_p1.clone()), EnqueueResult::Coalesced);
        assert_eq!(worker.enqueue(bv1_p2.clone()), EnqueueResult::Enqueued);
        // 排队中同键也合并
        assert_eq!(worker.enqueue(bv1_p2.clone()), EnqueueResult::Coalesced);
        assert_eq!(worker.enqueue(yt), EnqueueResult::Enqueued);

        // 放行三条
        let _ = release_tx.send(());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = release_tx.send(());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = release_tx.send(());

        // 3) 冷却窗口内同键仍被合并（即便 worker 可能已处理完）
        assert!(
            first_enqueued_at.elapsed() < cooldown,
            "test setup exceeded cooldown window ({:?} >= {:?})",
            first_enqueued_at.elapsed(),
            cooldown
        );
        assert_eq!(worker.enqueue(bv1_p1.clone()), EnqueueResult::Coalesced);

        // 4) 按距首条入队还差多少冷却时间加余量睡眠，冷却过后同键可以重新入队
        let target = first_enqueued_at + cooldown + Duration::from_millis(40);
        if let Some(rem) = target.checked_duration_since(Instant::now()) {
            thread::sleep(rem);
        }
        assert_eq!(worker.enqueue(bv1_p1), EnqueueResult::Enqueued);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = release_tx.send(());
        worker.stop();
    }

    #[test]
    fn worker_stop_sets_engine_cancel_token() {
        let token = CancelToken::new();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut worker = PlaybackWorker::spawn_with_options(
            Box::new(CancellableBlockingEngine {
                token: token.clone(),
                entered_tx,
                release_rx,
            }),
            || {},
            Duration::from_millis(120),
            DEFAULT_COALESCE_COOLDOWN,
        );
        worker.enqueue(MatchedLink {
            kind: LinkKind::Youtube,
            id: "dQw4w9WgXcQ".to_string(),
            page: None,
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!token.is_cancelled());
        worker.stop();
        assert!(token.is_cancelled());
        let _ = release_tx.send(());
    }

    struct FlagCapturingBlockingEngine {
        entered_tx: Sender<()>,
        release_rx: Receiver<()>,
        observed_flags: Arc<Mutex<Vec<bool>>>,
    }

    impl PlaybackEngine for FlagCapturingBlockingEngine {
        fn play(&mut self, _link: &MatchedLink, _events: &Sender<EngineEvent>) {
            unreachable!("worker must dispatch via play_with_page_paused");
        }

        fn play_with_page_paused(
            &mut self,
            _link: &MatchedLink,
            page_paused: &PagePausedFlag,
            _events: &Sender<EngineEvent>,
        ) {
            let _ = self.entered_tx.send(());
            let _ = self.release_rx.recv();
            self.observed_flags
                .lock()
                .unwrap()
                .push(page_paused.is_paused());
        }

        fn update_sessdata(&mut self, _sessdata: &Sessdata) {}
    }

    #[test]
    fn coalescing_merges_page_paused_flag_into_active_request() {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut worker = PlaybackWorker::spawn_with_options(
            Box::new(FlagCapturingBlockingEngine {
                entered_tx,
                release_rx,
                observed_flags: Arc::clone(&observed),
            }),
            || {},
            Duration::from_millis(200),
            Duration::from_millis(200),
        );

        let bv = MatchedLink {
            kind: LinkKind::Bili,
            id: "BV1RACE12345".to_string(),
            page: Some(1),
        };

        // 1) 模拟剪贴板兜底先入队（page_paused = false），确定性卡住假引擎
        assert_eq!(
            worker.enqueue_with_page_paused(bv.clone(), false),
            EnqueueResult::Enqueued
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // 2) 协议请求随后到达（page_paused = true），被合并但必须把在途标志升为 true
        assert_eq!(
            worker.enqueue_with_page_paused(bv, true),
            EnqueueResult::Coalesced
        );

        // 3) 放行假引擎并等待完成，确认它看到的共享标志已升为 true
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while observed.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "engine did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        worker.stop();
        assert_eq!(*observed.lock().unwrap(), vec![true]);
    }
}
