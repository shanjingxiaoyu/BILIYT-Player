//! B 站 API 同步直连客户端（`reqwest` + `rustls` + 显式 `.no_proxy()`）。
//!
//! 严格对应 `legacy/bili_clipboard_dolby.py` 的 `_fast_bili_api` / `init_bili_session` /
//! `resolve_*` / `get_cid_and_title` / `get_playurl*` / `fetch_episode_list`：
//! - 显式 `.no_proxy()`：彻底绕过环境变量与系统代理探测（避免 24s 代理延迟）。
//! - 凭证不落盘、不打印：`SESSDATA` 仅通过请求 `Cookie` 头发送，不在任何日志或错误中回显。

use crate::http_util::{build_direct_client, is_timeout_error, read_text_response};
use biliyt_core::api::{
    parse_episode_list_bili, parse_episode_list_season, parse_media_first, parse_media_season_id,
    parse_nav, parse_playurl_data, parse_playurl_pgc, parse_season_episode, parse_season_first,
    parse_view_cid_title, ApiError, MEDIA_NO_EPISODES_ERR,
};
use biliyt_core::episode::Episode;
use biliyt_core::mpv::{REFERER, UA};
use biliyt_core::wbi::{enc_wbi, encode_query};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, COOKIE, ORIGIN, REFERER as HDR_REFERER, USER_AGENT};
use serde_json::Value;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_BILI_API_BASE: &str = "https://api.bilibili.com";
const BILI_ORIGIN: &str = "https://www.bilibili.com";
const DEFAULT_API_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_PLAYURL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct BiliClientConfig {
    pub base_url: String,
    pub timeout: Duration,
    pub playurl_timeout: Duration,
    /// 超时后额外重试次数（对照 `_fast_https_request` 默认 `retries = 1`）。
    pub timeout_retries: usize,
}

impl Default for BiliClientConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BILI_API_BASE.to_string(),
            timeout: DEFAULT_API_TIMEOUT,
            playurl_timeout: DEFAULT_PLAYURL_TIMEOUT,
            timeout_retries: 1,
        }
    }
}

#[derive(Debug)]
pub enum BiliNetError {
    ClientBuild(String),
    Timeout { attempts: usize },
    Transport(String),
    HttpStatus(u16),
    EmptyBody,
    InvalidJson(String),
    Api(ApiError),
}

impl fmt::Display for BiliNetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BiliNetError::ClientBuild(m) => write!(f, "创建 B 站 HTTP 客户端失败: {m}"),
            BiliNetError::Timeout { attempts } => {
                write!(f, "B 站 API 请求超时（尝试 {attempts} 次）")
            }
            BiliNetError::Transport(m) => write!(f, "B 站网络请求失败: {m}"),
            BiliNetError::HttpStatus(code) => write!(f, "B 站 API 返回 HTTP {code}"),
            BiliNetError::EmptyBody => write!(f, "B 站 API 返回空响应体"),
            BiliNetError::InvalidJson(m) => write!(f, "B 站 API JSON 解析失败: {m}"),
            BiliNetError::Api(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BiliNetError {}

impl From<ApiError> for BiliNetError {
    fn from(err: ApiError) -> Self {
        BiliNetError::Api(err)
    }
}

/// B 站 API 同步客户端（直连 `.no_proxy()`）。
pub struct BiliClient {
    client: Client,
    playurl_client: Client,
    base_url: String,
    timeout_retries: usize,
}

impl fmt::Debug for BiliClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BiliClient")
            .field("base_url", &self.base_url)
            .field("timeout_retries", &self.timeout_retries)
            .finish()
    }
}

impl BiliClient {
    pub fn new(config: BiliClientConfig) -> Result<Self, BiliNetError> {
        let client = build_direct_client(config.timeout)
            .map_err(|e| BiliNetError::ClientBuild(e.to_string()))?;
        let playurl_client = if config.playurl_timeout == config.timeout {
            client.clone()
        } else {
            build_direct_client(config.playurl_timeout)
                .map_err(|e| BiliNetError::ClientBuild(e.to_string()))?
        };
        Ok(Self {
            client,
            playurl_client,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            timeout_retries: config.timeout_retries,
        })
    }

