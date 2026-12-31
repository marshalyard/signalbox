//! `yard logs`, with something that answers as logbook does.

use std::io::{BufRead, BufReader};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{HeaderValue, StatusCode};
use telegraph::identity::{Key, HEADER};
use telegraph::server::{json, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
    yard_answered(args, vec![(status, body)], headers).await
}

/// Against a logbook that gives these answers, one after another, and then the last again.
async fn yard_answered(
    args: &[&str],
    answers: Vec<(u16, &'static str)>,
    headers: &[&'static str],
) -> Ran {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (seen, headers) = (asked.clone(), headers.to_vec());
    tokio::spawn(serve(listener, 4, std::future::pending(), move |request| {
        let signed = request.headers().contains_key(HEADER);
        let mut seen = seen.lock().unwrap();
        // Reading is what the addresses alone stand for.
        let asked = match *request.method() {
            http::Method::GET => request.uri().to_string(),
            ref other => format!("{other} {}", request.uri()),
        };
        seen.push((asked, signed));
        let (status, body) = answers[seen.len().min(answers.len()) - 1];
        drop(seen);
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
        &["status", "--follow"],
        &["status", "--text", "x"],
        &["usage", "--level", "error"],
    ] {
        let ran = yard(args, 200, "", &[]).await;
        assert_eq!(ran.output.status.code(), Some(2), "{args:?}");
        assert!(ran.asked.is_empty(), "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn following_goes_on_after_the_last_line_when_the_answer_ends() {
    const FIRST: &str = concat!(
        r#"{"time":"2026-12-30T15:04:05.000Z","about":"roundhouse:shop:function/resize","text":"a"}"#,
        "\n\n",
        r#"{"time":"2026-12-30T15:04:06.000Z","about":"roundhouse:shop:function/resize","text":"b"}"#,
        "\n",
        r#"{"time":"2026-12-30T16:00:00.000Z","level":"warn","text":"3 lines are missing here"}"#,
        "\n",
    );
    const AGAIN: &str = concat!(
        r#"{"time":"2026-12-30T15:04:06.000Z","about":"roundhouse:shop:function/resize","text":"b"}"#,
        "\n",
        r#"{"time":"2026-12-31T00:00:01.000Z","about":"roundhouse:shop:function/resize","text":"c"}"#,
        "\n",
    );
    let args = ["logs", "function/resize", "--follow", "--since", "5m"];
    let answers = vec![(200, FIRST), (503, "later"), (200, AGAIN), (403, "not you")];
    let ran = yard_answered(&args, answers, &[]).await;
    assert_eq!(ran.output.status.code(), Some(1), "{}", ran.err());
    assert_eq!(
        ran.out(),
        "15:04:05.000        a\n\
         15:04:06.000        b\n\
         16:00:00.000        warn: 3 lines are missing here\n\
         2026-12-31 00:00:01.000        c\n"
    );
    assert!(ran.err().contains("not you (403)"), "{}", ran.err());
    let asked: Vec<&str> = ran.asked.iter().map(|(path, _)| path.as_str()).collect();
    let start = "/v1/tenants/default/lines?about=function%2Fresize";
    assert_eq!(asked[0], format!("{start}&since=5m&follow="));
    let after = format!("{start}&since=2026-12-30T15%3A04%3A06.000Z&limit=1000&follow=");
    assert_eq!(asked[1], after);
    assert_eq!(asked[2], after);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_is_shown_as_it_comes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // It sends one line, and the answer never ends.
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0; 4096]).await.unwrap();
        let line = "{\"time\":\"2026-12-30T15:04:05.000Z\",\"text\":\"now\"}\n";
        let answer = format!(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{line}\r\n",
            line.len()
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
        std::future::pending::<()>().await;
    });
    let folder = tempfile::tempdir().unwrap();
    let key = folder.path().join("key");
    Key::open(&key).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_yard"))
        .args(["logs", "function/resize", "--follow"])
        .env("LOGBOOK_URL", url)
        .env("STATIONMASTER_ACCOUNT", "stationmaster:shop:account/dev")
        .env("STATIONMASTER_KEY", key)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        said.send(line).unwrap();
    });
    let line = heard.recv_timeout(Duration::from_secs(10));
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(line.unwrap(), "15:04:05.000        now\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn lines_are_deleted_between_two_times() {
    let args = [
        "logs",
        "delete",
        "function/resize",
        "--tenant",
        "shop",
        "--since",
        "10m",
        "--until",
        "0s",
    ];
    let ran = yard(&args, 200, r#"{"deleted":2}"#, &[]).await;
    assert_eq!(ran.output.status.code(), Some(0), "{}", ran.err());
    assert_eq!(ran.out(), "deleted 2 lines\n");
    let asked = "POST /v1/tenants/shop/lines/delete?about=function%2Fresize&since=10m&until=0s";
    assert_eq!(ran.asked, [(asked.to_string(), true)]);

    let one = yard(&args, 200, r#"{"deleted":1}"#, &[]).await;
    assert_eq!(one.out(), "deleted 1 line\n");
    let refused = yard(&args, 403, "you may not delete these lines", &[]).await;
    assert_eq!(refused.output.status.code(), Some(1));
    assert!(
        refused.err().contains("you may not delete"),
        "{}",
        refused.err()
    );
    assert_eq!(refused.out(), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_deleted_unless_it_is_said_in_full() {
    let times = ["--since", "10m", "--until", "0s"];
    let one = "function/resize";
    for args in [
        vec!["logs", "delete", one],
        vec!["logs", "delete", one, "--since", "10m"],
        vec!["logs", "delete", one, "--until", "0s"],
        [&["logs", "delete"][..], &times].concat(),
        [&["logs", "delete", "resize"][..], &times].concat(),
        [&["logs", "delete", one, "--text", "password"][..], &times].concat(),
        [&["logs", "delete", one, "--follow"][..], &times].concat(),
    ] {
        let ran = yard(&args, 200, r#"{"deleted":2}"#, &[]).await;
        assert_eq!(ran.output.status.code(), Some(2), "{args:?}");
        assert!(ran.asked.is_empty(), "{args:?}: {:?}", ran.asked);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lines_of_the_installation() {
    let body = concat!(
        r#"{"time":"2026-12-30T15:04:05.123Z","about":"stationmaster::component/pointsman","text":"a"}"#,
        "\n",
    );
    let ran = yard(&["logs", "--installation"], 200, body, &[]).await;
    assert_eq!(ran.output.status.code(), Some(0), "{}", ran.err());
    assert_eq!(ran.out(), "15:04:05.123  component/pointsman        a\n");
    assert_eq!(ran.asked, [("/v1/lines".to_string(), true)]);

    let args = [
        "logs",
        "--installation",
        "component/pointsman",
        "--since",
        "10m",
    ];
    let ran = yard(&args, 200, body, &[]).await;
    assert_eq!(ran.out(), "15:04:05.123        a\n");
    let asked = "/v1/lines?about=component%2Fpointsman&since=10m";
    assert_eq!(ran.asked[0].0, asked);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_installation_is_of_no_tenant_and_nothing_of_it_is_deleted() {
    for args in [
        &["logs", "--installation", "--tenant", "shop"][..],
        &[
            "logs",
            "delete",
            "component/pointsman",
            "--installation",
            "--since",
            "1h",
            "--until",
            "0s",
        ],
        &["status", "--installation"],
    ] {
        let ran = yard(args, 200, "", &[]).await;
        assert_eq!(ran.output.status.code(), Some(2), "{args:?}: {}", ran.err());
        assert_eq!(ran.asked, [], "{args:?}");
    }
}
