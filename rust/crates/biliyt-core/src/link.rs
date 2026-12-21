//! 链接识别、去重队列与 `biliyt://` 协议解析：
//! 对照 `bili_yt_player.pyw` 的正则组、`App._match_link`、`App._enqueue_text`、
//! `App.refresh_monitor` 与 `_parse_protocol_url`。
//!
//! Python 原版：
//! ```text
//! BV_RE = (BV[a-zA-Z0-9]{10})
//! YT_RE = (?:youtube\.com/(?:watch\?v=|shorts/|live/)|youtu\.be/)([a-zA-Z0-9_-]{11})
//! EP_RE = /ep(\d+)   SS = /ss(\d+)   MD = /md(\d+)   P_PARAM_RE = [?&]p=(\d+)
//! 匹配顺序 bili > yt > ep > ss > md（按类型优先级，不是文本位置）
//! ```
//! 这里手写扫描替代正则，语义与原版一致（含怪癖：BV 后多于 10 位只取前 10 位、
//! YouTube id 多于 11 位只取前 11 位、ep/ss/md 数字串贪婪取满）。

use std::collections::VecDeque;
use std::net::Ipv6Addr;

pub const MAX_RECENT_LINKS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Bili,
    Youtube,
    Episode,
    Season,
    Media,
}

impl LinkKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkKind::Bili => "bili",
            LinkKind::Youtube => "yt",
            LinkKind::Episode => "ep",
            LinkKind::Season => "ss",
            LinkKind::Media => "md",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedLink {
    pub kind: LinkKind,
    pub id: String,
    /// 仅 Bili 有分 P（缺省 1），其余为 None。
    pub page: Option<u32>,
}

/// 从任意文本（剪贴板内容）中识别链接，返回第一个命中的类型。
pub fn match_link(text: &str) -> Option<MatchedLink> {
    if let Some(id) = find_bv(text) {
        return Some(MatchedLink {
            kind: LinkKind::Bili,
            id,
            page: Some(find_page_param(text).unwrap_or(1)),
        });
    }
    if let Some(id) = find_youtube_id(text) {
        return Some(MatchedLink {
            kind: LinkKind::Youtube,
            id,
            page: None,
        });
    }
    for (prefix, kind) in [
        ("/ep", LinkKind::Episode),
        ("/ss", LinkKind::Season),
        ("/md", LinkKind::Media),
    ] {
        if let Some(id) = find_prefixed_digits(text, prefix) {
            return Some(MatchedLink {
                kind,
                id,
                page: None,
            });
        }
    }
    None
}

/// 去重键，对照 `_enqueue_text`：B 站带分 P，避免切 P 被误拦截。
pub fn dedup_key(link: &MatchedLink) -> String {
    match link.kind {
        LinkKind::Bili => format!("bili:{}_p{}", link.id, link.page.unwrap_or(1)),
        LinkKind::Youtube => format!("yt:{}", link.id),
        LinkKind::Episode => format!("ep:{}", link.id),
        LinkKind::Season => format!("ss:{}", link.id),
        LinkKind::Media => format!("md:{}", link.id),
    }
}

/// 剪贴板去重记录器：容量上限 [`MAX_RECENT_LINKS`]（20），FIFO 淘汰。
/// 对照 `App.recent_ids = deque(maxlen=20)`、`App._enqueue_text` 与 `App.refresh_monitor`。
#[derive(Debug, Clone, Default)]
pub struct LinkDeduper {
    recent_ids: VecDeque<String>,
}

impl LinkDeduper {
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空去重记录，使之前识别过的链接可重新入队。
    pub fn refresh(&mut self) {
        self.recent_ids.clear();
    }

    /// 从文本提取链接并按去重键判定是否入队；命中且未重复返回 `Some(MatchedLink)`。
    pub fn enqueue(&mut self, text: &str) -> Option<MatchedLink> {
        let matched = match_link(text)?;
        let key = dedup_key(&matched);
        if self.recent_ids.iter().any(|k| k == &key) {
            return None;
        }
        if self.recent_ids.len() >= MAX_RECENT_LINKS {
            self.recent_ids.pop_front();
        }
        self.recent_ids.push_back(key);
        Some(matched)
    }
}

/// `biliyt://` 协议唤起参数：目标链接与「油猴脚本是否已在页面同步暂停视频」标志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolLaunch {
    pub url: String,
    pub page_paused: bool,
}

