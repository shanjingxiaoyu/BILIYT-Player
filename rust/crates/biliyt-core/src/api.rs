//! B 站 API 响应解析（JSON → 结构体）：对照 `bili_clipboard_dolby.py` 的
//! `init_bili_session` / `resolve_episode|ss|md` / `get_cid_and_title` /
//! `get_playurl*` / `fetch_episode_list` / `pick_streams_from_result`。
//!
//! 只解析、不发请求：网络层拿到 `serde_json::Value` 后喂进来。
//! Python `or` 语义统一保留：空字符串 / null / 缺失都视为「无」，继续走兜底。

use crate::episode::Episode;
use crate::pick::{pick_dolby_streams, Dash, DashStream, PickedStreams};
use serde_json::Value;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub code: i64,
    pub message: String,
}

impl ApiError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (code={})", self.message, self.code)
    }
}
impl std::error::Error for ApiError {}

fn s(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|x| !x.is_empty())
}
fn i(v: Option<&Value>) -> Option<i64> {
    v.and_then(|x| {
        x.as_i64()
            .or_else(|| x.as_str().and_then(|t| t.parse().ok()))
    })
}

/// 校验顶层 code；非 0 按原版文案报错（context 为「获取视频信息失败」等前缀）。
/// 缺 code 按原版 `j.get("code") != 0` 报错（None != 0），不得当成功。
fn code_of(j: &Value) -> i64 {
    i(j.get("code")).unwrap_or(-1)
}

fn check_code(j: &Value, context: &str) -> Result<(), ApiError> {
    let code = code_of(j);
    if code != 0 {
        let msg = s(j.get("message")).unwrap_or("unknown");
        return Err(ApiError::new(code, format!("{context}: {msg}")));
    }
    Ok(())
}

/// nav 响应 → (img_key, sub_key)。code!=0 即 SESSDATA 无效
/// （原版 `SessdataInvalid`：仅此触发扫码重登，网络异常不得删登录态）。
pub fn parse_nav(j: &Value) -> Result<(String, String), ApiError> {
    let code = code_of(j);
    if code != 0 {
        let msg = s(j.get("message")).unwrap_or("unknown");
        return Err(ApiError::new(
            code,
            format!("SESSDATA 过期或无效 (code={code}): {msg}"),
        ));
    }
    let wbi = j.get("data").and_then(|d| d.get("wbi_img"));
    let key_of = |field: &str| -> String {
        let url = wbi.and_then(|w| s(w.get(field))).unwrap_or("");
        let file = url.rsplit('/').next().unwrap_or("");
        file.split('.').next().unwrap_or("").to_string()
    };
    Ok((key_of("img_url"), key_of("sub_url")))
}

/// view 响应 → (cid, 组合标题)。多 P 命中标 P{p}，越界回退第 1 P 并标其页码。
pub fn parse_view_cid_title(j: &Value, bvid: &str, p: u32) -> Result<(i64, String), ApiError> {
    check_code(j, "获取视频信息失败")?;
    let data = j.get("data").cloned().unwrap_or(Value::Null);
    let base = s(data.get("title")).unwrap_or(bvid).to_string();
    let pages = data
        .get("pages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pages.is_empty() {
        let cid = i(data.get("cid")).ok_or_else(|| ApiError::new(-1, "view 响应缺 cid"))?;
        return Ok((cid, base));
    }
    let target = pages
        .iter()
        .find(|pg| i(pg.get("page")) == Some(p as i64))
        .unwrap_or(&pages[0]);
    let page_no = i(target.get("page")).unwrap_or(1);
    let cid = i(target.get("cid")).ok_or_else(|| ApiError::new(-1, "分 P 缺 cid"))?;
    if pages.len() > 1 {
        let part = s(target.get("part")).unwrap_or("").trim();
        let title = if part.is_empty() {
            format!("{base} - P{page_no}")
        } else {
            format!("{base} - P{page_no} {part}")
        };
        Ok((cid, title))
    } else {
        Ok((cid, base))
    }
}

fn ep_title(ep: &Value) -> String {
    if let Some(t) = s(ep.get("long_title")).or_else(|| s(ep.get("share_copy"))) {
        return t.to_string();
    }
    let t = ep
        .get("title")
        .map(|v| match v {
            Value::String(x) if !x.is_empty() => x.clone(),
            Value::Number(n) => n.to_string(),
            _ => "?".to_string(),
        })
        .unwrap_or_else(|| "?".to_string());
    format!("第{t}集")
}

