//! 消费 `rust/fixtures/{bili,common}/*.json` 黄金夹具，逐字段校验 `biliyt-core` 与 Python 基线等价性。

use biliyt_core::{
    api::{
        parse_dash, parse_episode_list_bili, parse_episode_list_season, parse_media_first,
        parse_nav, parse_playurl_data, parse_playurl_pgc, parse_season_episode, parse_season_first,
        parse_view_cid_title, pick_streams_from_result,
    },
    episode::{mpv_event_action_json, Episode, EpisodeState},
    link::{dedup_key, match_link, parse_protocol_url, LinkDeduper},
    mpv::{format_early_exit_report, ipc_loadfile_cmds, MpvLaunch, MpvMode, IPC_PIPE},
    pick::{pick_dolby_streams, PickedStreams},
    proxy::{normalize_system_proxy, pick_env_proxy, probe_ports_with, resolve},
    qr::{poll_path, QrLogin, QrState, QrTransport, STATUS_WAIT_SCAN},
    throttle::{classify_probe_status, plan_probe_range, ProbeDecision, ProxyKey, ThrottleCache},
    wbi::{enc_wbi, encode_query, mixin_key},
    yt::{
        build_ytdl_format, classify_gpu_hwdec, filter_physical_gpus, pick_yt_streams, round_1dp,
        CodecWeights, DeviceProfile, YtPickResult,
    },
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;

fn load_fixture(rel: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(rel);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse fixture {}: {e}", path.display()))
}

fn as_str_opt(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

#[test]
fn fixture_bili_nav() {
    let doc = load_fixture("bili/nav.json");
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let resp = &case["input"]["response"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let (img, sub) = parse_nav(resp).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(img, exp["img_key"].as_str().unwrap(), "{name}");
            assert_eq!(sub, exp["sub_key"].as_str().unwrap(), "{name}");
        } else {
            let err = parse_nav(resp).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(
                err.message.contains(needle),
                "{name}: expected `{needle}` in `{}`",
                err.message
            );
        }
    }
}

#[test]
fn fixture_bili_view() {
    let doc = load_fixture("bili/view.json");
    for case in doc["cid_title_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let bvid = inp["bvid"].as_str().unwrap();
        let p = inp["p"].as_u64().unwrap() as u32;
        if exp["ok"].as_bool().unwrap() {
            let (cid, title) = parse_view_cid_title(&inp["response"], bvid, p).expect(name);
            assert_eq!(cid, exp["cid"].as_i64().unwrap(), "{name}");
            assert_eq!(title, exp["title"].as_str().unwrap(), "{name}");
        } else {
            let err = parse_view_cid_title(&inp["response"], bvid, p).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(
                err.message.contains(needle),
                "{name}: expected `{needle}` in `{}`",
                err.message
            );
        }
    }

    for case in doc["episode_list_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let bvid = inp["bvid"].as_str().unwrap();
        if exp["ok"].as_bool().unwrap() {
            let eps = parse_episode_list_bili(&inp["response"], bvid).expect(name);
            let expected: Vec<Episode> = exp["episodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| Episode {
                    bvid: e["bvid"].as_str().unwrap().to_string(),
                    cid: e["cid"].as_i64().unwrap(),
                    title: e["title"].as_str().unwrap().to_string(),
                })
                .collect();
            assert_eq!(eps, expected, "{name}");
        } else {
            let err = parse_episode_list_bili(&inp["response"], bvid).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(
                err.message.contains(needle),
                "{name}: expected `{needle}` in `{}`",
                err.message
            );
        }
    }
}

#[test]
fn fixture_bili_season() {
    let doc = load_fixture("bili/season.json");
    for case in doc["resolve_ep_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let ep_id = inp["ep_id"].as_i64().unwrap();
        if exp["ok"].as_bool().unwrap() {
            let got = parse_season_episode(&inp["response"], ep_id).expect(name);
            assert_eq!(
                got,
                (
                    exp["bvid"].as_str().unwrap().to_string(),
                    exp["cid"].as_i64().unwrap(),
                    exp["title"].as_str().unwrap().to_string(),
                ),
                "{name}"
            );
        } else {
            let err = parse_season_episode(&inp["response"], ep_id).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }

    for case in doc["resolve_ss_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let got = parse_season_first(&inp["response"]).expect(name);
            assert_eq!(
                got,
                (
                    exp["bvid"].as_str().unwrap().to_string(),
                    exp["cid"].as_i64().unwrap(),
                    exp["title"].as_str().unwrap().to_string(),
                ),
                "{name}"
            );
        } else {
            let err = parse_season_first(&inp["response"]).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }

    for case in doc["episode_list_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let got = parse_episode_list_season(&inp["response"]).expect(name);
            let expected: Vec<Episode> = exp["episodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| Episode {
                    bvid: e["bvid"].as_str().unwrap().to_string(),
                    cid: e["cid"].as_i64().unwrap(),
                    title: e["title"].as_str().unwrap().to_string(),
                })
                .collect();
            assert_eq!(got, expected, "{name}");
        } else {
            let err = parse_episode_list_season(&inp["response"]).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }
}

