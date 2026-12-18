//! DASH 选流：对照 `bili_clipboard_dolby.py` 的 `_stream_url` / `pick_dolby_streams`。
//!
//! 实测经验（必须保留）：
//! - 视频按 (分辨率 id, bandwidth 码率, 编码权重) 联合降序——**码率优先于编码**。
//!   2026-10-22 实测 B 站 4K 档 AVC 码率是 AV1 的 2.2~3.3 倍，AV1 效率补不回，
//!   编码权重 AV1(13)>HEVC(12)>AVC(7) 仅作同 id 同码率时的决胜手。
//! - 杜比视界仅作备选（易黑屏，无普通流 URL 时才用）。
//! - 音频：杜比全景声 > FLAC 无损 > 最高码率普通音频。

/// 一条 DASH 流（字段已归一化：baseUrl/base_url、backupUrl/backup_url 在解析层合并）。
#[derive(Debug, Clone, Default)]
pub struct DashStream {
    pub id: u32,
    pub bandwidth: u64,
    pub codecid: Option<u32>,
    pub codecs: Option<String>,
    pub base_url: Option<String>,
    pub backup_url: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Dash {
    pub video: Vec<DashStream>,
    pub audio: Vec<DashStream>,
    pub dolby_video: Vec<DashStream>,
    pub dolby_audio: Vec<DashStream>,
    pub flac_audio: Option<DashStream>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedStreams {
    pub video_url: Option<String>,
    pub audio_url: Option<String>,
    pub vdesc: String,
    pub adesc: String,
}

/// base_url 非空优先，否则 backup_url 第一个非空（对照原版 `or` 语义：空串视为无）。
pub fn stream_url(item: &DashStream) -> Option<String> {
    if let Some(url) = &item.base_url {
        if !url.is_empty() {
            return Some(url.clone());
        }
    }
    item.backup_url.iter().find(|u| !u.is_empty()).cloned()
}

pub fn codec_weight(codecid: Option<u32>) -> u32 {
    match codecid {
        Some(13) => 3, // AV1
        Some(12) => 2, // HEVC
        Some(7) => 1,  // AVC
        _ => 0,
    }
}

fn codec_label(codecid: Option<u32>) -> String {
    match codecid {
        Some(13) => "AV1 极清".to_string(),
        Some(12) => "HEVC/H.265".to_string(),
        Some(7) => "AVC/H.264".to_string(),
        Some(c) => format!("codec{c}"),
        None => "codecNone".to_string(),
    }
}

pub fn pick_dolby_streams(dash: &Dash) -> PickedStreams {
    let mut video_url = None;
    let mut vdesc = String::new();

    // 并列保留第一个（Python sorted(reverse=True) 稳定排序语义；max_by_key 取最后一个）
    let best_video = dash
        .video
        .iter()
        .fold(None::<&DashStream>, |best, x| match best {
            None => Some(x),
            Some(cur)
                if (x.id, x.bandwidth, codec_weight(x.codecid))
                    > (cur.id, cur.bandwidth, codec_weight(cur.codecid)) =>
            {
                Some(x)
            }
            Some(cur) => Some(cur),
        });
    if let Some(best) = best_video {
        video_url = stream_url(best);
        vdesc = format!(
            "{} id={} {}",
            codec_label(best.codecid),
            best.id,
            best.codecs.as_deref().unwrap_or("?")
        );
    }

    // 杜比视界仅作备选：普通流没有可用 URL 时才启用
    if video_url.is_none() {
        if let Some(dv) = dash.dolby_video.first() {
            video_url = stream_url(dv);
            vdesc = "杜比视界(Dolby Vision) [兼容性警告]".to_string();
        }
    }

    let (audio_url, adesc) = if let Some(da) = dash.dolby_audio.first() {
        (stream_url(da), "杜比全景声(Dolby Atmos/E-AC-3)".to_string())
    } else if let Some(fa) = &dash.flac_audio {
        (stream_url(fa), "FLAC 无损".to_string())
    } else if let Some(best) = dash
        .audio
        .iter()
        .fold(None::<&DashStream>, |best, x| match best {
            None => Some(x),
            Some(cur) if x.bandwidth > cur.bandwidth => Some(x),
            Some(cur) => Some(cur),
        })
    {
        (
            stream_url(best),
            format!(
                "普通音频 id={} {}",
                best.id,
                best.codecs.as_deref().unwrap_or("?")
            ),
        )
    } else {
        (None, String::new())
    };

    PickedStreams {
        video_url,
        audio_url,
        vdesc,
        adesc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(id: u32, bw: u64, codecid: u32, url: &str) -> DashStream {
        DashStream {
            id,
            bandwidth: bw,
            codecid: Some(codecid),
            codecs: Some("x".to_string()),
            base_url: Some(url.to_string()),
            backup_url: vec![],
        }
    }

    #[test]
    fn bitrate_beats_codec_at_same_resolution() {
        // 实测场景：4K(id=120) AVC 码率 9273k vs AV1 3333k → 选 AVC
        let dash = Dash {
            video: vec![v(120, 3_333_000, 13, "av1"), v(120, 9_273_000, 7, "avc")],
            ..Default::default()
        };
        let p = pick_dolby_streams(&dash);
        assert_eq!(p.video_url.as_deref(), Some("avc"));
        assert!(p.vdesc.starts_with("AVC/H.264 id=120"));
    }

    #[test]
    fn codec_weight_is_tiebreaker_only() {
        let dash = Dash {
            video: vec![
                v(80, 5_000_000, 7, "avc"),
                v(80, 5_000_000, 13, "av1"),
                v(80, 5_000_000, 12, "hevc"),
            ],
            ..Default::default()
        };
        assert_eq!(pick_dolby_streams(&dash).video_url.as_deref(), Some("av1"));
    }

    #[test]
    fn resolution_id_dominates() {
        let dash = Dash {
            video: vec![v(80, 20_000_000, 13, "1080p"), v(120, 1_000_000, 7, "4k")],
            ..Default::default()
        };
        assert_eq!(pick_dolby_streams(&dash).video_url.as_deref(), Some("4k"));
    }

    #[test]
    fn dolby_vision_only_as_fallback() {
        // 有普通流时不用杜比视界
        let dash = Dash {
            video: vec![v(80, 1, 7, "normal")],
            dolby_video: vec![v(127, 1, 12, "dv")],
            ..Default::default()
        };
        assert_eq!(
            pick_dolby_streams(&dash).video_url.as_deref(),
            Some("normal")
        );
        // 无普通流才用
        let dash = Dash {
            dolby_video: vec![v(127, 1, 12, "dv")],
            ..Default::default()
        };
        let p = pick_dolby_streams(&dash);
        assert_eq!(p.video_url.as_deref(), Some("dv"));
        assert!(p.vdesc.contains("兼容性警告"));
    }

    #[test]
    fn audio_priority_atmos_flac_normal() {
        let a = |bw: u64, url: &str| DashStream {
            bandwidth: bw,
            base_url: Some(url.to_string()),
            ..Default::default()
        };
        let dash = Dash {
            audio: vec![a(192_000, "aac")],
            flac_audio: Some(a(1_000_000, "flac")),
            dolby_audio: vec![a(448_000, "atmos")],
            ..Default::default()
        };
        let p = pick_dolby_streams(&dash);
        assert_eq!(p.audio_url.as_deref(), Some("atmos"));
        assert!(p.adesc.contains("杜比全景声"));

        let dash = Dash {
            audio: vec![a(192_000, "aac")],
            flac_audio: Some(a(1_000_000, "flac")),
            ..Default::default()
        };
        assert_eq!(pick_dolby_streams(&dash).audio_url.as_deref(), Some("flac"));

        let dash = Dash {
            audio: vec![a(128_000, "lo"), a(320_000, "hi")],
            ..Default::default()
        };
        let p = pick_dolby_streams(&dash);
        assert_eq!(p.audio_url.as_deref(), Some("hi"));
        assert!(p.adesc.starts_with("普通音频"));
    }

    #[test]
    fn stream_url_backup_and_empty() {
        let s = DashStream {
            base_url: Some(String::new()),
            backup_url: vec![String::new(), "backup".to_string()],
            ..Default::default()
        };
        assert_eq!(stream_url(&s).as_deref(), Some("backup"));
        assert_eq!(stream_url(&DashStream::default()), None);
    }

    #[test]
    fn empty_dash() {
        let p = pick_dolby_streams(&Dash::default());
        assert_eq!(p.video_url, None);
        assert_eq!(p.audio_url, None);
        assert_eq!(p.vdesc, "");
        assert_eq!(p.adesc, "");
    }

    #[test]
    fn review_tie_keeps_first_like_python_sorted() {
        let dash = Dash {
            video: vec![
                v(80, 5_000_000, 13, "first"),
                v(80, 5_000_000, 13, "second"),
            ],
            audio: vec![
                DashStream {
                    bandwidth: 320_000,
                    base_url: Some("a-first".into()),
                    ..Default::default()
                },
                DashStream {
                    bandwidth: 320_000,
                    base_url: Some("a-second".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let p = pick_dolby_streams(&dash);
        assert_eq!(p.video_url.as_deref(), Some("first"));
        assert_eq!(p.audio_url.as_deref(), Some("a-first"));
    }
}