fn season_episodes(j: &Value, context: &str) -> Result<(String, Vec<Value>), ApiError> {
    check_code(j, context)?;
    let result = j.get("result").cloned().unwrap_or(Value::Null);
    let season = s(result.get("season_title"))
        .or_else(|| s(result.get("title")))
        .unwrap_or("")
        .to_string();
    let eps = result
        .get("episodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok((season, eps))
}

fn ep_fields(ep: &Value) -> Result<(String, i64, String), ApiError> {
    let bvid = s(ep.get("bvid"))
        .ok_or_else(|| ApiError::new(-1, "剧集缺 bvid"))?
        .to_string();
    let cid = i(ep.get("cid")).ok_or_else(|| ApiError::new(-1, "剧集缺 cid"))?;
    Ok((bvid, cid, ep_title(ep)))
}

fn ep_tuple(season: &str, ep: &Value) -> Result<(String, i64, String), ApiError> {
    let (bvid, cid, t) = ep_fields(ep)?;
    let full = if season.is_empty() {
        t
    } else {
        format!("{season} - {t}")
    };
    Ok((bvid, cid, full))
}

/// Python `resolve_ss` / `resolve_md` 现版行为：无论 `prefix` 是否为空均无条件拼接 `"{prefix} - {ep_t}"`。
fn ep_tuple_unconditional(prefix: &str, ep: &Value) -> Result<(String, i64, String), ApiError> {
    let (bvid, cid, t) = ep_fields(ep)?;
    Ok((bvid, cid, format!("{prefix} - {t}")))
}

/// pgc/view/web/season?ep_id= → 指定集 (bvid, cid, 全标题)。
pub fn parse_season_episode(j: &Value, ep_id: i64) -> Result<(String, i64, String), ApiError> {
    let (season, eps) = season_episodes(j, "获取番剧信息失败")?;
    let ep = eps
        .iter()
        .find(|e| i(e.get("id")) == Some(ep_id))
        .ok_or_else(|| ApiError::new(-1, format!("未找到 EP {ep_id}")))?;
    ep_tuple(&season, ep)
}

/// pgc/view/web/season?season_id= → 第一集。
/// 对齐 Python `resolve_ss` 现版行为：即使 `season_title` 为空也拼接 `" - <ep_title>"`。
pub fn parse_season_first(j: &Value) -> Result<(String, i64, String), ApiError> {
    let (season, eps) = season_episodes(j, "获取番剧合集失败")?;
    let ep = eps
        .first()
        .ok_or_else(|| ApiError::new(-1, "该合集下没有剧集"))?;
    ep_tuple_unconditional(&season, ep)
}

/// `parse_media_first` 在 media 响应不含剧集时返回的错误文案。
pub const MEDIA_NO_EPISODES_ERR: &str = "该媒体页下没有剧集";

/// pgc/review/user?media_id= → 第一集（media.episodes 优先，兜底 result.episodes）。
/// 对齐 Python `resolve_md` 现版行为：即使 `media_title` 为空也拼接 `" - <ep_title>"`。
pub fn parse_media_first(j: &Value) -> Result<(String, i64, String), ApiError> {
    check_code(j, "获取媒体信息失败")?;
    let result = j.get("result").cloned().unwrap_or(Value::Null);
    let media = result.get("media").cloned().unwrap_or(Value::Null);
    let title = s(media.get("title"))
        .or_else(|| s(result.get("title")))
        .unwrap_or("")
        .to_string();
    let eps = media
        .get("episodes")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| result.get("episodes").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    let ep = eps
        .first()
        .ok_or_else(|| ApiError::new(-1, MEDIA_NO_EPISODES_ERR))?;
    ep_tuple_unconditional(&title, ep)
}

/// 从 `pgc/review/user?media_id=` 响应提取 `result.media.season_id`（正整数，沿用 `i()` 兼容数字字符串）。
/// 缺失、非正数或类型非法时返回 `None`。
pub fn parse_media_season_id(j: &Value) -> Option<i64> {
    let media = j.get("result").and_then(|r| r.get("media"))?;
    i(media.get("season_id")).filter(|&id| id > 0)
}

/// 剧集列表：BV 分 P（view 响应）。
pub fn parse_episode_list_bili(j: &Value, bvid: &str) -> Result<Vec<Episode>, ApiError> {
    check_code(j, "获取视频信息失败")?;
    let data = j.get("data").cloned().unwrap_or(Value::Null);
    let base = s(data.get("title")).unwrap_or(bvid).to_string();
    let pages = data
        .get("pages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for pg in &pages {
        let cid = i(pg.get("cid")).ok_or_else(|| ApiError::new(-1, "分 P 缺 cid"))?;
        let title = if pages.len() > 1 {
            let part = s(pg.get("part")).unwrap_or("").trim();
            let page = i(pg.get("page"))
                .map(|n| n.to_string())
                .unwrap_or_else(|| "None".into());
            format!("{base} - P{page} {part}").trim_end().to_string()
        } else {
            base.clone()
        };
        out.push(Episode {
            bvid: bvid.to_string(),
            cid,
            title,
        });
    }
    Ok(out)
}

/// 剧集列表：番剧 EP/SS（season 响应，全集）。
pub fn parse_episode_list_season(j: &Value) -> Result<Vec<Episode>, ApiError> {
    let (season, eps) = season_episodes(j, "获取番剧信息失败")?;
    eps.iter()
        .map(|ep| {
            let (bvid, cid, title) = ep_tuple(&season, ep)?;
            Ok(Episode { bvid, cid, title })
        })
        .collect()
}

fn dash_stream(v: &Value) -> DashStream {
    let backups = |a: &str, b: &str| -> Vec<String> {
        v.get(a)
            .filter(|x| x.as_array().is_some_and(|arr| !arr.is_empty()))
            .or_else(|| v.get(b))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    DashStream {
        id: i(v.get("id")).unwrap_or(0).max(0) as u32,
        bandwidth: i(v.get("bandwidth")).unwrap_or(0).max(0) as u64,
        codecid: i(v.get("codecid")).and_then(|n| u32::try_from(n).ok()),
        codecs: s(v.get("codecs")).map(str::to_string),
        base_url: s(v.get("baseUrl"))
            .or_else(|| s(v.get("base_url")))
            .map(str::to_string),
        backup_url: backups("backupUrl", "backup_url"),
    }
}

fn dash_list(v: Option<&Value>) -> Vec<DashStream> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().map(dash_stream).collect())
        .unwrap_or_default()
}