#[test]
fn fixture_bili_media() {
    let doc = load_fixture("bili/media.json");
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let got = parse_media_first(&inp["response"]).expect(name);
            assert_eq!(
                got,
                (
                    exp["bvid"].as_str().unwrap().to_string(),
                    exp["cid"].as_i64().unwrap(),
                    exp["title"].as_str().unwrap().to_string(),
                ),
                "{name}"
            );
        } else {
            let err = parse_media_first(&inp["response"]).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }
}

#[test]
fn fixture_bili_playurl() {
    let doc = load_fixture("bili/playurl.json");
    for case in doc["validate_playurl_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let resp = &case["input"]["response"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let data = parse_playurl_data(resp).expect(name);
            assert_eq!(data, resp["data"], "{name}");
        } else {
            let err = parse_playurl_data(resp).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }

    for case in doc["validate_pgc_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let resp = &case["input"]["response"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let result = parse_playurl_pgc(resp).expect(name);
            assert_eq!(result, resp["result"], "{name}");
        } else {
            let err = parse_playurl_pgc(resp).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }

    for case in doc["pick_from_result_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        if exp["ok"].as_bool().unwrap() {
            let got = pick_streams_from_result(inp).expect(name);
            let expected = PickedStreams {
                video_url: as_str_opt(&exp["video_url"]),
                audio_url: as_str_opt(&exp["audio_url"]),
                vdesc: exp["vdesc"].as_str().unwrap().to_string(),
                adesc: exp["adesc"].as_str().unwrap().to_string(),
            };
            assert_eq!(got, expected, "{name}");
        } else {
            let err = pick_streams_from_result(inp).expect_err(name);
            let needle = exp["error_contains"].as_str().unwrap();
            assert!(err.message.contains(needle), "{name}: {}", err.message);
        }
    }
}

#[test]
fn fixture_bili_dash_pick() {
    let doc = load_fixture("bili/dash_pick.json");
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let exp = &case["expected"];
        let got = pick_dolby_streams(&parse_dash(&case["input"]));
        let expected = PickedStreams {
            video_url: as_str_opt(&exp["video_url"]),
            audio_url: as_str_opt(&exp["audio_url"]),
            vdesc: exp["vdesc"].as_str().unwrap().to_string(),
            adesc: exp["adesc"].as_str().unwrap().to_string(),
        };
        assert_eq!(got, expected, "{name}");
    }
}

#[test]
fn fixture_common_wbi() {
    let doc = load_fixture("common/wbi.json");
    for case in doc["mixin_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let got = mixin_key(case["input"]["orig"].as_str().unwrap());
        assert_eq!(got, case["expected"].as_str().unwrap(), "{name}");
    }

    for case in doc["sign_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let params: Vec<(String, String)> = inp["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_string(),
                    pair[1].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let signed = enc_wbi(
            &params,
            inp["img_key"].as_str().unwrap(),
            inp["sub_key"].as_str().unwrap(),
            inp["wts"].as_i64().unwrap(),
        );
        let expected_pairs: Vec<(String, String)> = exp["signed_params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_string(),
                    pair[1].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(signed, expected_pairs, "{name}/pairs");
        assert_eq!(
            encode_query(&signed),
            exp["query_string"].as_str().unwrap(),
            "{name}/qs"
        );
        assert_eq!(
            signed.last().map(|(k, v)| (k.as_str(), v.as_str())),
            Some(("w_rid", exp["w_rid"].as_str().unwrap())),
            "{name}/w_rid"
        );
    }
}

#[test]
fn fixture_common_link() {
    let doc = load_fixture("common/link.json");
    for case in doc["match_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let text = case["input"]["text"].as_str().unwrap();
        let exp = &case["expected"];
        let got = match_link(text);
        if !exp["matched"].as_bool().unwrap() {
            assert_eq!(got, None, "{name}");
        } else {
            let m = got.unwrap_or_else(|| panic!("{name}: expected match"));
            assert_eq!(m.kind.as_str(), exp["type"].as_str().unwrap(), "{name}");
            assert_eq!(m.id, exp["id"].as_str().unwrap(), "{name}");
            assert_eq!(m.page, exp["page"].as_u64().map(|n| n as u32), "{name}");
            assert_eq!(dedup_key(&m), exp["dedup_key"].as_str().unwrap(), "{name}");
        }
    }

    for seq in doc["enqueue_sequences"].as_array().unwrap() {
        let sname = seq["name"].as_str().unwrap();
        let mut deduper = LinkDeduper::new();
        for (idx, step) in seq["steps"].as_array().unwrap().iter().enumerate() {
            if step["action"].as_str().unwrap() == "refresh" {
                deduper.refresh();
                continue;
            }
            let text = step["text"].as_str().unwrap();
            let got = deduper.enqueue(text);
            let exp_enq = step["expected_enqueued"].as_bool().unwrap();
            assert_eq!(got.is_some(), exp_enq, "{sname}#{idx}");
            if exp_enq {
                let m = got.unwrap();
                let exp_task = step["expected_task"].as_array().unwrap();
                assert_eq!(
                    m.kind.as_str(),
                    exp_task[0].as_str().unwrap(),
                    "{sname}#{idx}"
                );
                assert_eq!(m.id, exp_task[1].as_str().unwrap(), "{sname}#{idx}");
                assert_eq!(
                    m.page,
                    exp_task[2].as_u64().map(|n| n as u32),
                    "{sname}#{idx}"
                );
            }
        }
    }
}

#[test]
fn fixture_common_protocol() {
    let doc = load_fixture("common/protocol.json");
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let argv: Vec<&str> = case["input"]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let exp = &case["expected"];
        let got = parse_protocol_url(&argv);
        assert_eq!(
            got,
            (exp["saw_proto"].as_bool().unwrap(), as_str_opt(&exp["url"])),
            "{name}"
        );
    }
}

