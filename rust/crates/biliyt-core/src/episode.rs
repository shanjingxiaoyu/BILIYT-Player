//! 切集状态机：对照 `_EPISODE_STATE` / `set|clear_episode_state` /
//! `update_episode_ctx` / `_switch_episode` 的纯判定部分 / `_handle_mpv_event`。
//!
//! 并发模型（原版两把锁）在组装层实现：状态锁只护读写、切集互斥非阻塞。
//! core 层只给状态与判定：代次 gen 核对保证「切集途中复制新链接」时旧切集作废。

use serde_json::Value;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Episode {
    pub bvid: String,
    pub cid: i64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    /// 无剧集上下文（空列表或 index=-1）：跳过切集。
    NoContext,
    /// 已到开头/末尾：保持原位。
    AtEdge { direction: i64 },
}

impl fmt::Display for SwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SwitchError::NoContext => write!(f, "无剧集上下文，跳过切集"),
            SwitchError::AtEdge { direction } => {
                write!(
                    f,
                    "已到{}，不切换",
                    if *direction < 0 { "开头" } else { "末尾" }
                )
            }
        }
    }
}
impl std::error::Error for SwitchError {}

/// 会话级剧集状态。`C` 为播放上下文（session/密钥/sessdata 等，组装层定义）。
#[derive(Debug, Clone)]
pub struct EpisodeState<C> {
    pub episodes: Vec<Episode>,
    pub index: i64,
    pub ctx: Option<C>,
    pub gen: u64,
}

impl<C> Default for EpisodeState<C> {
    fn default() -> Self {
        Self {
            episodes: Vec::new(),
            index: -1,
            ctx: None,
            gen: 0,
        }
    }
}

impl<C> EpisodeState<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录剧集列表与上下文；index 越界归 0（空列表也归 0，与原版一致）。gen+1。
    pub fn set(&mut self, episodes: Vec<Episode>, index: i64, ctx: Option<C>) {
        self.index = if 0 <= index && (index as usize) < episodes.len() {
            index
        } else {
            0
        };
        self.episodes = episodes;
        self.ctx = ctx;
        self.gen += 1;
    }

    /// 清空（播 YouTube/无剧集页面前必须调用，否则旧列表会串集）。gen+1 使在途切集作废。
    pub fn clear(&mut self) {
        self.episodes.clear();
        self.index = -1;
        self.ctx = None;
        self.gen += 1;
    }

    /// 更新上下文（重新登录后同步）；无上下文则忽略。
    pub fn update_ctx(&mut self, f: impl FnOnce(&mut C)) {
        if let Some(ctx) = self.ctx.as_mut() {
            f(ctx);
        }
    }

    /// 计算切集目标：Ok((target, episode, gen))；调用方取流后须用 gen 核对再 commit。
    pub fn switch_target(&self, direction: i64) -> Result<(usize, Episode, u64), SwitchError> {
        if self.episodes.is_empty() || self.index < 0 {
            return Err(SwitchError::NoContext);
        }
        let Some(target) = self.index.checked_add(direction) else {
            return Err(SwitchError::AtEdge { direction });
        };
        if target < 0 || target as usize >= self.episodes.len() {
            return Err(SwitchError::AtEdge { direction });
        }
        Ok((
            target as usize,
            self.episodes[target as usize].clone(),
            self.gen,
        ))
    }

    pub fn is_stale(&self, gen: u64) -> bool {
        self.gen != gen
    }

    /// 切集成功后推进 index；gen 已变（途中换了新内容）则不写，返回 false。
    pub fn commit(&mut self, target: usize, gen: u64) -> bool {
        if self.gen != gen || target >= self.episodes.len() {
            return false;
        }
        self.index = target as i64;
        true
    }
}

