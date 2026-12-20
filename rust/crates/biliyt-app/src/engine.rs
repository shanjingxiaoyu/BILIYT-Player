//! 播放引擎接缝与串行后台工作线程。
//!
//! 真实播放编排（取流、清退旧 mpv、起播、管道就绪验证、`EpisodeController`）将在后续接入，
//! 届时只需实现 [`PlaybackEngine`] 并注入 [`PlaybackWorker`]。
//! 工作线程串行处理播放队列，慢播放绝不阻塞 GUI 线程或剪贴板监听入队。
//! 退出时只停止工作线程自身，绝不杀 mpv（红线 13）。

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use biliyt_core::link::MatchedLink;
use biliyt_platform::Sessdata;

use crate::state::HistoryEntry;

/// 退出停止工作线程时的有界等待上限（超时则放弃 join，防止卡死在 yt-dlp/网络里假死）。
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_millis(250);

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

    /// 重新登录后热更新登录态凭据（实现方须同步更新切集上下文）。
    fn update_sessdata(&mut self, sessdata: &Sessdata);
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
    Play(MatchedLink),
    UpdateSessdata(Sessdata),
    Stop,
}

/// 串行播放队列工作线程句柄。
///
/// 退出语义（对齐 legacy 守护线程）：发 `Stop` 后仅在 `stop_timeout` 内短等；
/// 若工作线程正卡在慢网络 / `yt-dlp` 调用中，超时即放弃句柄（detach），绝不阻塞退出。
pub struct PlaybackWorker {
    cmd_tx: Sender<WorkerCommand>,
    event_rx: Receiver<EngineEvent>,
    done_rx: Option<Receiver<()>>,
    join: Option<JoinHandle<()>>,
    stop_timeout: Duration,
}

impl PlaybackWorker {
    /// 启动串行工作线程并把 `engine` 交给它独占持有（使用默认短超时停止策略）。
    pub fn spawn(engine: Box<dyn PlaybackEngine>, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::spawn_with_stop_timeout(engine, wake, DEFAULT_STOP_TIMEOUT)
    }

    /// 启动串行工作线程并显式指定退出等待上限（便于测试）。
    pub fn spawn_with_stop_timeout(
        mut engine: Box<dyn PlaybackEngine>,
        wake: impl Fn() + Send + Sync + 'static,
        stop_timeout: Duration,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let join = thread::Builder::new()
            .name("biliyt-play-worker".to_string())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WorkerCommand::Play(link) => {
                            let label = match link.page {
                                Some(p) => format!("{}:{} (P{p})", link.kind.as_str(), link.id),
                                None => format!("{}:{}", link.kind.as_str(), link.id),
                            };
                            let _ = event_tx.send(EngineEvent::Log(format!(">> {label}")));
                            wake();
                            engine.play(&link, &event_tx);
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
        }
    }

    /// 异步入队一条待播链接（永不阻塞 UI 或监听线程）。
    pub fn enqueue(&self, link: MatchedLink) {
        let _ = self.cmd_tx.send(WorkerCommand::Play(link));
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

    /// 停止工作线程（不杀任何 mpv 进程，且绝不无限阻塞在慢网络/子进程里）。
    pub fn stop(&mut self) {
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
                    // 线程正阻塞在慢 I/O / yt-dlp 中：放弃 join（detach），随进程退出。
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
}