#[test]
fn fixture_common_proxy() {
    let doc = load_fixture("common/proxy.json");
    for case in doc["resolve_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];

        let env_map: HashMap<String, String> = inp["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();

        // 1) 环境变量优先；2) 若无则读取平台层提供的 Windows 系统代理
        let raw_proxy = pick_env_proxy(|k| env_map.get(k).cloned()).or_else(|| {
            let wr = inp["winreg"].as_object()?;
            if wr.get("enabled").and_then(Value::as_i64).unwrap_or(0) == 0 {
                return None;
            }
            let server = wr.get("proxy_server").and_then(Value::as_str)?;
            normalize_system_proxy(server)
        });

        let mut probed_hosts = Vec::new();
        let probe_result = as_str_opt(&inp["probe_http_result"]);
        let (mpv_proxy, ytdlp_proxy) = resolve(raw_proxy, |host| {
            probed_hosts.push(host.to_string());
            probe_result.clone()
        });

        assert_eq!(
            (mpv_proxy, ytdlp_proxy),
            (
                as_str_opt(&exp["mpv_proxy"]),
                as_str_opt(&exp["ytdlp_proxy"])
            ),
            "{name}/pair"
        );
        assert_eq!(
            probed_hosts.first().cloned(),
            as_str_opt(&exp["probed_host"]),
            "{name}/probed_host"
        );
    }

    for case in doc["probe_port_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let open_ports: HashSet<u16> = inp["open_ports"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_u64().unwrap() as u16)
            .collect();
        let mut checked = Vec::new();
        let result = probe_ports_with(inp["host"].as_str().unwrap(), |_, port| {
            checked.push(port);
            open_ports.contains(&port)
        });
        assert_eq!(result, as_str_opt(&exp["result"]), "{name}/result");
        let exp_ports: Vec<u16> = exp["checked_ports_until_hit"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_u64().unwrap() as u16)
            .collect();
        assert_eq!(checked, exp_ports, "{name}/ports");
    }
}

struct MockQrTransport {
    generate: Result<(String, String), String>,
    polls: VecDeque<Result<(String, String), String>>,
    poll_requests: Vec<Value>,
    cancel_after_polls: Option<usize>,
    cancelled: bool,
}

impl QrTransport for MockQrTransport {
    fn generate(&mut self) -> Result<(String, String), String> {
        self.generate.clone()
    }

    fn poll(&mut self, qrcode_key: &str, cookie: &str) -> Result<(String, String), String> {
        self.poll_requests.push(json!({
            "path": poll_path(qrcode_key),
            "cookie": cookie,
        }));
        if let Some(limit) = self.cancel_after_polls {
            if self.poll_requests.len() >= limit {
                self.cancelled = true;
            }
        }
        self.polls
            .pop_front()
            .unwrap_or_else(|| Err("no more mock polls".into()))
    }
}

#[test]
fn fixture_common_qr() {
    let doc = load_fixture("common/qr.json");
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];

        let gen = &inp["generate"];
        let generate = match as_str_opt(&gen["raise_error"]) {
            Some(err) => Err(err),
            None => Ok((
                gen["headers"].as_str().unwrap().to_string(),
                gen["body"].as_str().unwrap().to_string(),
            )),
        };
        let polls: VecDeque<_> = inp["polls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| match as_str_opt(&p["raise_error"]) {
                Some(err) => Err(err),
                None => Ok((
                    p["headers"].as_str().unwrap().to_string(),
                    p["body"].as_str().unwrap().to_string(),
                )),
            })
            .collect();

        let transport = MockQrTransport {
            generate,
            polls,
            poll_requests: Vec::new(),
            cancel_after_polls: inp["cancel_after_polls"].as_u64().map(|n| n as usize),
            cancelled: false,
        };
        let mut qr = QrLogin::new(transport);
        let mut statuses: Vec<&'static str> = Vec::new();
        let sessdata = if qr.start().is_err() {
            None
        } else {
            statuses.push(STATUS_WAIT_SCAN);
            loop {
                if qr.transport().cancelled {
                    break None;
                }
                match qr.step() {
                    Ok(outcome) => {
                        if let Some(hint) = outcome.status_hint() {
                            statuses.push(hint);
                        }
                        match &qr.state {
                            QrState::Done(s) => break Some(s.clone()),
                            QrState::Failed(_) => break None,
                            QrState::Waiting { .. } => continue,
                            QrState::Idle => break None,
                        }
                    }
                    Err(_) => continue,
                }
            }
        };

        assert_eq!(sessdata, as_str_opt(&exp["sessdata"]), "{name}/sessdata");
        assert_eq!(
            &qr.transport().poll_requests,
            exp["poll_requests"].as_array().unwrap(),
            "{name}/poll_requests"
        );
        for s in exp["statuses_contain"].as_array().unwrap() {
            let s = s.as_str().unwrap();
            assert!(
                statuses.contains(&s),
                "{name}: missing status `{s}` in {statuses:?}"
            );
        }
    }
}

