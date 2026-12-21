use biliyt_core::throttle::{plan_probe_range, ProbeDecision, ProxyKey, ThrottleCache};
use biliyt_net::{BiliClient, BiliClientConfig, BiliNetError, YtProbeClient, YtProbeConfig};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn spawn_one_shot_server<F>(handler: F) -> (String, thread::JoinHandle<()>)
where
    F: FnOnce(String, std::net::TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let req = read_http_request(&mut stream);
            handler(req, stream);
        }
    });
    (format!("http://{addr}"), handle)
}

fn spawn_scripted_server<F>(count: usize, handler: F) -> (String, thread::JoinHandle<()>)
where
    F: Fn(usize, String, std::net::TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            if let Ok((mut stream, _)) = listener.accept() {
                let h = Arc::clone(&handler);
                workers.push(thread::spawn(move || {
                    let req = read_http_request(&mut stream);
                    h(idx, req, stream);
                }));
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });
    (format!("http://{addr}"), handle)
}

fn send_chunked_json(stream: &mut std::net::TcpStream, body: &str) {
    let bytes = body.as_bytes();
    let mid = bytes.len() / 2;
    let c1 = &bytes[..mid];
    let c2 = &bytes[mid..];
    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(format!("{:x}\r\n", c1.len()).as_bytes());
    let _ = stream.write_all(c1);
    let _ = stream.write_all(b"\r\n");
    let _ = stream.write_all(format!("{:x}\r\n", c2.len()).as_bytes());
    let _ = stream.write_all(c2);
    let _ = stream.write_all(b"\r\n0\r\n\r\n");
    let _ = stream.flush();
}