/// playurl 的 dash 对象 → pick::Dash（字段命名驼峰/下划线双兼容）。
pub fn parse_dash(dash: &Value) -> Dash {
    let dolby = dash.get("dolby");
    Dash {
        video: dash_list(dash.get("video")),
        audio: dash_list(dash.get("audio")),
        dolby_video: dash_list(dolby.and_then(|d| d.get("video"))),
        dolby_audio: dash_list(dolby.and_then(|d| d.get("audio"))),
        flac_audio: dash
            .get("flac")
            .and_then(|f| f.get("audio"))
            .filter(|a| a.as_object().is_some_and(|o| !o.is_empty()))
            .map(dash_stream),
    }
}

/// playurl 结果（data 或 PGC result）→ 选流。dash 优先，durl 渐进式兜底。
pub fn pick_streams_from_result(result: &Value) -> Result<PickedStreams, ApiError> {
    // dash={} 原版 falsy，须回退 durl
    if let Some(dash) = result
        .get("dash")
        .filter(|d| d.as_object().is_some_and(|o| !o.is_empty()))
    {
        return Ok(pick_dolby_streams(&parse_dash(dash)));
    }
    if let Some(durls) = result.get("durl").and_then(Value::as_array) {
        for d in durls {
            let url = s(d.get("url")).or_else(|| {
                d.get("backup_url")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .filter(|x| !x.is_empty())
            });
            if let Some(url) = url {
                let q = i(result.get("quality"));
                let label = match q {
                    Some(126) | Some(120) => "4K".to_string(),
                    Some(112) => "1080P+".to_string(),
                    Some(80) => "1080P".to_string(),
                    Some(64) => "720P".to_string(),
                    Some(32) => "480P".to_string(),
                    Some(16) => "360P".to_string(),
                    Some(n) => format!("qn{n}"),
                    None => "qnNone".to_string(),
                };
                return Ok(PickedStreams {
                    video_url: Some(url.to_string()),
                    audio_url: None,
                    vdesc: label,
                    adesc: "内置音轨(渐进式)".to_string(),
                });
            }
        }
    }
    Err(ApiError::new(-1, "playurl 无可用流（dash/durl 均空）"))
}

/// 普通 playurl 响应校验 → data（空 data 多为大会员/地区限制）。
pub fn parse_playurl_data(j: &Value) -> Result<Value, ApiError> {
    let code = code_of(j);
    if code != 0 {
        let msg = s(j.get("message")).unwrap_or("unknown");
        return Err(ApiError::new(
            code,
            format!("playurl 失败: {msg} (code={code})"),
        ));
    }
    match j
        .get("data")
        .filter(|d| !d.is_null() && d.as_object().is_none_or(|o| !o.is_empty()))
    {
        Some(d) => Ok(d.clone()),
        None => Err(ApiError::new(
            -1,
            "playurl data 为空，该视频可能需大会员或受地区/版权限制",
        )),
    }
}