#[derive(Clone)]
struct TestEpCtx {
    sessdata: String,
    pgc: bool,
}

fn snapshot_state(st: &EpisodeState<TestEpCtx>) -> Value {
    json!({
        "ep_count": st.episodes.len(),
        "index": st.index,
        "has_ctx": st.ctx.is_some(),
        "ctx_sessdata": st.ctx.as_ref().map(|c| c.sessdata.clone()),
        "gen": st.gen,
    })
}

#[test]
fn fixture_common_episode() {
    let doc = load_fixture("common/episode.json");
    for case in doc["sequence_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut st: EpisodeState<TestEpCtx> = EpisodeState::new();
        let mut ipc_calls: Vec<Vec<String>> = Vec::new();

        for (sidx, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            match step["op"].as_str().unwrap() {
                "set" => {
                    let eps: Vec<Episode> = step["episodes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|e| Episode {
                            bvid: e["bvid"].as_str().unwrap().to_string(),
                            cid: e["cid"].as_i64().unwrap(),
                            title: e["title"].as_str().unwrap().to_string(),
                        })
                        .collect();
                    let ctx = step["ctx"].as_object().map(|c| TestEpCtx {
                        sessdata: c["sessdata"].as_str().unwrap().to_string(),
                        pgc: c.get("pgc").and_then(Value::as_bool).unwrap_or(false),
                    });
                    st.set(eps, step["index"].as_i64().unwrap(), ctx);
                }
                "clear" => st.clear(),
                "update_ctx" => {
                    if let Some(sd) = step["fields"]["sessdata"].as_str() {
                        let sd = sd.to_string();
                        st.update_ctx(|c| c.sessdata = sd);
                    }
                }
                // `_SWITCH_LOCK.acquire(blocking=False)` 属平台/并发调度层，core 侧无阻塞锁语义；
                // 持锁抢占时直接忽略切集，后续 assert_state / assert_ipc_calls 校验状态不变。
                "switch_while_locked" => {}
                op @ ("switch" | "mpv_event") => {
                    let direction = if op == "switch" {
                        Some(step["direction"].as_i64().unwrap())
                    } else {
                        mpv_event_action_json(&step["event"])
                    };
                    let Some(dir) = direction else {
                        continue;
                    };
                    let Ok((target, ep, gen)) = st.switch_target(dir) else {
                        continue;
                    };
                    if step
                        .get("expect_pgc_api")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        assert!(
                            st.ctx.as_ref().is_some_and(|c| c.pgc),
                            "{name}#{sidx}: expected pgc=true in ctx"
                        );
                    }
                    if step
                        .get("clear_during_fetch")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        st.clear();
                    }
                    if st.is_stale(gen) {
                        continue;
                    }
                    let play = &step["mock_play"];
                    let cmds = ipc_loadfile_cmds(
                        play["video_url"].as_str().unwrap(),
                        play["audio_url"].as_str(),
                        &ep.title,
                    );
                    let loadfile_fail = step
                        .get("ipc_loadfile_fail")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    ipc_calls.push(cmds[0].clone());
                    ipc_calls.push(cmds[1].clone());
                    if loadfile_fail {
                        continue;
                    }
                    if step
                        .get("clear_during_audio_sleep")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        st.clear();
                    }
                    if st.is_stale(gen) {
                        continue;
                    }
                    if let Some(audio_cmd) = cmds.get(2) {
                        ipc_calls.push(audio_cmd.clone());
                    }
                    assert!(st.commit(target, gen), "{name}#{sidx}: commit failed");
                }
                "assert_state" => {
                    assert_eq!(snapshot_state(&st), step["expected"], "{name}#{sidx}/state");
                }
                "assert_ipc_calls" => {
                    let expected: Vec<Vec<String>> = step["expected"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|arr| {
                            arr.as_array()
                                .unwrap()
                                .iter()
                                .map(|s| s.as_str().unwrap().to_string())
                                .collect()
                        })
                        .collect();
                    assert_eq!(ipc_calls, expected, "{name}#{sidx}/ipc_calls");
                }
                other => panic!("unexpected op {other}"),
            }
        }
    }

    for case in doc["ipc_loadfile_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let cmds = ipc_loadfile_cmds(
            inp["video_url"].as_str().unwrap(),
            inp["audio_url"].as_str(),
            inp["title"].as_str().unwrap(),
        );
        let loadfile_ok = inp["loadfile_ok"].as_bool().unwrap();
        let (res, sent) = if loadfile_ok {
            (true, cmds)
        } else {
            (false, cmds[..2].to_vec())
        };
        assert_eq!(res, exp["result"].as_bool().unwrap(), "{name}/result");
        let expected: Vec<Vec<String>> = exp["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arr| {
                arr.as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_string())
                    .collect()
            })
            .collect();
        assert_eq!(sent, expected, "{name}/commands");
    }
}