#[test]
fn yt_probe_206_403_416_500_chunked_and_cache() {
    let mut cache = ThrottleCache::new();
    let range = plan_probe_range(Some("http://unused/v"), Some(10 * 1024 * 1024), None).unwrap();

    // 1) 206 Partial Content (chunked body) -> NotThrottled + cached false
    let (base_206, h1) = spawn_one_shot_server(|req, mut s| {
        assert!(
            req.contains("range: bytes=5242880-6291455")
                || req.contains("Range: bytes=5242880-6291455")
        );
        let resp = "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\ndata\r\n0\r\n\r\n";
        let _ = s.write_all(resp.as_bytes());
    });
    let client = YtProbeClient::new(YtProbeConfig {
        proxy: None,
        timeout: Duration::from_secs(3),
    })
    .unwrap();
    let mut r1 = range.clone();
    r1.url = format!("{base_206}/video");
    let k1 = ProxyKey::new(None, None);
    let (st, dec) = client.probe_and_record(&mut cache, k1.clone(), &r1, &[], 100.0);
    h1.join().unwrap();
    assert_eq!(st, 206);
    assert_eq!(dec, ProbeDecision::NotThrottled);
    assert_eq!(cache.lookup(&k1, 120.0), Some(false));

    // 2) 416 / 500 -> Inconclusive + MUST NOT overwrite or write cache
    for code in [416u16, 500u16] {
        let (base, h) = spawn_one_shot_server(move |_, mut s| {
            let resp =
                format!("HTTP/1.1 {code} Err\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = s.write_all(resp.as_bytes());
        });
        let mut r = range.clone();
        r.url = format!("{base}/video");
        let k_other = ProxyKey::new(Some("http://127.0.0.1:1"), None);
        let (st, dec) = client.probe_and_record(&mut cache, k_other.clone(), &r, &[], 200.0);
        h.join().unwrap();
        assert_eq!(st, code);
        assert_eq!(dec, ProbeDecision::Inconclusive);
        assert_eq!(cache.lookup(&k_other, 205.0), None);
    }

    // 3) 403 -> Throttled + cached true
    let (base_403, h3) = spawn_one_shot_server(|_, mut s| {
        let _ = s
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    let mut r3 = range;
    r3.url = format!("{base_403}/video");
    let k3 = ProxyKey::new(Some("http://127.0.0.1:7890"), Some("http://127.0.0.1:7890"));
    let (st, dec) = client.probe_and_record(&mut cache, k3.clone(), &r3, &[], 300.0);
    h3.join().unwrap();
    assert_eq!(st, 403);
    assert_eq!(dec, ProbeDecision::Throttled);
    assert_eq!(cache.lookup(&k3, 310.0), Some(true));
}

#[test]
fn yt_probe_timeout_returns_zero_and_skips_cache() {
    let (base, h) = spawn_one_shot_server(|_, _s| {
        // Hold socket open longer than client timeout
        thread::sleep(Duration::from_millis(450));
    });
    let client = YtProbeClient::direct(Duration::from_millis(120)).unwrap();
    let range =
        plan_probe_range(Some(&format!("{base}/slow")), Some(8 * 1024 * 1024), None).unwrap();
    let mut cache = ThrottleCache::new();
    let key = ProxyKey::new(None, None);
    let (st, dec) = client.probe_and_record(&mut cache, key.clone(), &range, &[], 10.0);
    assert_eq!(st, 0);
    assert_eq!(dec, ProbeDecision::Inconclusive);
    assert!(cache.is_empty());
    assert_eq!(cache.lookup(&key, 10.0), None);
    let _ = h.join();
}

#[test]
fn yt_probe_explicit_proxy_routes_via_http_proxy() {
    let seen_proxy_req = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&seen_proxy_req);
    let (proxy_url, h) = spawn_one_shot_server(move |req, mut s| {
        // HTTP proxy receives absolute-URI GET http://mock-cdn.invalid/v
        if req.contains("http://mock-cdn.invalid/v") {
            flag.fetch_add(1, Ordering::SeqCst);
        }
        let _ = s.write_all(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        );
    });

    let client = YtProbeClient::with_proxy(proxy_url, Duration::from_secs(3)).unwrap();
    let range = plan_probe_range(
        Some("http://mock-cdn.invalid/v"),
        Some(6 * 1024 * 1024),
        None,
    )
    .unwrap();
    let status = client.probe_range(
        &range,
        &[
            ("User-Agent".into(), "TestAgent/1.0\r\nInjected".into()),
            ("Host".into(), "evil.invalid".into()),
        ],
    );
    h.join().unwrap();
    assert_eq!(status, 206);
    assert_eq!(seen_proxy_req.load(Ordering::SeqCst), 1);
}

#[test]
fn bili_client_chunked_wbi_headers_and_redaction() {
    let dummy_sess = "FAKE_SESSDATA_DO_NOT_USE_123%2C456";
    let (base, h) = spawn_scripted_server(2, move |idx, req, mut s| {
        let low = req.to_ascii_lowercase();
        assert!(low.contains(&format!(
            "cookie: sessdata={}",
            dummy_sess.to_ascii_lowercase()
        )));
        assert!(low.contains("referer: https://www.bilibili.com"));
        if idx == 0 {
            assert!(req.starts_with("GET /x/web-interface/nav "));
            let body = r#"{"code":0,"data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#;
            send_chunked_json(&mut s, body);
        } else {
            assert!(req.contains("/x/player/wbi/playurl?"));
            assert!(req.contains("w_rid="));
            assert!(req.contains("wts=1702204169"));
            let body = r#"{"code":0,"data":{"dash":{"video":[{"id":120,"bandwidth":5000,"codecid":13,"baseUrl":"https://cdn.example/v.m4s"}]}}}"#;
            send_chunked_json(&mut s, body);
        }
    });

    let cfg = BiliClientConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        playurl_timeout: Duration::from_secs(3),
        timeout_retries: 0,
    };
    let client = BiliClient::new(cfg).unwrap();
    let debug_str = format!("{client:?}");
    assert!(!debug_str.contains(dummy_sess));

    let (img, sub) = client.init_session(dummy_sess).unwrap();
    assert_eq!(img, "7cd084941338484aae1ad9425b84077c");
    assert_eq!(sub, "4932caff0ff746eab6f01bf08b70ac45");

    let play = client
        .get_playurl_with_wts(dummy_sess, "BV1test", 1001, &img, &sub, 1702204169)
        .unwrap();
    assert_eq!(play["dash"]["video"][0]["id"], 120);
    h.join().unwrap();
}

#[test]
fn bili_client_http_500_nav_invalid_and_timeout_retry() {
    // 1) HTTP 500 -> BiliNetError::HttpStatus(500) (must NOT be misclassified as Api error)
    let (base_500, h500) = spawn_one_shot_server(|_, mut s| {
        let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr");
    });
    let client_500 = BiliClient::new(BiliClientConfig {
        base_url: base_500,
        timeout: Duration::from_secs(2),
        playurl_timeout: Duration::from_secs(2),
        timeout_retries: 0,
    })
    .unwrap();
    let err = client_500.init_session("FAKE_SESS").unwrap_err();
    h500.join().unwrap();
    assert!(matches!(err, BiliNetError::HttpStatus(500)));

    // 1b) HTTP 412 with JSON error body -> preserve Bilibili code/message as BiliNetError::Api
    let (base_412, h412) = spawn_one_shot_server(|_, mut s| {
        let body = r#"{"code":-352,"message":"风控校验失败"}"#;
        let resp = format!(
            "HTTP/1.1 412 Precondition Failed\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });
    let client_412 = BiliClient::new(BiliClientConfig {
        base_url: base_412,
        timeout: Duration::from_secs(2),
        playurl_timeout: Duration::from_secs(2),
        timeout_retries: 0,
    })
    .unwrap();
    let err_412 = client_412.init_session("FAKE_SESS").unwrap_err();
    h412.join().unwrap();
    assert!(
        matches!(err_412, BiliNetError::Api(ref e) if e.code == -352 && e.message.contains("风控校验失败")),
        "unexpected error for HTTP 412 JSON: {err_412:?}"
    );

    // 2) nav code=-101 -> BiliNetError::Api
    let (base_api, hapi) = spawn_one_shot_server(|_, mut s| {
        let body = r#"{"code":-101,"message":"账号未登录"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });
    let client_api = BiliClient::new(BiliClientConfig {
        base_url: base_api,
        timeout: Duration::from_secs(2),
        playurl_timeout: Duration::from_secs(2),
        timeout_retries: 0,
    })
    .unwrap();
    let err = client_api.init_session("FAKE_SESS").unwrap_err();
    hapi.join().unwrap();
    assert!(matches!(err, BiliNetError::Api(e) if e.code == -101));

    // 3) Timeout retry succeeds on second attempt, and fails when all attempts stall
    let (base_retry, hretry) = spawn_scripted_server(2, |idx, _, mut s| {
        if idx == 0 {
            thread::sleep(Duration::from_millis(350));
        } else {
            let body = r#"{"code":0,"data":{"title":"Test","cid":42,"pages":[{"page":1,"cid":42,"part":"P1"}]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });
    let client_retry = BiliClient::new(BiliClientConfig {
        base_url: base_retry,
        timeout: Duration::from_millis(120),
        playurl_timeout: Duration::from_millis(120),
        timeout_retries: 1,
    })
    .unwrap();
    let (cid, title) = client_retry
        .get_cid_and_title("FAKE_SESS", "BV1x", 1)
        .unwrap();
    assert_eq!((cid, title.as_str()), (42, "Test"));
    hretry.join().unwrap();

    // All attempts stall -> Timeout
    let (base_to, hto) = spawn_scripted_server(2, |_, _, _s| {
        thread::sleep(Duration::from_millis(350));
    });
    let client_to = BiliClient::new(BiliClientConfig {
        base_url: base_to,
        timeout: Duration::from_millis(100),
        playurl_timeout: Duration::from_millis(100),
        timeout_retries: 1,
    })
    .unwrap();
    let err_to = client_to.init_session("FAKE_SESS").unwrap_err();
    assert!(matches!(err_to, BiliNetError::Timeout { attempts: 2 }));
    hto.join().unwrap();
}

#[test]
fn bili_client_resolve_pgc_episode_lists_and_playurl_pgc() {
    let dummy_sess = "FAKE_SESS_PGC_001";
    let (base, h) = spawn_scripted_server(6, |idx, req, mut s| {
        let body = match idx {
            0 => {
                assert!(req.starts_with("GET /pgc/view/web/season?ep_id=101 "));
                r#"{"code":0,"result":{"season_title":"番名","episodes":[{"id":101,"bvid":"BV1ep","cid":11,"long_title":"第一话"}]}}"#
            }
            1 => {
                assert!(req.starts_with("GET /pgc/view/web/season?season_id=202 "));
                r#"{"code":0,"result":{"season_title":"合集","episodes":[{"id":1,"bvid":"BV1ss","cid":22,"title":"1"}]}}"#
            }
            2 => {
                assert!(req.starts_with("GET /pgc/review/user?media_id=303 "));
                r#"{"code":0,"result":{"media":{"title":"媒体","episodes":[{"bvid":"BV1md","cid":33,"long_title":"正片"}]}}}"#
            }
            3 => {
                assert!(req.starts_with("GET /x/web-interface/view?bvid=BV1multi "));
                r#"{"code":0,"data":{"title":"多P","pages":[{"page":1,"cid":1,"part":"上"},{"page":2,"cid":2,"part":"下"}]}}"#
            }
            4 => {
                assert!(req.starts_with("GET /pgc/view/web/season?season_id=202 "));
                r#"{"code":0,"result":{"season_title":"番名","episodes":[{"id":1,"bvid":"BV1","cid":10,"title":"1"},{"id":2,"bvid":"BV2","cid":20,"title":"2"}]}}"#
            }
            _ => {
                assert!(req.starts_with("GET /pgc/player/web/playurl?"));
                r#"{"code":0,"result":{"quality":80,"durl":[{"url":"https://cdn.example/pgc.mp4"}]}}"#
            }
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });

    let client = BiliClient::new(BiliClientConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        playurl_timeout: Duration::from_secs(3),
        timeout_retries: 0,
    })
    .unwrap();

    assert_eq!(
        client.resolve_episode(dummy_sess, 101).unwrap(),
        ("BV1ep".into(), 11, "番名 - 第一话".into())
    );
    assert_eq!(
        client.resolve_ss(dummy_sess, 202).unwrap(),
        ("BV1ss".into(), 22, "合集 - 第1集".into())
    );
    assert_eq!(
        client.resolve_md(dummy_sess, 303).unwrap(),
        ("BV1md".into(), 33, "媒体 - 正片".into())
    );
    assert_eq!(
        client
            .fetch_episode_list_bili(dummy_sess, "BV1multi")
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        client
            .fetch_episode_list_season(dummy_sess, false, 202)
            .unwrap()
            .len(),
        2
    );
    let pgc = client.get_playurl_pgc(dummy_sess, "BV1ep", 11).unwrap();
    assert_eq!(pgc["durl"][0]["url"], "https://cdn.example/pgc.mp4");
    h.join().unwrap();
}

#[test]
fn bili_client_resolve_md_falls_back_to_season() {
    let (base, h) = spawn_scripted_server(2, |idx, req, mut s| {
        let body = match idx {
            0 => {
                assert!(req.starts_with("GET /pgc/review/user?media_id=28223043 "));
                r#"{"code":0,"result":{"media":{"title":"凡人修仙传","season_id":28747,"new_ep":{"id":3854829}}}}"#
            }
            _ => {
                assert!(req.starts_with("GET /pgc/view/web/season?season_id=28747 "));
                r#"{"code":0,"result":{"season_title":"凡人修仙传","episodes":[{"id":1,"bvid":"BV1fanren","cid":777,"long_title":"凡人风起天南"}]}}"#
            }
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });

    let client = BiliClient::new(BiliClientConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        playurl_timeout: Duration::from_secs(3),
        timeout_retries: 0,
    })
    .unwrap();

    assert_eq!(
        client.resolve_md("FAKE_SESS_MD", 28223043).unwrap(),
        ("BV1fanren".into(), 777, "凡人修仙传 - 凡人风起天南".into())
    );
    h.join().unwrap();
}

#[test]
fn bili_client_resolve_md_no_episodes_no_season_returns_original_error() {
    let (base, h) = spawn_one_shot_server(|req, mut s| {
        assert!(req.starts_with("GET /pgc/review/user?media_id=999 "));
        let body = r#"{"code":0,"result":{"media":{"title":"空媒体"}}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });

    let client = BiliClient::new(BiliClientConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        playurl_timeout: Duration::from_secs(3),
        timeout_retries: 0,
    })
    .unwrap();

    let err = client.resolve_md("FAKE_SESS_MD", 999).unwrap_err();
    h.join().unwrap();
    assert!(
        matches!(err, BiliNetError::Api(ref e) if e.message == "该媒体页下没有剧集"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn bili_client_resolve_md_with_episodes_skips_season() {
    let (base, h) = spawn_one_shot_server(|req, mut s| {
        assert!(req.starts_with("GET /pgc/review/user?media_id=303 "));
        let body = r#"{"code":0,"result":{"media":{"title":"媒体","season_id":28747,"episodes":[{"bvid":"BV1md","cid":33,"long_title":"正片"}]}}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });

    let client = BiliClient::new(BiliClientConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        playurl_timeout: Duration::from_secs(3),
        timeout_retries: 0,
    })
    .unwrap();

    assert_eq!(
        client.resolve_md("FAKE_SESS_MD", 303).unwrap(),
        ("BV1md".into(), 33, "媒体 - 正片".into())
    );
    h.join().unwrap();
}
