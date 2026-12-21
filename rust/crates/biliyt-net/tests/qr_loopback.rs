use biliyt_core::qr::{PollOutcome, QrLogin, QrState};
use biliyt_net::{BiliQrConfig, BiliQrTransport};
use std::io::{Read, Write};
use std::net::TcpListener;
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

fn spawn_qr_server<F>(count: usize, handler: F) -> (String, thread::JoinHandle<()>)
where
    F: Fn(usize, String, std::net::TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for idx in 0..count {
            if let Ok((mut stream, _)) = listener.accept() {
                let req = read_http_request(&mut stream);
                handler(idx, req, stream);
            }
        }
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn qr_login_full_lifecycle_with_buvid3_and_set_cookie() {
    let dummy_buvid = "FAKE_BUVID3_TEST_ONLY";
    let dummy_sess = "FAKE_SESSDATA_QR_TEST%2C999";
    let (base, h) = spawn_qr_server(4, move |idx, req, mut s| {
        let low = req.to_ascii_lowercase();
        match idx {
            0 => {
                assert!(req.starts_with("GET /x/passport-login/web/qrcode/generate "));
                let body = r#"{"code":0,"data":{"url":"https://passport.test/qr?k=FAKE_KEY_1","qrcode_key":"FAKE_KEY_1"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nSet-Cookie: buvid3={dummy_buvid}; Path=/; Domain=.bilibili.com\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
            1 => {
                assert!(req.contains("qrcode_key=FAKE_KEY_1"));
                assert!(low.contains(&format!(
                    "cookie: buvid3={}",
                    dummy_buvid.to_ascii_lowercase()
                )));
                let body = r#"{"code":0,"data":{"code":86101,"message":"未扫码"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
            2 => {
                let body = r#"{"code":0,"data":{"code":86090,"message":"已扫码未确认"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
            _ => {
                let body = r#"{"code":0,"data":{"code":0,"url":"https://www.bilibili.com"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nSet-Cookie: SESSDATA={dummy_sess}; Path=/; HttpOnly\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        }
    });

    let transport = BiliQrTransport::new(BiliQrConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        timeout_retries: 0,
    })
    .unwrap();
    let mut qr = QrLogin::new(transport);
    assert_eq!(qr.start().unwrap(), "https://passport.test/qr?k=FAKE_KEY_1");
    assert_eq!(qr.step().unwrap(), PollOutcome::NotScanned);
    assert_eq!(qr.step().unwrap(), PollOutcome::ScannedWaiting);
    assert_eq!(
        qr.step().unwrap(),
        PollOutcome::Success(dummy_sess.to_string())
    );
    assert_eq!(qr.state, QrState::Done(dummy_sess.to_string()));
    h.join().unwrap();
}

#[test]
fn qr_login_url_fallback_expired_and_http_error() {
    let dummy_url_sess = "FAKE_URL_SESS_777";
    let (base, h) = spawn_qr_server(4, move |idx, _, mut s| match idx {
        0 | 2 => {
            let body =
                r#"{"code":0,"data":{"url":"https://passport.test/qr?k=K2","qrcode_key":"K2"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
        1 => {
            // Set-Cookie has empty SESSDATA, fallback to data.url query param
            let body = format!(
                r#"{{"code":0,"data":{{"code":0,"url":"https://passport.test/cb?SESSDATA={dummy_url_sess}&DedeUserID=0"}}}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nSet-Cookie: SESSDATA=; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
        _ => {
            let body = r#"{"code":0,"data":{"code":86038}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let cfg = BiliQrConfig {
        base_url: base,
        timeout: Duration::from_secs(3),
        timeout_retries: 0,
    };
    let mut qr1 = QrLogin::new(BiliQrTransport::new(cfg.clone()).unwrap());
    qr1.start().unwrap();
    assert_eq!(
        qr1.step().unwrap(),
        PollOutcome::Success(dummy_url_sess.to_string())
    );

    let mut qr2 = QrLogin::new(BiliQrTransport::new(cfg).unwrap());
    qr2.start().unwrap();
    assert_eq!(qr2.step().unwrap(), PollOutcome::Expired);
    assert!(matches!(qr2.state, QrState::Failed(_)));
    h.join().unwrap();

    // HTTP 500 -> Err
    let (base_err, herr) = spawn_qr_server(1, |_, _, mut s| {
        let _ = s.write_all(
            b"HTTP/1.1 500 Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    });
    let mut qr3 = QrLogin::new(
        BiliQrTransport::new(BiliQrConfig {
            base_url: base_err,
            timeout: Duration::from_secs(2),
            timeout_retries: 0,
        })
        .unwrap(),
    );
    assert!(qr3.start().is_err());
    herr.join().unwrap();

    // HTTP 412 with JSON body -> preserve JSON code/message instead of bare HTTP 412
    let (base_412, h412) = spawn_qr_server(1, |_, _, mut s| {
        let body = r#"{"code":-412,"message":"请求被拦截"}"#;
        let resp = format!(
            "HTTP/1.1 412 Precondition Failed\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
    });
    let mut qr4 = QrLogin::new(
        BiliQrTransport::new(BiliQrConfig {
            base_url: base_412,
            timeout: Duration::from_secs(2),
            timeout_retries: 0,
        })
        .unwrap(),
    );
    let err_412 = qr4.start().unwrap_err();
    h412.join().unwrap();
    assert!(
        err_412.contains("-412") || err_412.contains("请求被拦截"),
        "expected JSON error details from HTTP 412, got: {err_412}"
    );
}