    pub fn with_default() -> Result<Self, BiliNetError> {
        Self::new(BiliClientConfig::default())
    }

    fn get_json(
        &self,
        path_and_query: &str,
        sessdata: &str,
        use_playurl_timeout: bool,
    ) -> Result<Value, BiliNetError> {
        let url = if path_and_query.starts_with('/') {
            format!("{}{}", self.base_url, path_and_query)
        } else {
            format!("{}/{}", self.base_url, path_and_query)
        };
        let http = if use_playurl_timeout {
            &self.playurl_client
        } else {
            &self.client
        };
        let max_attempts = self.timeout_retries.saturating_add(1);
        for attempt in 1..=max_attempts {
            let mut req = http
                .get(&url)
                .header(USER_AGENT, UA)
                .header(HDR_REFERER, REFERER)
                .header(ORIGIN, BILI_ORIGIN)
                .header(ACCEPT, "application/json");
            if !sessdata.is_empty() {
                req = req.header(COOKIE, format!("SESSDATA={sessdata}"));
            }
            match req.send() {
                Ok(resp) => {
                    let (status, _, body) = match read_text_response(resp) {
                        Ok(res) => res,
                        Err(e) => {
                            if is_timeout_error(&e) {
                                if attempt < max_attempts {
                                    continue;
                                }
                                return Err(BiliNetError::Timeout {
                                    attempts: max_attempts,
                                });
                            }
                            return Err(BiliNetError::Transport(e.to_string()));
                        }
                    };
                    if !body.is_empty() {
                        if let Ok(json) = serde_json::from_str::<Value>(&body) {
                            return Ok(json);
                        }
                    }
                    if !(200..300).contains(&status) {
                        return Err(BiliNetError::HttpStatus(status));
                    }
                    if body.is_empty() {
                        return Err(BiliNetError::EmptyBody);
                    }
                    let json: Value = serde_json::from_str(&body)
                        .map_err(|e| BiliNetError::InvalidJson(e.to_string()))?;
                    return Ok(json);
                }
                Err(e) => {
                    if is_timeout_error(&e) {
                        if attempt < max_attempts {
                            continue;
                        }
                        return Err(BiliNetError::Timeout {
                            attempts: max_attempts,
                        });
                    }
                    return Err(BiliNetError::Transport(e.to_string()));
                }
            }
        }
        Err(BiliNetError::Timeout {
            attempts: max_attempts,
        })
    }

    /// `/x/web-interface/nav`：验证 SESSDATA 并提取 `(img_key, sub_key)`。
    pub fn init_session(&self, sessdata: &str) -> Result<(String, String), BiliNetError> {
        let j = self.get_json("/x/web-interface/nav", sessdata, false)?;
        Ok(parse_nav(&j)?)
    }

    /// `/pgc/view/web/season?ep_id=...` → `(bvid, cid, full_title)`。
    pub fn resolve_episode(
        &self,
        sessdata: &str,
        ep_id: i64,
    ) -> Result<(String, i64, String), BiliNetError> {
        let j = self.get_json(
            &format!("/pgc/view/web/season?ep_id={ep_id}"),
            sessdata,
            false,
        )?;
        Ok(parse_season_episode(&j, ep_id)?)
    }

    /// `/pgc/view/web/season?season_id=...` → `(bvid, cid, full_title)`。
    pub fn resolve_ss(
        &self,
        sessdata: &str,
        ss_id: i64,
    ) -> Result<(String, i64, String), BiliNetError> {
        let j = self.get_json(
            &format!("/pgc/view/web/season?season_id={ss_id}"),
            sessdata,
            false,
        )?;
        Ok(parse_season_first(&j)?)
    }