#[test]
fn fixture_common_launch_bili() {
    let doc = load_fixture("common/launch_bili.json");
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];

        let frozen = inp["frozen"].as_bool().unwrap();
        let env_log = inp["env_log"].as_str();
        let enable_log = !frozen || env_log == Some("1");
        let lua_exists = inp["lua_script_exists"].as_bool().unwrap();

        let launch = MpvLaunch {
            player: inp["player_path"].as_str().unwrap().to_string(),
            url: inp["video_url"].as_str().unwrap().to_string(),
            title: inp["title"].as_str().unwrap().to_string(),
            config_dir: "mpv-portable/portable_config".to_string(),
            ipc: IPC_PIPE.to_string(),
            log_file: enable_log.then(|| "logs/mpv.log".to_string()),
            lua_script: lua_exists.then(|| "bili-ipc.lua".to_string()),
            extra_scripts: Vec::new(),
            mode: MpvMode::BiliDirect {
                sessdata: as_str_opt(&inp["sessdata"]).unwrap_or_default(),
                audio_url: as_str_opt(&inp["audio_url"]),
            },
        };
        let cmd = launch.build_cmd();

        for exact in exp["must_contain_exact"].as_array().unwrap() {
            let exact = exact.as_str().unwrap();
            assert!(
                cmd.iter().any(|a| a == exact),
                "{name}: missing exact `{exact}` in {cmd:?}"
            );
        }
        for pref in exp["must_contain_prefixes"].as_array().unwrap() {
            let pref = pref.as_str().unwrap();
            assert!(
                cmd.iter().any(|a| a.starts_with(pref)),
                "{name}: missing prefix `{pref}` in {cmd:?}"
            );
        }
        for forbidden in exp["must_not_contain_substrings"].as_array().unwrap() {
            let forbidden = forbidden.as_str().unwrap();
            assert!(
                !cmd.iter().any(|a| a.contains(forbidden)),
                "{name}: forbidden `{forbidden}` found in {cmd:?}"
            );
        }
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--log-file=")),
            exp["has_log_file"].as_bool().unwrap(),
            "{name}/has_log_file"
        );
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--script=")),
            exp["has_lua_script"].as_bool().unwrap(),
            "{name}/has_lua_script"
        );
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--audio-file=")),
            exp["has_audio_file"].as_bool().unwrap(),
            "{name}/has_audio_file"
        );
    }
}

fn hydrate_raw_yt_info(mut info: Value) -> Value {
    let vid = info
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("vid")
        .to_string();
    if let Some(fmts) = info.get_mut("formats").and_then(Value::as_array_mut) {
        for (idx, f) in fmts.iter_mut().enumerate() {
            if let Some(obj) = f.as_object_mut() {
                let has_url = obj
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !has_url {
                    let fid = obj
                        .get("format_id")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| idx.to_string());
                    let proto = obj
                        .get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase();
                    let suffix = if proto.contains("m3u8") { ".m3u8" } else { "" };
                    obj.insert(
                        "url".to_string(),
                        Value::String(format!("https://cdn.example/{vid}/{fid}{suffix}")),
                    );
                }
            }
        }
    }
    if let Some(subs) = info.get_mut("subtitles").and_then(Value::as_object_mut) {
        for (lang, tracks) in subs.iter_mut() {
            if let Some(arr) = tracks.as_array_mut() {
                for (idx, t) in arr.iter_mut().enumerate() {
                    if let Some(obj) = t.as_object_mut() {
                        let has_url = obj
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                        if !has_url {
                            let ext = obj.get("ext").and_then(Value::as_str).unwrap_or("vtt");
                            obj.insert(
                                "url".to_string(),
                                Value::String(format!(
                                    "https://cdn.example/{vid}/sub/{lang}/{idx}.{ext}"
                                )),
                            );
                        }
                    }
                }
            }
        }
    }
    info
}

fn parse_yt_profile(v: &Value) -> DeviceProfile {
    let max_height = v["max_height"].as_u64().unwrap() as u32;
    let refresh_hz = v["refresh_hz"].as_u64().unwrap_or(60) as u32;
    let av1_hwdec = v["av1_hwdec"].as_bool().unwrap();
    let vp9_hwdec = v["vp9_hwdec"].as_bool().unwrap();
    let mut prof = DeviceProfile::custom(max_height, refresh_hz, av1_hwdec, vp9_hwdec);
    if let Some(cw) = v.get("codec_weights").and_then(Value::as_object) {
        prof.codec_weights = CodecWeights {
            av1: cw.get("av1").and_then(Value::as_i64).unwrap_or(0) as i32,
            vp9: cw.get("vp9").and_then(Value::as_i64).unwrap_or(0) as i32,
            avc: cw.get("avc").and_then(Value::as_i64).unwrap_or(0) as i32,
            other: cw.get("other").and_then(Value::as_i64).unwrap_or(0) as i32,
        };
    }
    prof
}