/// MPV IPC 事件 → 切集方向。主信号 eof-reached 属性（id=2）变 true；
/// end-file reason=eof 仅兜底。keep-open=yes 下 end-file 不发送，勿只靠它。
pub fn mpv_event_action(
    event: &str,
    id: Option<i64>,
    data_bool: Option<bool>,
    reason: Option<&str>,
) -> Option<i64> {
    match event {
        "property-change" if id == Some(2) && data_bool == Some(true) => Some(1),
        "end-file" if reason == Some("eof") => Some(1),
        _ => None,
    }
}

/// 从 mpv IPC JSON 事件对象直接解析切集方向（严格要求 `data` 为布尔值 `true`）。
pub fn mpv_event_action_json(ev: &Value) -> Option<i64> {
    let event = ev.get("event").and_then(Value::as_str).unwrap_or("");
    let id = ev.get("id").and_then(Value::as_i64);
    let data_bool = ev.get("data").and_then(Value::as_bool);
    let reason = ev.get("reason").and_then(Value::as_str);
    mpv_event_action(event, id, data_bool, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eps(n: usize) -> Vec<Episode> {
        (0..n)
            .map(|k| Episode {
                bvid: format!("BV{k}"),
                cid: k as i64,
                title: format!("第{k}集"),
            })
            .collect()
    }

    #[test]
    fn set_index_clamp_and_gen() {
        let mut st: EpisodeState<()> = EpisodeState::new();
        assert_eq!(st.index, -1);
        st.set(eps(3), 5, None);
        assert_eq!(st.index, 0);
        assert_eq!(st.gen, 1);
        st.set(vec![], 0, None);
        assert_eq!(st.index, 0);
        st.clear();
        assert_eq!(st.index, -1);
        assert_eq!(st.gen, 3);
    }

    #[test]
    fn switch_bounds_and_commit() {
        let mut st: EpisodeState<i32> = EpisodeState::new();
        assert_eq!(st.switch_target(1), Err(SwitchError::NoContext));
        st.set(eps(2), 0, Some(1));
        assert_eq!(
            st.switch_target(-1),
            Err(SwitchError::AtEdge { direction: -1 })
        );
        let (target, ep, gen) = st.switch_target(1).unwrap();
        assert_eq!((target, ep.cid), (1, 1));
        assert!(st.commit(target, gen));
        assert_eq!(st.index, 1);
        assert_eq!(
            st.switch_target(1),
            Err(SwitchError::AtEdge { direction: 1 })
        );
    }

    #[test]
    fn stale_gen_blocks_commit() {
        let mut st: EpisodeState<()> = EpisodeState::new();
        st.set(eps(3), 0, None);
        let (target, _, gen) = st.switch_target(1).unwrap();
        st.clear(); // 途中复制新链接
        assert!(st.is_stale(gen));
        assert!(!st.commit(target, gen));
        assert_eq!(st.index, -1);
    }

    #[test]
    fn update_ctx_only_when_present() {
        let mut st: EpisodeState<i32> = EpisodeState::new();
        st.update_ctx(|c| *c = 9);
        assert_eq!(st.ctx, None);
        st.set(eps(1), 0, Some(1));
        st.update_ctx(|c| *c = 9);
        assert_eq!(st.ctx, Some(9));
    }

    #[test]
    fn mpv_events() {
        assert_eq!(
            mpv_event_action("property-change", Some(2), Some(true), None),
            Some(1)
        );
        assert_eq!(
            mpv_event_action("property-change", Some(2), Some(false), None),
            None
        );
        assert_eq!(
            mpv_event_action("property-change", Some(1), Some(true), None),
            None
        );
        assert_eq!(
            mpv_event_action("end-file", None, None, Some("eof")),
            Some(1)
        );
        assert_eq!(mpv_event_action("end-file", None, None, Some("quit")), None);
    }

    #[test]
    fn review_switch_overflow_and_commit_bounds() {
        let mut st: EpisodeState<()> = EpisodeState::new();
        st.set(eps(3), 0, None);
        assert!(st.switch_target(i64::MAX).is_err());
        let gen = st.gen;
        assert!(!st.commit(99, gen));
        assert_eq!(st.index, 0);
    }
}