/// PGC playurl 响应校验 → result（dash/durl 均空时带服务端 message）。
pub fn parse_playurl_pgc(j: &Value) -> Result<Value, ApiError> {
    let code = code_of(j);
    if code != 0 {
        let msg = s(j.get("message")).unwrap_or("unknown");
        return Err(ApiError::new(
            code,
            format!("番剧 playurl 失败: {msg} (code={code})"),
        ));
    }
    let result = j.get("result").cloned().unwrap_or(Value::Null);
    let has = result
        .get("dash")
        .map(|d| d.as_object().is_some_and(|o| !o.is_empty()))
        .unwrap_or(false)
        || result
            .get("durl")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false);
    if !has {
        let msg = s(result.get("message")).unwrap_or("该番剧需要大会员或所在地区不支持");
        return Err(ApiError::new(-1, format!("番剧无可用流: {msg}")));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nav_keys_and_invalid() {
        let j = json!({"code":0,"data":{"wbi_img":{
            "img_url":"https://i0.hdslb.com/bfs/wbi/abc123.png",
            "sub_url":"https://i0.hdslb.com/bfs/wbi/def456.png"}}});
        assert_eq!(parse_nav(&j).unwrap(), ("abc123".into(), "def456".into()));
        let bad = json!({"code":-101,"message":"账号未登录"});
        let e = parse_nav(&bad).unwrap_err();
        assert_eq!(e.code, -101);
        assert!(e.message.contains("SESSDATA 过期或无效"));
    }

    #[test]
    fn view_multi_p_and_fallback() {
        let j = json!({"code":0,"data":{"title":"合集","cid":111,"pages":[
            {"page":1,"cid":111,"part":"上"},{"page":2,"cid":222,"part":"下"}]}});
        assert_eq!(
            parse_view_cid_title(&j, "BVx", 2).unwrap(),
            (222, "合集 - P2 下".into())
        );
        // 越界回退第 1 P 并标 P1（不是请求页码）
        assert_eq!(
            parse_view_cid_title(&j, "BVx", 9).unwrap(),
            (111, "合集 - P1 上".into())
        );
        let single = json!({"code":0,"data":{"title":"单集","cid":5,"pages":[{"page":1,"cid":5,"part":"单集"}]}});
        assert_eq!(
            parse_view_cid_title(&single, "BVx", 1).unwrap(),
            (5, "单集".into())
        );
        let nopages = json!({"code":0,"data":{"cid":7}});
        assert_eq!(
            parse_view_cid_title(&nopages, "BVx", 1).unwrap(),
            (7, "BVx".into())
        );
    }

    #[test]
    fn season_episode_titles_and_empty_prefix_quirks() {
        let j = json!({"code":0,"result":{"season_title":"番名","episodes":[
            {"id":1,"bvid":"BV1","cid":10,"long_title":"","share_copy":"分享文案","title":"1"},
            {"id":2,"bvid":"BV2","cid":20,"title":"2"}]}});
        assert_eq!(parse_season_episode(&j, 1).unwrap().2, "番名 - 分享文案");
        assert_eq!(parse_season_episode(&j, 2).unwrap().2, "番名 - 第2集");
        assert!(parse_season_episode(&j, 99).is_err());
        assert_eq!(parse_season_first(&j).unwrap().0, "BV1");
        let list = parse_episode_list_season(&j).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].title, "番名 - 第2集");

        // 空剧集标题差异锁定：resolve_ss / resolve_md 保留 `" - <ep>"`，resolve_episode / list 省去 `" - "`
        let empty_season = json!({"code":0,"result":{"episodes":[
            {"id":1,"bvid":"BV1","cid":10,"long_title":"开幕"}]}});
        assert_eq!(parse_season_episode(&empty_season, 1).unwrap().2, "开幕");
        assert_eq!(parse_season_first(&empty_season).unwrap().2, " - 开幕");
        assert_eq!(
            parse_episode_list_season(&empty_season).unwrap()[0].title,
            "开幕"
        );
        let empty_media = json!({"code":0,"result":{"media":{"episodes":[
            {"bvid":"BV1","cid":10,"long_title":"正片"}]}}});
        assert_eq!(parse_media_first(&empty_media).unwrap().2, " - 正片");
    }

    #[test]
    fn media_first_and_empty() {
        let j = json!({"code":0,"result":{"media":{"title":"电影","episodes":[
            {"bvid":"BV9","cid":90,"long_title":"正片"}]}}});
        assert_eq!(
            parse_media_first(&j).unwrap(),
            ("BV9".into(), 90, "电影 - 正片".into())
        );
        let empty = json!({"code":0,"result":{"media":{"title":"x","episodes":[]}}});
        assert_eq!(
            parse_media_first(&empty).unwrap_err().message,
            MEDIA_NO_EPISODES_ERR
        );
    }

    #[test]
    fn media_season_id_present_missing_and_invalid_types() {
        // 正常整数 / 数字字符串
        assert_eq!(
            parse_media_season_id(&json!({"code":0,"result":{"media":{"season_id":28747}}})),
            Some(28747)
        );
        assert_eq!(
            parse_media_season_id(&json!({"code":0,"result":{"media":{"season_id":"41438"}}})),
            Some(41438)
        );

        // 缺失路径
        assert_eq!(parse_media_season_id(&json!({"code":0})), None);
        assert_eq!(parse_media_season_id(&json!({"code":0,"result":{}})), None);
        assert_eq!(
            parse_media_season_id(&json!({"code":0,"result":{"media":{}}})),
            None
        );

        // 非正数与非法类型
        for bad in [
            json!(0),
            json!(-1),
            json!(null),
            json!(""),
            json!("not-a-number"),
            json!(28747.5),
            json!(true),
            json!([28747]),
            json!({"id": 28747}),
        ] {
            assert_eq!(
                parse_media_season_id(&json!({"code":0,"result":{"media":{"season_id":bad}}})),
                None,
                "expected None for season_id={bad}"
            );
        }
    }

    #[test]
    fn durl_pick_and_quality() {
        let r = json!({"quality":80,"durl":[{"url":"","backup_url":["https://cdn/v.mp4"]}]});
        let p = pick_streams_from_result(&r).unwrap();
        assert_eq!(p.video_url.as_deref(), Some("https://cdn/v.mp4"));
        assert_eq!(p.vdesc, "1080P");
        assert_eq!(p.audio_url, None);
        assert!(pick_streams_from_result(&json!({"durl":[]})).is_err());
    }

    #[test]
    fn dash_parse_dual_naming() {
        let r = json!({"dash":{
            "video":[{"id":120,"bandwidth":9000,"codecid":7,"codecs":"avc","base_url":"https://v"}],
            "audio":[{"id":30280,"bandwidth":320,"codecs":"mp4a","baseUrl":"","backupUrl":["https://a"]}],
            "flac":{"audio":null}}});
        let p = pick_streams_from_result(&r).unwrap();
        assert_eq!(p.video_url.as_deref(), Some("https://v"));
        assert_eq!(p.audio_url.as_deref(), Some("https://a"));
    }

    #[test]
    fn playurl_validation() {
        assert!(parse_playurl_data(&json!({"code":0,"data":null})).is_err());
        assert!(parse_playurl_data(&json!({"code":0,"data":{"dash":{}}})).is_ok());
        let e =
            parse_playurl_pgc(&json!({"code":0,"result":{"message":"地区不支持"}})).unwrap_err();
        assert!(e.message.contains("地区不支持"));
    }

    #[test]
    fn review_missing_code_is_error_not_success() {
        assert!(parse_nav(
            &json!({"data":{"wbi_img":{"img_url":"https://x/a.png","sub_url":"https://x/b.png"}}})
        )
        .is_err());
        assert!(parse_view_cid_title(&json!({"data":{"cid":1}}), "BVx", 1).is_err());
        assert!(parse_playurl_data(&json!({"data":{"dash":{}}})).is_err());
        assert!(parse_playurl_pgc(&json!({"result":{"dash":{"video":[]}}})).is_err());
    }

    #[test]
    fn review_empty_dash_falls_back_to_durl_and_empty_data_errs() {
        let r = json!({"quality":80,"dash":{},"durl":[{"url":"https://cdn/v.mp4"}]});
        assert_eq!(
            pick_streams_from_result(&r).unwrap().video_url.as_deref(),
            Some("https://cdn/v.mp4")
        );
        assert!(parse_playurl_data(&json!({"code":0,"data":{}})).is_err());
    }

    #[test]
    fn review_empty_backup_url_falls_back_to_snake_case() {
        let r = json!({"dash":{"video":[{"id":80,"bandwidth":1,"codecid":7,"baseUrl":"","backupUrl":[],"backup_url":["https://v"]}],"audio":[],"flac":{"audio":{}}}});
        let p = pick_streams_from_result(&r).unwrap();
        assert_eq!(p.video_url.as_deref(), Some("https://v"));
        // flac.audio={} 原版 falsy，应落到普通音频（此处无普通音频则 None 且无 FLAC 描述）
        assert_eq!(p.audio_url, None);
        assert_eq!(p.adesc, "");
    }
}