fn assert_yt_pick_case(name: &str, got: &YtPickResult, exp: &Value) {
    let exp_fb = exp["fallback_ytdl"].as_bool().unwrap();
    match (got, exp_fb) {
        (YtPickResult::FallbackYtdl { reason, title }, true) => {
            assert_eq!(reason, exp["reason"].as_str().unwrap(), "{name}/reason");
            assert_eq!(title, exp["title"].as_str().unwrap(), "{name}/title");
        }
        (YtPickResult::Direct(d), false) => {
            if let Some(t) = exp.get("title").and_then(Value::as_str) {
                assert_eq!(d.title, t, "{name}/title");
            }
            if let Some(fid) = exp.get("video_format_id").and_then(Value::as_str) {
                assert_eq!(
                    d.video_fmt.get("format_id").and_then(Value::as_str),
                    Some(fid),
                    "{name}/video_format_id"
                );
            }
            assert_eq!(
                d.video_url,
                exp["video_url"].as_str().unwrap(),
                "{name}/video_url"
            );
            assert_eq!(
                d.audio_url,
                as_str_opt(&exp["audio_url"]),
                "{name}/audio_url"
            );
            assert_eq!(d.vdesc, exp["vdesc"].as_str().unwrap(), "{name}/vdesc");
            assert_eq!(d.adesc, exp["adesc"].as_str().unwrap(), "{name}/adesc");
            let exp_subs: Vec<String> = exp["sub_urls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect();
            assert_eq!(d.sub_urls, exp_subs, "{name}/sub_urls");
            if let Some(hdrs) = exp.get("http_headers").and_then(Value::as_object) {
                let got_map: HashMap<String, String> = d.http_headers.iter().cloned().collect();
                let exp_map: HashMap<String, String> = hdrs
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
                    .collect();
                assert_eq!(got_map, exp_map, "{name}/http_headers");
            }
        }
        (other, _) => {
            panic!("{name}: fallback mismatch, expected fallback={exp_fb}, got {other:?}")
        }
    }
}

#[test]
fn fixture_yt_device_profile() {
    let doc = load_fixture("yt/device_profile.json");
    for case in doc["gpu_classify_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let gpus: Vec<&str> = case["gpus"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let exp = case["expected"].as_array().unwrap();
        let got = classify_gpu_hwdec(&gpus);
        assert_eq!(
            got,
            (exp[0].as_bool().unwrap(), exp[1].as_bool().unwrap()),
            "gpu/{name}"
        );
    }

    for case in doc["virtual_gpu_filter_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let raw: Vec<&str> = case["raw_gpus"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let filtered = filter_physical_gpus(&raw);
        let exp_phys: Vec<String> = case["expected_physical"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(filtered, exp_phys, "vgpu/{name}/list");
        let exp_hw = case["expected_hwdec"].as_array().unwrap();
        assert_eq!(
            classify_gpu_hwdec(&filtered),
            (exp_hw[0].as_bool().unwrap(), exp_hw[1].as_bool().unwrap()),
            "vgpu/{name}/hwdec"
        );
    }

    for case in doc["profile_tier_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let gpus: Vec<String> = case["gpus"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let prof = DeviceProfile::from_hardware(
            case["width"].as_u64().unwrap() as u32,
            case["height"].as_u64().unwrap() as u32,
            case["refresh_hz"].as_u64().unwrap() as u32,
            gpus,
        );
        let exp = &case["expected"];
        assert_eq!(
            prof.max_height,
            exp["max_height"].as_u64().unwrap() as u32,
            "tier/{name}"
        );
        assert_eq!(prof.tier, exp["tier"].as_str().unwrap(), "tier/{name}");
        assert_eq!(
            prof.av1_hwdec,
            exp["av1_hwdec"].as_bool().unwrap(),
            "tier/{name}"
        );
        assert_eq!(
            prof.vp9_hwdec,
            exp["vp9_hwdec"].as_bool().unwrap(),
            "tier/{name}"
        );
        assert_eq!(
            prof.summary,
            exp["summary"].as_str().unwrap(),
            "tier/{name}"
        );
        let cw = exp["codec_weights"].as_object().unwrap();
        assert_eq!(
            prof.codec_weights.av1,
            cw["av1"].as_i64().unwrap() as i32,
            "tier/{name}"
        );
        assert_eq!(
            prof.codec_weights.vp9,
            cw["vp9"].as_i64().unwrap() as i32,
            "tier/{name}"
        );
        assert_eq!(
            prof.codec_weights.avc,
            cw["avc"].as_i64().unwrap() as i32,
            "tier/{name}"
        );
    }

    for case in doc["ytdl_format_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let prof = parse_yt_profile(&case["profile"]);
        assert_eq!(
            build_ytdl_format(&prof),
            case["expected"].as_str().unwrap(),
            "ytdl_fmt/{name}"
        );
    }
}

#[test]
fn fixture_yt_pick_real_t03_samples() {
    let doc = load_fixture("yt/pick_real.json");
    let profiles = doc["profiles"].as_object().unwrap();
    let mut raw_cache: HashMap<String, Value> = HashMap::new();

    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let raw_rel = case["raw_file"].as_str().unwrap();
        let info = raw_cache
            .entry(raw_rel.to_string())
            .or_insert_with(|| hydrate_raw_yt_info(load_fixture(&format!("yt/{raw_rel}"))));
        let prof = parse_yt_profile(&profiles[case["profile"].as_str().unwrap()]);
        let got = pick_yt_streams(info, &prof);
        assert_yt_pick_case(name, &got, &case["expected"]);
    }

    // Explicit BASELINE_DIFF.md DIFF-1 margin assertion (701 vs 337 ~25kbps)
    let lxb = &raw_cache["raw/LXb3EKWsInQ.json"];
    let fmts = lxb["formats"].as_array().unwrap();
    let v701 = fmts
        .iter()
        .find(|f| f.get("format_id").and_then(Value::as_str) == Some("701"))
        .unwrap()["vbr"]
        .as_f64()
        .unwrap();
    let v337 = fmts
        .iter()
        .find(|f| f.get("format_id").and_then(Value::as_str) == Some("337"))
        .unwrap()["vbr"]
        .as_f64()
        .unwrap();
    let eff701 = round_1dp(v701 * 1.35);
    let eff337 = round_1dp(v337 * 1.15);
    assert_eq!(eff701, 33253.3);
    assert_eq!(eff337, 33228.4);
    assert!(eff701 > eff337 && (eff701 - eff337) < 30.0);
}