/// 解析命令行参数里的 `biliyt://open?url=...[&paused=1]`，只放行 `http(s)://`，
/// 返回 `(是否含协议参数, 合法唤起参数)`。
///
/// 对照 `bili_yt_player.pyw::_parse_protocol_url`：
/// - 总是跳过 `argv[0]`
/// - 大小写不敏感匹配 `biliyt://` 与 `http(s)://`
/// - 畸形 IPv6 authority（如 `biliyt://[::1`）安全拒绝而不 panic
/// - 首条不合格但后续参数合格时继续扫描并返回有效参数
/// - `page_paused` 仅在**产出有效 URL 的那一个参数**的外层 query 中，`paused` 恰好等于 `"1"` 时为真；
///   复用 [`extract_query_param`]，取第一个非空值
pub fn parse_protocol_launch<S: AsRef<str>>(argv: &[S]) -> (bool, Option<ProtocolLaunch>) {
    let mut saw_proto = false;
    for arg in argv.iter().skip(1) {
        let arg = arg.as_ref();
        let Some(after_scheme) = strip_prefix_ci(arg, "biliyt://") else {
            continue;
        };
        saw_proto = true;

        let before_frag = after_scheme.split('#').next().unwrap_or("");
        let (hier, query) = match before_frag.split_once('?') {
            Some((h, q)) => (h, q),
            None => (before_frag, ""),
        };
        let authority = hier.split('/').next().unwrap_or("");
        if !is_valid_authority_ipv6(authority) {
            continue;
        }

        if let Some(raw) = extract_query_param(query, "url") {
            let unquoted = percent_decode(&raw, false).trim().to_string();
            if has_http_scheme(&unquoted) {
                // extract_query_param 取第一个非空值且键名精确匹配（大小写敏感）
                let page_paused = extract_query_param(query, "paused").as_deref() == Some("1");
                return (
                    true,
                    Some(ProtocolLaunch {
                        url: unquoted,
                        page_paused,
                    }),
                );
            }
        }
    }
    (saw_proto, None)
}

/// 解析命令行参数里的 `biliyt://open?url=...`，只放行 `http(s)://`，
/// 返回 `(是否含协议参数, 合法 URL)`。
///
/// 对照 `bili_yt_player.pyw::_parse_protocol_url`；现为 [`parse_protocol_launch`] 的薄包装。
pub fn parse_protocol_url<S: AsRef<str>>(argv: &[S]) -> (bool, Option<String>) {
    let (saw_proto, launch) = parse_protocol_launch(argv);
    (saw_proto, launch.map(|l| l.url))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    match s.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(prefix) => s.get(prefix.len()..),
        _ => None,
    }
}

fn has_http_scheme(url: &str) -> bool {
    strip_prefix_ci(url, "http://").is_some() || strip_prefix_ci(url, "https://").is_some()
}

fn is_valid_authority_ipv6(authority: &str) -> bool {
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, r)| r)
        .unwrap_or(authority);
    if !host_port.contains('[') && !host_port.contains(']') {
        return true;
    }
    let Some(inner) = host_port.strip_prefix('[') else {
        return false;
    };
    let Some((addr, after)) = inner.split_once(']') else {
        return false;
    };
    if !(after.is_empty() || after.starts_with(':')) {
        return false;
    }
    let addr = addr.split('%').next().unwrap_or(addr);
    addr.parse::<Ipv6Addr>().is_ok()
}

fn extract_query_param(query: &str, target_key: &str) -> Option<String> {
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if v.is_empty() {
            continue;
        }
        if percent_decode(k, true) == target_key {
            return Some(percent_decode(v, true));
        }
    }
    None
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_bv_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// `BV` + 恰好 10 个字母数字（原版正则不要求词边界，后面多一位也只取 10 位）。
fn find_bv(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 12 <= bytes.len() {
        if &bytes[i..i + 2] == b"BV" && bytes[i + 2..i + 12].iter().all(|&b| is_bv_char(b)) {
            return Some(text[i..i + 12].to_string());
        }
        i += 1;
    }
    None
}

fn is_yt_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn find_youtube_id(text: &str) -> Option<String> {
    const PREFIXES: [&str; 4] = [
        "youtube.com/watch?v=",
        "youtube.com/shorts/",
        "youtube.com/live/",
        "youtu.be/",
    ];
    // 原版是单条正则从左到右找最左命中；这里找所有前缀命中里位置最靠前的，
    // 且其后必须跟满 11 个 id 字符，否则该处不算命中、继续往后找。
    let bytes = text.as_bytes();
    let mut best: Option<(usize, String)> = None;
    for prefix in PREFIXES {
        let mut start = 0;
        while let Some(pos) = text[start..].find(prefix) {
            let id_start = start + pos + prefix.len();
            if id_start + 11 <= bytes.len()
                && bytes[id_start..id_start + 11]
                    .iter()
                    .all(|&b| is_yt_id_char(b))
            {
                let id = text[id_start..id_start + 11].to_string();
                if best.as_ref().is_none_or(|(p, _)| id_start < *p) {
                    best = Some((id_start, id));
                }
                break;
            }
            start += pos + 1;
        }
    }
    best.map(|(_, id)| id)
}

