//! 消费 `rust/fixtures/{bili,common}/*.json` 黄金夹具，逐字段校验 `biliyt-core` 与 Python 基线等价性。

use biliyt_core::{
    api::{
        parse_dash, parse_episode_list_bili, parse_episode_list_season, parse_media_first,
        parse_nav, parse_playurl_data, parse_playurl_pgc, parse_season_episode, parse_season_first,
        parse_view_cid_title, pick_streams_from_result,
    },
    episode::{mpv_event_action_json, Episode, EpisodeState},
    link::{dedup_key, match_link, parse_protocol_url, LinkDeduper},
    mpv::{ipc_loadfile_cmds, MpvLaunch, IPC_PIPE},
    pick::{pick_dolby_streams, PickedStreams},
    proxy::{normalize_system_proxy, pick_env_proxy, probe_ports_with, resolve},
    qr::{poll_path, QrLogin, QrState, QrTransport, STATUS_WAIT_SCAN},
    wbi::{enc_wbi, encode_query, mixin_key},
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
            sessdata: as_str_opt(&inp["sessdata"]),
            audio_url: as_str_opt(&inp["audio_url"]),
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