#[test]
fn fixture_yt_pick_synthetic() {
    let doc = load_fixture("yt/pick_synthetic.json");
    let profiles = doc["profiles"].as_object().unwrap();
    let sample_4k60 = &doc["sample_4k60_info"];

    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let info = if case
            .get("use_sample_4k60")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            sample_4k60
        } else {
            &case["info"]
        };
        let prof = parse_yt_profile(&profiles[case["profile"].as_str().unwrap()]);
        let got = pick_yt_streams(info, &prof);
        assert_yt_pick_case(name, &got, &case["expected"]);
    }
}

#[test]
fn fixture_yt_throttle() {
    let doc = load_fixture("yt/throttle.json");
    assert_eq!(doc["origin"].as_str(), Some("synthetic"));

    for case in doc["range_plan_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let plan = plan_probe_range(
            inp["url"].as_str(),
            inp["filesize"].as_u64(),
            inp["filesize_approx"].as_u64(),
        );
        if exp["should_probe"].as_bool().unwrap() {
            let r = plan.unwrap_or_else(|| panic!("{name}: expected probe range"));
            assert_eq!(r.start, exp["start"].as_u64().unwrap(), "{name}/start");
            assert_eq!(r.end, exp["end"].as_u64().unwrap(), "{name}/end");
        } else {
            assert!(plan.is_none(), "{name}: expected None");
        }
    }

    for case in doc["status_decision_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let status = case["status"].as_u64().unwrap() as u16;
        let exp = &case["expected"];
        let d = classify_probe_status(status);
        assert_eq!(
            d.is_throttled(),
            exp["throttled"].as_bool().unwrap(),
            "{name}/throttled"
        );
        assert_eq!(
            d.should_cache(),
            exp["cached"].as_bool().unwrap(),
            "{name}/cached"
        );
    }

    for seq in doc["cache_sequences"].as_array().unwrap() {
        let sname = seq["name"].as_str().unwrap();
        let mut cache = ThrottleCache::new();
        for (idx, step) in seq["steps"].as_array().unwrap().iter().enumerate() {
            let now = step["time"].as_f64().unwrap();
            let key = ProxyKey::new(step["ytdlp_proxy"].as_str(), step["probe_proxy"].as_str());
            let filesize = step["filesize"].as_u64();
            let probe_status = step["probe_status"].as_u64().unwrap() as u16;

            let (throttled, probed) = if let Some(cached) = cache.lookup(&key, now) {
                (cached, false)
            } else if plan_probe_range(Some("https://cdn.example/vseq"), filesize, None).is_none() {
                (false, false)
            } else {
                let d = cache.record_status(key, probe_status, now);
                (d == ProbeDecision::Throttled, true)
            };

            assert_eq!(
                throttled,
                step["expected_throttled"].as_bool().unwrap(),
                "{sname}#{idx}/throttled"
            );
            assert_eq!(
                probed,
                step["expected_probe_called"].as_bool().unwrap(),
                "{sname}#{idx}/probed"
            );
        }
    }
}