/// `/ep`、`/ss`、`/md` 后跟一串数字（贪婪）。
fn find_prefixed_digits(text: &str, prefix: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(pos) = text[start..].find(prefix) {
        let d_start = start + pos + prefix.len();
        let mut d_end = d_start;
        while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
            d_end += 1;
        }
        if d_end > d_start {
            return Some(text[d_start..d_end].to_string());
        }
        start += pos + 1;
    }
    None
}

/// `[?&]p=(\d+)`，取第一个命中。数字溢出 u32 时按原版 Python int 不溢出处理：
/// 饱和到 u32::MAX（实际分 P 不可能这么大）。
fn find_page_param(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if (bytes[i] == b'?' || bytes[i] == b'&') && &bytes[i + 1..i + 3] == b"p=" {
            let d_start = i + 3;
            let mut d_end = d_start;
            while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
                d_end += 1;
            }
            if d_end > d_start {
                let mut val: u64 = 0;
                for &b in &bytes[d_start..d_end] {
                    val = (val * 10 + (b - b'0') as u64).min(u32::MAX as u64);
                }
                return Some(val as u32);
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bv_plain_and_page_default() {
        let m = match_link("https://www.bilibili.com/video/BV1xx411c7mD").unwrap();
        assert_eq!(m.kind, LinkKind::Bili);
        assert_eq!(m.id, "BV1xx411c7mD");
        assert_eq!(m.page, Some(1));
        assert_eq!(dedup_key(&m), "bili:BV1xx411c7mD_p1");
    }

    #[test]
    fn bv_with_page_param() {
        let m = match_link("BV1xx411c7mD?p=3").unwrap();
        assert_eq!(m.page, Some(3));
        let m =
            match_link("https://www.bilibili.com/video/BV1xx411c7mD?spm_id_from=333&p=12").unwrap();
        assert_eq!(m.page, Some(12));
        assert_eq!(dedup_key(&m), "bili:BV1xx411c7mD_p12");
    }

    #[test]
    fn bv_embedded_in_text_and_overlong() {
        // 剪贴板里混着中文说明也要能捞出来
        let m = match_link("看这个 BV1xx411c7mD 讲得不错").unwrap();
        assert_eq!(m.id, "BV1xx411c7mD");
        // 原版正则怪癖：13 位也只取 BV+10 位
        let m = match_link("BV1xx411c7mDXYZ").unwrap();
        assert_eq!(m.id, "BV1xx411c7mD");
        // 不足 10 位不命中
        assert!(match_link("BV1xx411c7").is_none());
    }

    #[test]
    fn youtube_forms() {
        for (text, id) in [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ"),
            ("https://www.youtube.com/shorts/aBcDeFgHiJk", "aBcDeFgHiJk"),
            (
                "https://www.youtube.com/live/aBcDeFgHiJk?t=1",
                "aBcDeFgHiJk",
            ),
            ("https://youtu.be/dQw4w9WgXcQ?t=42", "dQw4w9WgXcQ"),
        ] {
            let m = match_link(text).unwrap();
            assert_eq!(m.kind, LinkKind::Youtube, "{text}");
            assert_eq!(m.id, id, "{text}");
            assert_eq!(m.page, None);
        }
        assert_eq!(
            dedup_key(&match_link("youtu.be/dQw4w9WgXcQ").unwrap()),
            "yt:dQw4w9WgXcQ"
        );
        // id 不足 11 位不命中
        assert!(match_link("youtu.be/short").is_none());
    }

    #[test]
    fn bangumi_ep_ss_md() {
        let m = match_link("https://www.bilibili.com/bangumi/play/ep123456").unwrap();
        assert_eq!((m.kind, m.id.as_str()), (LinkKind::Episode, "123456"));
        let m = match_link("https://www.bilibili.com/bangumi/play/ss28747").unwrap();
        assert_eq!((m.kind, m.id.as_str()), (LinkKind::Season, "28747"));
        let m = match_link("https://www.bilibili.com/bangumi/media/md28237147").unwrap();
        assert_eq!((m.kind, m.id.as_str()), (LinkKind::Media, "28237147"));
        assert_eq!(dedup_key(&m), "md:28237147");
    }

    #[test]
    fn priority_is_by_kind_not_position() {
        // 文本里 ep 在前、BV 在后，原版按类型顺序仍先命中 BV
        let m = match_link("/ep999 然后 BV1xx411c7mD").unwrap();
        assert_eq!(m.kind, LinkKind::Bili);
        // yt 在 ep 之前
        let m = match_link("/ep999 youtu.be/dQw4w9WgXcQ").unwrap();
        assert_eq!(m.kind, LinkKind::Youtube);
    }

    #[test]
    fn no_match() {
        assert!(match_link("").is_none());
        assert!(match_link("随便一段没有链接的文字").is_none());
        assert!(match_link("https://example.com/page").is_none());
    }

    #[test]
    fn review_youtube_leftmost_by_match_start() {
        // 正则最左命中按匹配起点：youtube.com/watch?v= 起点 0，
        // youtu.be/ 起点 10 但 id 起点更靠前，仍应选前者
        let m = match_link("youtube.com/watch?v=AAAAAAAAAAA youtu.be/BBBBBBBBBBB").unwrap();
        assert_eq!(m.id, "AAAAAAAAAAA");
    }

    #[test]
    fn protocol_url_basic_and_malformed_ipv6() {
        assert_eq!(
            parse_protocol_url(&[
                "BiliYTPlayer.exe",
                "biliyt://open?url=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD%3Fp%3D2",
            ]),
            (
                true,
                Some("https://www.bilibili.com/video/BV1xx411c7mD?p=2".into())
            )
        );
        assert_eq!(
            parse_protocol_url(&["BiliYTPlayer.exe", "biliyt://[::1"]),
            (true, None)
        );
        assert_eq!(
            parse_protocol_url(&["BiliYTPlayer.exe", "biliyt://[::1?url=https://example.com"]),
            (true, None)
        );
        assert_eq!(
            parse_protocol_url(&["BiliYTPlayer.exe", "biliyt://中文?url=https://example.com"]),
            (true, Some("https://example.com".into()))
        );
    }

    #[test]
    fn protocol_launch_paused_flag_strict_parsing() {
        let base = "https://www.bilibili.com/video/BV1xx411c7mD?p=2";
        let enc = "https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD%3Fp%3D2";

        // 1) 恰好 paused=1 -> true
        assert_eq!(
            parse_protocol_launch(&[
                "BiliYTPlayer.exe",
                &format!("biliyt://open?url={enc}&paused=1"),
            ]),
            (
                true,
                Some(ProtocolLaunch {
                    url: base.into(),
                    page_paused: true,
                })
            )
        );
        // paused=1 放在 url 之前同样有效
        assert_eq!(
            parse_protocol_launch(&[
                "BiliYTPlayer.exe",
                &format!("biliyt://open?paused=1&url={enc}"),
            ]),
            (
                true,
                Some(ProtocolLaunch {
                    url: base.into(),
                    page_paused: true,
                })
            )
        );

        // 2) 不带 paused 或各种非法取值 -> 一律 false 且链接照常返回
        for suffix in [
            "",
            "&paused=0",
            "&paused=2",
            "&paused=true",
            "&paused=yes",
            "&paused=",
            "&paused",
            "&PAUSED=1",
            "#paused=1",
        ] {
            let arg = format!("biliyt://open?url={enc}{suffix}");
            assert_eq!(
                parse_protocol_launch(&["BiliYTPlayer.exe", &arg]),
                (
                    true,
                    Some(ProtocolLaunch {
                        url: base.into(),
                        page_paused: false,
                    })
                ),
                "case {suffix:?} must produce page_paused=false"
            );
        }

        // 3) paused=1 藏在编码后的内层 URL 里 -> false
        let inner_with_paused =
            "https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1xx411c7mD%3Fpaused%3D1";
        assert_eq!(
            parse_protocol_launch(&[
                "BiliYTPlayer.exe",
                &format!("biliyt://open?url={inner_with_paused}"),
            ]),
            (
                true,
                Some(ProtocolLaunch {
                    url: "https://www.bilibili.com/video/BV1xx411c7mD?paused=1".into(),
                    page_paused: false,
                })
            )
        );

        // 4) 前一个参数不合格但带 paused=1，后一个合格但不带 -> 必须为 false
        assert_eq!(
            parse_protocol_launch(&[
                "BiliYTPlayer.exe",
                "biliyt://open?url=file:///etc/passwd&paused=1",
                &format!("biliyt://open?url={enc}"),
            ]),
            (
                true,
                Some(ProtocolLaunch {
                    url: base.into(),
                    page_paused: false,
                })
            )
        );
        assert_eq!(
            parse_protocol_launch(&[
                "BiliYTPlayer.exe",
                "biliyt://[::1?url=https://bad.invalid&paused=1",
                &format!("biliyt://open?url={enc}"),
            ]),
            (
                true,
                Some(ProtocolLaunch {
                    url: base.into(),
                    page_paused: false,
                })
            )
        );
    }
}
