//! `yard logs`, with something that answers as logbook does.

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use http::{HeaderValue, StatusCode};
use telegraph::identity::{Key, HEADER};
use telegraph::server::{json, serve};
use tokio::net::TcpListener;

const LINES: &str = concat!(
    r#"{"time":"2026-12-30T15:04:05.123Z","about":"roundhouse:shop:function/resize","call":"9f2c4e1a","text":"resized 3 images","from":"roundhouse"}"#,
    "\n",
    r#"{"time":"2026-12-30T15:04:07.801Z","about":"roundhouse:shop:function/resize","call":"a01b77d0","level":"error","text":"stopped after 30 s","from":"roundhouse"}"#,
    "\n",
    r#"{"time":"2026-12-30T15:04:07.802Z","about":"roundhouse:shop:function/resize","text":"a\u001b[31mb\nc\u202ed","from":"roundhouse"}"#,
    "\n",
);

/// What `yard` printed, and each request that was made, with whether it was signed.
struct Ran {
    output: Output,
    asked: Vec<(String, bool)>,
}

impl Ran {
    fn out(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }

    fn err(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }
}

/// Runs `yard` against a logbook that answers with this.
async fn yard(args: &[&str], status: u16, body: &'static str, headers: &[&'static str]) -> Ran {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (seen, headers) = (asked.clone(), headers.to_vec());
    tokio::spawn(serve(listener, 4, std::future::pending(), move |request| {
        let signed = request.headers().contains_key(HEADER);
        seen.lock()
            .unwrap()
            .push((request.uri().to_string(), signed));
        let status = StatusCode::from_u16(status).unwrap();
        let mut answer = json(status, &serde_json::Value::Null);
        *answer.body_mut() = body.into();
        for name in &headers {
            let value = HeaderValue::from_static("true");
            answer.headers_mut().insert(*name, value);
        }
        async move { answer }
    }));
    let folder = tempfile::tempdir().unwrap();
    let key = folder.path().join("key");
    Key::open(&key).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_yard"))
        .args(args)
        .env("LOGBOOK_URL", url)
        .env("STATIONMASTER_ACCOUNT", "stationmaster:shop:account/dev")
        .env("STATIONMASTER_KEY", key)
        .output()
        .unwrap();
    let asked = asked.lock().unwrap().clone();
    Ran { output, asked }
}

#[tokio::test(flavor = "multi_thread")]
async fn lines_of_one_function() {
    let args = ["logs", "function/resize", "--tenant", "shop"];
    let ran = yard(&args, 200, LINES, &[]).await;
    assert_eq!(ran.output.status.code(), Some(0), "{}", ran.err());
    assert_eq!(
        ran.out(),
        "15:04:05.123  9f2c  resized 3 images\n\
         15:04:07.801  a01b  error: stopped after 30 s\n\
         15:04:07.802        a\\u{1b}[31mb\\u{a}c\\u{202e}d\n"
    );
    assert_eq!(ran.err(), "");
    let asked = "/v1/tenants/shop/lines?about=function%2Fresize".to_string();
    assert_eq!(ran.asked, [(asked, true)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_asked_for_goes_to_logbook() {
    let args = [
        "logs", "--since", "10m", "--until", "1m", "--text", "a b&c", "--level", "error", "--call",
        "9f", "--trace", "4b", "--event", "A-1", "--limit", "5",
    ];
    let ran = yard(&args, 200, LINES, &[]).await;
    assert_eq!(ran.output.status.code(), Some(0), "{}", ran.err());
    let asked = "/v1/tenants/default/lines?since=10m&until=1m&text=a%20b%26c&level=error&call=9f\
                 &trace=4b&event=A-1&limit=5";
    assert_eq!(ran.asked[0].0, asked);
    // Of several things, each line says which.
    let first = "15:04:05.123  function/resize  9f2c  resized 3 images\n";
    assert!(ran.out().starts_with(first), "{}", ran.out());
}

#[tokio::test(flavor = "multi_thread")]
async fn lines_of_more_than_one_day_have_their_date() {
    let body = concat!(
        r#"{"time":"2026-12-29T23:59:59.000Z","about":"roundhouse:shop:function/resize","text":"a"}"#,
        "\n",
        r#"{"time":"2026-12-30T00:00:01.000Z","about":"roundhouse:shop:function/resize","text":"b"}"#,
        "\n",
    );
    let ran = yard(&["logs", "function/resize"], 200, body, &[]).await;
    assert_eq!(
        ran.out(),
        "2026-12-29 23:59:59.000        a\n2026-12-30 00:00:01.000        b\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_shown_is_said() {
    let headers = ["logbook-left-out", "logbook-incomplete"];
    let ran = yard(&["logs"], 200, "", &headers).await;
    assert_eq!(ran.output.status.code(), Some(0));
    assert_eq!(ran.out(), "");
    let err = ran.err();
    assert!(err.contains("you may not read"), "{err}");
    assert!(err.contains("could not be read"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_fails() {
    let ran = yard(&["logs"], 403, "not allowed", &[]).await;
    assert_eq!(ran.output.status.code(), Some(1));
    assert!(ran.err().contains("not allowed (403)"), "{}", ran.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_it_cannot_take_is_not_asked() {
    for args in [
        &["logs", "resize"][..],
        &["logs", "function/resize", "extra"],
        &["logs", "--since"],
        &["status", "--text", "x"],
        &["usage", "--level", "error"],
    ] {
        let ran = yard(args, 200, "", &[]).await;
        assert_eq!(ran.output.status.code(), Some(2), "{args:?}");
        assert!(ran.asked.is_empty(), "{args:?}");
    }
}