#[test]
fn fixture_yt_launch_and_early_exit() {
    let doc = load_fixture("yt/launch_yt.json");

    for case in doc["yt_direct_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let frozen = inp["frozen"].as_bool().unwrap();
        let env_log = inp["env_log"].as_str();
        let enable_log = !frozen || env_log == Some("1");
        let lua_exists = inp["lua_script_exists"].as_bool().unwrap();
        let headers: Vec<(String, String)> = inp["http_headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_string(),
                    pair[1].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let sub_urls: Vec<String> = inp["sub_urls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();

        let launch = MpvLaunch {
            player: inp["player_path"].as_str().unwrap().to_string(),
            url: inp["video_url"].as_str().unwrap().to_string(),
            title: inp["title"].as_str().unwrap().to_string(),
            config_dir: "mpv-portable/portable_config".to_string(),
            ipc: IPC_PIPE.to_string(),
            log_file: enable_log.then(|| "logs/mpv.log".to_string()),
            lua_script: lua_exists.then(|| "bili-ipc.lua".to_string()),
            extra_scripts: Vec::new(),
            mode: MpvMode::YoutubeDirect {
                http_proxy: as_str_opt(&inp["http_proxy"]),
                http_headers: headers,
                audio_url: as_str_opt(&inp["audio_url"]),
                sub_urls,
            },
        };
        let cmd = launch.build_cmd();
        for exact in exp["must_contain_exact"].as_array().unwrap() {
            let exact = exact.as_str().unwrap();
            assert!(
                cmd.iter().any(|a| a == exact),
                "{name}: missing exact `{exact}` in {cmd:?}"
            );
        }
        for pref in exp["must_contain_prefixes"].as_array().unwrap() {
            let pref = pref.as_str().unwrap();
            assert!(
                cmd.iter().any(|a| a.starts_with(pref)),
                "{name}: missing prefix `{pref}` in {cmd:?}"
            );
        }
        for forbidden in exp["must_not_contain_substrings"].as_array().unwrap() {
            let forbidden = forbidden.as_str().unwrap();
            assert!(
                !cmd.iter().any(|a| a.contains(forbidden)),
                "{name}: forbidden `{forbidden}` found in {cmd:?}"
            );
        }
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--log-file=")),
            exp["has_log_file"].as_bool().unwrap(),
            "{name}/has_log_file"
        );
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--script=")),
            exp["has_lua_script"].as_bool().unwrap(),
            "{name}/has_lua_script"
        );
    }

    for case in doc["yt_fallback_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let frozen = inp["frozen"].as_bool().unwrap();
        let env_log = inp["env_log"].as_str();
        let enable_log = !frozen || env_log == Some("1");
        let lua_exists = inp["lua_script_exists"].as_bool().unwrap();

        let launch = MpvLaunch {
            player: inp["player_path"].as_str().unwrap().to_string(),
            url: inp["video_url"].as_str().unwrap().to_string(),
            title: inp["title"].as_str().unwrap().to_string(),
            config_dir: "mpv-portable/portable_config".to_string(),
            ipc: IPC_PIPE.to_string(),
            log_file: enable_log.then(|| "logs/mpv.log".to_string()),
            lua_script: lua_exists.then(|| "bili-ipc.lua".to_string()),
            extra_scripts: Vec::new(),
            mode: MpvMode::YoutubeYtdl {
                ytdlp_path: "mpv-portable/yt-dlp.exe".to_string(),
                ytdl_format: inp["ytdl_format"].as_str().unwrap().to_string(),
                http_proxy: as_str_opt(&inp["http_proxy"]),
                ytdlp_proxy: as_str_opt(&inp["ytdlp_proxy"]),
                force_android: inp["force_android"].as_bool().unwrap(),
            },
        };
        let cmd = launch.build_cmd();
        for exact in exp["must_contain_exact"].as_array().unwrap() {
            let exact = exact.as_str().unwrap();
            assert!(
                cmd.iter().any(|a| a == exact),
                "{name}: missing exact `{exact}` in {cmd:?}"
            );
        }
        for pref in exp["must_contain_prefixes"].as_array().unwrap() {
            let pref = pref.as_str().unwrap();
            assert!(
                cmd.iter().any(|a| a.starts_with(pref)),
                "{name}: missing prefix `{pref}` in {cmd:?}"
            );
        }
        for forbidden in exp["must_not_contain_substrings"].as_array().unwrap() {
            let forbidden = forbidden.as_str().unwrap();
            assert!(
                !cmd.iter().any(|a| a.contains(forbidden)),
                "{name}: forbidden `{forbidden}` found in {cmd:?}"
            );
        }
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--log-file=")),
            exp["has_log_file"].as_bool().unwrap(),
            "{name}/has_log_file"
        );
        assert_eq!(
            cmd.iter().any(|a| a.starts_with("--script=")),
            exp["has_lua_script"].as_bool().unwrap(),
            "{name}/has_lua_script"
        );
    }

    for case in doc["early_exit_filter_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let inp = &case["input"];
        let exp = &case["expected"];
        let lines: Vec<&str> = inp["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        let rep = format_early_exit_report(
            &lines,
            inp["exit_code"].as_i64().unwrap(),
            inp["elapsed_secs"].as_f64().unwrap(),
        );
        assert_eq!(
            rep.is_some(),
            exp["reported"].as_bool().unwrap(),
            "early_exit/{name}"
        );
        if let Some(r) = rep {
            assert_eq!(
                r.code_str,
                exp["code_str"].as_str().unwrap(),
                "early_exit/{name}/code"
            );
            assert_eq!(
                r.summary,
                exp["summary"].as_str().unwrap(),
                "early_exit/{name}/summary"
            );
        }
    }
}