    /// `/pgc/review/user?media_id=...` → `(bvid, cid, full_title)`。
    /// 若媒体响应不含剧集但带有 `result.media.season_id`，则兜底查询 season 接口取第一集。
    pub fn resolve_md(
        &self,
        sessdata: &str,
        md_id: i64,
    ) -> Result<(String, i64, String), BiliNetError> {
        let j = self.get_json(
            &format!("/pgc/review/user?media_id={md_id}"),
            sessdata,
            false,
        )?;
        match parse_media_first(&j) {
            Ok(ep) => Ok(ep),
            Err(err) if err.message == MEDIA_NO_EPISODES_ERR => {
                if let Some(season_id) = parse_media_season_id(&j) {
                    self.resolve_ss(sessdata, season_id)
                } else {
                    Err(err.into())
                }
            }
            Err(err) => Err(err.into()),
        }
    }

    /// `/x/web-interface/view?bvid=...` → `(cid, title)`。
    pub fn get_cid_and_title(
        &self,
        sessdata: &str,
        bvid: &str,
        p: u32,
    ) -> Result<(i64, String), BiliNetError> {
        let qs = encode_query(&[("bvid".to_string(), bvid.to_string())]);
        let j = self.get_json(&format!("/x/web-interface/view?{qs}"), sessdata, false)?;
        Ok(parse_view_cid_title(&j, bvid, p)?)
    }

    /// 获取 BV 分 P 剧集列表。
    pub fn fetch_episode_list_bili(
        &self,
        sessdata: &str,
        bvid: &str,
    ) -> Result<Vec<Episode>, BiliNetError> {
        let qs = encode_query(&[("bvid".to_string(), bvid.to_string())]);
        let j = self.get_json(&format!("/x/web-interface/view?{qs}"), sessdata, false)?;
        Ok(parse_episode_list_bili(&j, bvid)?)
    }

    /// 获取番剧 EP / SS 全集列表。
    pub fn fetch_episode_list_season(
        &self,
        sessdata: &str,
        is_ep: bool,
        id: i64,
    ) -> Result<Vec<Episode>, BiliNetError> {
        let path = if is_ep {
            format!("/pgc/view/web/season?ep_id={id}")
        } else {
            format!("/pgc/view/web/season?season_id={id}")
        };
        let j = self.get_json(&path, sessdata, false)?;
        Ok(parse_episode_list_season(&j)?)
    }

    /// `/x/player/wbi/playurl`（使用显式 `wts`，便于测试确定性验证）。
    pub fn get_playurl_with_wts(
        &self,
        sessdata: &str,
        bvid: &str,
        cid: i64,
        img_key: &str,
        sub_key: &str,
        wts: i64,
    ) -> Result<Value, BiliNetError> {
        let params = [
            ("bvid".to_string(), bvid.to_string()),
            ("cid".to_string(), cid.to_string()),
            ("qn".to_string(), "126".to_string()),
            ("fnver".to_string(), "0".to_string()),
            ("fnval".to_string(), "4048".to_string()),
            ("fourk".to_string(), "1".to_string()),
        ];
        let signed = enc_wbi(&params, img_key, sub_key, wts);
        let qs = encode_query(&signed);
        let j = self.get_json(&format!("/x/player/wbi/playurl?{qs}"), sessdata, true)?;
        Ok(parse_playurl_data(&j)?)
    }

    /// `/x/player/wbi/playurl`（使用当前 Unix 秒级时间戳签名）。
    pub fn get_playurl(
        &self,
        sessdata: &str,
        bvid: &str,
        cid: i64,
        img_key: &str,
        sub_key: &str,
    ) -> Result<Value, BiliNetError> {
        let wts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.get_playurl_with_wts(sessdata, bvid, cid, img_key, sub_key, wts)
    }

    /// `/pgc/player/web/playurl`：番剧 PGC 播放地址。
    pub fn get_playurl_pgc(
        &self,
        sessdata: &str,
        bvid: &str,
        cid: i64,
    ) -> Result<Value, BiliNetError> {
        let qs = encode_query(&[
            ("bvid".to_string(), bvid.to_string()),
            ("cid".to_string(), cid.to_string()),
            ("qn".to_string(), "126".to_string()),
            ("fnver".to_string(), "0".to_string()),
            ("fnval".to_string(), "4048".to_string()),
            ("fourk".to_string(), "1".to_string()),
        ]);
        let j = self.get_json(&format!("/pgc/player/web/playurl?{qs}"), sessdata, true)?;
        Ok(parse_playurl_pgc(&j)?)
    }
}
