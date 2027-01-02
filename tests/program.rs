//! The two programs, as people run them.

mod common;

use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::registry::{digest, Registry};
use common::{may, Ready, Yard, DEV, DIGEST, OPS, RESIZE};
use telegraph::connection::{Health, Usage};
use telegraph::server::{answer, read, serve};
use telegraph::testing::{Stationmaster, TIMES};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Another signalbox as a program, which knows the same people.
struct Program {
    child: Child,
    address: String,
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn config(yard: &Yard) -> String {
    let path = yard.folder.path().join("config.yaml");
    let text = format!(
        "server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{}' }}\nstationmaster: {{ url: 'http://{}', public_key: '{}' }}\n",
        yard.storage().display(), yard.station.address, yard.station.identity.key.public()
    );
    std::fs::write(&path, text).unwrap();
    path.to_str().unwrap().into()
}

fn signalbox(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_signalbox"));
    command.args(args);
    command
}

fn run(yard: &Yard) -> Program {
    let log = yard.folder.path().join("log");
    let mut child = signalbox(&["run", &config(yard)])
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        let text = std::fs::read_to_string(&log).unwrap();
        // A line may be there only in part.
        let address = text
            .split_inclusive('\n')
            .find_map(|line| line.strip_prefix("listening on ")?.strip_suffix('\n'));
        if let Some(address) = address {
            let address = address.into();
            return Program { child, address };
        }
        assert!(child.try_wait().unwrap().is_none(), "{text}");
        assert!(start.elapsed() < Duration::from_secs(20), "{text}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

async fn ask(yard: &Yard, address: &str, args: &[&str]) -> Output {
    ask_with(yard, address, "http://127.0.0.1:1", args).await
}

/// With a goodshed to push to.
async fn ask_with(yard: &Yard, address: &str, goodshed: &str, args: &[&str]) -> Output {
    ask_as(yard, DEV, address, goodshed, args).await
}

async fn ask_as(yard: &Yard, who: &str, address: &str, goodshed: &str, args: &[&str]) -> Output {
    let key = yard.folder.path().join(who.replace([':', '/'], "-"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_yard"));
    command
        .args(args)
        .env("SIGNALBOX_URL", format!("http://{address}"))
        .env("GOODSHED_URL", goodshed)
        .env("STATIONMASTER_ACCOUNT", who)
        .env("STATIONMASTER_KEY", key)
        .stdin(Stdio::null());
    let output = tokio::task::spawn_blocking(move || command.output());
    output.await.unwrap().unwrap()
}

fn said(output: &Output, code: i32) -> String {
    let problem = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned() + &problem
}

#[tokio::test(flavor = "multi_thread")]
async fn yard_applies_shows_and_deletes() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let file = yard.folder.path().join("shop.yaml");
    let file = file.to_str().unwrap();
    let one = |name: &str| {
        format!(
            "kind: Function\ntenant: shop\nname: {name}\nruntime: wasm\ncode: {name}@{DIGEST}\n"
        )
    };
    std::fs::write(
        file,
        format!("# Two.\n{}---\n{}", one("resize"), one("crop")),
    )
    .unwrap();
    let applied = said(&ask(&yard, &yard.address, &["apply", "-f", file]).await, 0);
    let lines: Vec<Vec<&str>> = applied
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        lines,
        [["function/resize", "live"], ["function/crop", "live"]]
    );

    roundhouse.says("roundhouse:shop:function/crop", Err("no such code".into()));
    std::fs::write(file, one("crop") + "timeout: 9s\n").unwrap();
    let refused = said(&ask(&yard, &yard.address, &["apply", "-f", file]).await, 1);
    assert!(
        refused.ends_with("refused: roundhouse: no such code\n"),
        "{refused}"
    );

    // The subscription first, although it needs the function.
    let _pointsman = yard.pointsman().await;
    let orders =
        "kind: Subscription\ntenant: shop\nname: orders\nmatch: { type: 'order.*' }\nto: later\n";
    std::fs::write(file, format!("{orders}---\n{}", one("later"))).unwrap();
    let applied = said(&ask(&yard, &yard.address, &["apply", "-f", file]).await, 0);
    let lines: Vec<Vec<&str>> = applied
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        lines,
        [["subscription/orders", "live"], ["function/later", "live"]]
    );
    let tenant = ["--tenant", "shop"];
    let list = ["get", "subscription", tenant[0], tenant[1]];
    let listed = said(&ask(&yard, &yard.address, &list).await, 0);
    assert!(listed.starts_with("subscription/orders "), "{listed}");
    let show = ["get", "subscription/orders", tenant[0], tenant[1]];
    let shown = said(&ask(&yard, &yard.address, &show).await, 0);
    assert!(shown.contains("\"to\": \"later\""), "{shown}");
    let delete = ["delete", "subscription/orders", tenant[0], tenant[1]];
    let gone = said(&ask(&yard, &yard.address, &delete).await, 0);
    assert!(
        gone.contains("subscription/orders") && gone.ends_with("deleted\n"),
        "{gone}"
    );

    std::fs::write(file, one("crop") + "---\nkind: Funktion\n").unwrap();
    let wrong = said(&ask(&yard, &yard.address, &["apply", "-f", file]).await, 1);
    assert!(
        wrong.contains("line 7: there is no kind `Funktion`"),
        "{wrong}"
    );

    let shop = ["--tenant", "shop"];
    let get = ["get", "function/resize", shop[0], shop[1]];
    let shown = said(&ask(&yard, &yard.address, &get).await, 0);
    assert!(shown.contains("\"state\": \"live\""), "{shown}");
    let list = ["get", "function", shop[0], shop[1]];
    assert_eq!(
        said(&ask(&yard, &yard.address, &list).await, 0)
            .lines()
            .count(),
        3
    );
    let delete = ["delete", "function/resize", shop[0], shop[1]];
    let deleted = said(&ask(&yard, &yard.address, &delete).await, 0);
    assert!(deleted.ends_with("deleted\n"), "{deleted}");
    // What is gone already counts as done.
    said(&ask(&yard, &yard.address, &delete).await, 0);
    said(&ask(&yard, &yard.address, &get).await, 1);
    // Not `shop`, but the tenant that is meant if none is named.
    let other = said(&ask(&yard, &yard.address, &get[..2]).await, 1);
    assert!(
        other.contains("roundhouse:default:function/resize (403)"),
        "{other}"
    );
    said(&ask(&yard, &yard.address, &["get"]).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_program_runs_alone_and_stops_when_asked() {
    let mut yard = Yard::new().await;
    yard.stop().await;
    let path = config(&yard);
    assert_eq!(
        said(&signalbox(&["check", &path]).output().unwrap(), 0),
        "ok\n"
    );
    let mut program = run(&yard);
    // Each keeps in memory what is in the file, so a second one must not start.
    let second = said(&signalbox(&["run", &path]).output().unwrap(), 1);
    assert!(second.contains("another signalbox is using it"), "{second}");
    let restored = said(&signalbox(&["restored", &path]).output().unwrap(), 1);
    assert!(
        restored.contains("another signalbox is using it"),
        "{restored}"
    );
    let list = ["get", "function", "--tenant", "shop"];
    assert_eq!(said(&ask(&yard, &program.address, &list).await, 0), "");
    let id = program.child.id().to_string();
    Command::new("kill").args(["-TERM", &id]).status().unwrap();
    assert_eq!(program.child.wait().unwrap().code(), Some(0));
    said(&signalbox(&["restored", &path]).output().unwrap(), 0);

    std::fs::write(&path, "server: {}\n").unwrap();
    let without = said(&signalbox(&["check", &path]).output().unwrap(), 1);
    assert!(without.contains("stationmaster: is needed"), "{without}");
}

const WASM: &[u8] = b"\0asm\x0d\0\x01\0 a function";

/// Writes a function with this `code` next to a folder with its file.
fn declare(yard: &Yard, code: &str) -> String {
    let folder = yard.folder.path().join("build");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("resize.wasm"), WASM).unwrap();
    let file = yard.folder.path().join("resize.yaml");
    let text = format!("kind: Function\ntenant: shop\nname: resize\nruntime: wasm\ncode: {code}\n");
    std::fs::write(&file, text).unwrap();
    file.to_str().unwrap().into()
}

#[tokio::test(flavor = "multi_thread")]
async fn yard_pushes_the_file_that_code_names_once() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let registry = Registry::default();
    let goodshed = registry.start().await;
    // The path is from the folder of the YAML file, not from where `yard` runs.
    let file = declare(&yard, "build/resize.wasm");
    let apply = ["apply", "-f", &file];
    let applied = said(&ask_with(&yard, &yard.address, &goodshed, &apply).await, 0);
    assert!(applied.ends_with("live\n"), "{applied}");

    let component = &roundhouse.functions()["roundhouse:shop:function/resize"]["component"];
    let (at, image) = component.as_str().unwrap().split_once('@').unwrap();
    assert_eq!(at, "goodshed:8070/shop/resize");
    let stored = registry.stored().images[&format!("shop/resize/{image}")].clone();
    assert_eq!(digest(&stored), image);
    let stored: serde_json::Value = serde_json::from_slice(&stored).unwrap();
    assert_eq!(stored["layers"][0]["mediaType"], "application/wasm");
    assert_eq!(stored["layers"][0]["digest"], digest(WASM));
    assert_eq!(
        registry.stored().files[&format!("shop/resize/{}", digest(WASM))],
        WASM
    );

    // The function and the empty config. Nothing is sent again.
    assert_eq!(registry.stored().uploads, 2);
    said(&ask_with(&yard, &yard.address, &goodshed, &apply).await, 0);
    assert_eq!(registry.stored().uploads, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn yard_turns_a_tag_into_a_digest() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let registry = Registry::default();
    let goodshed = registry.start().await;
    let image = b"an image".to_vec();
    registry
        .stored()
        .images
        .insert("shop/resize/v1".into(), image.clone());
    let file = declare(&yard, "resize:v1");
    said(
        &ask_with(&yard, &yard.address, &goodshed, &["apply", "-f", &file]).await,
        0,
    );
    let component = &roundhouse.functions()["roundhouse:shop:function/resize"]["component"];
    let expected = format!("goodshed:8070/shop/resize@{}", digest(&image));
    assert_eq!(component.as_str(), Some(expected.as_str()));

    let file = declare(&yard, "resize:v2");
    let output = ask_with(&yard, &yard.address, &goodshed, &["apply", "-f", &file]).await;
    let wrong = said(&output, 1);
    assert!(wrong.contains("there is no `resize:v2`"), "{wrong}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_declared_if_its_code_cannot_be_pushed() {
    let yard = Yard::new().await;
    let registry = Registry::default();
    let goodshed = registry.start().await;

    let file = declare(&yard, "./missing.wasm");
    let output = ask_with(&yard, &yard.address, &goodshed, &["apply", "-f", &file]).await;
    let wrong = said(&output, 1);
    assert!(wrong.contains("missing.wasm"), "{wrong}");

    // It would be stored as WebAssembly.
    let image = declare(&yard, "./resize.tar");
    let text = std::fs::read_to_string(&image).unwrap();
    std::fs::write(&image, text.replace("runtime: wasm", "runtime: container")).unwrap();
    let output = ask_with(&yard, &yard.address, &goodshed, &["apply", "-f", &image]).await;
    let wrong = said(&output, 1);
    assert!(
        wrong.contains("`docker push`") && wrong.contains("resize:v1"),
        "{wrong}"
    );
    assert_eq!(registry.stored().uploads, 0);

    registry.stored().refuses = true;
    let file = declare(&yard, "build/resize.wasm");
    let output = ask_with(&yard, &yard.address, &goodshed, &["apply", "-f", &file]).await;
    let wrong = said(&output, 1);
    assert!(wrong.contains("you may not push here (403)"), "{wrong}");
    assert_eq!(yard.send(DEV, "GET", RESIZE, "").await.status, 404);
}

/// Run with `SIGNALBOX_TEST_GOODSHED=<path of goodshed> cargo test -- --ignored`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a goodshed program"]
async fn yard_pushes_to_a_real_goodshed() {
    let program = std::env::var("SIGNALBOX_TEST_GOODSHED").expect("SIGNALBOX_TEST_GOODSHED");
    let yard = {
        let mut yard = Yard::new().await;
        yard.may(DEV, &["roundhouse:*"], "*:shop:*");
        yard
    };
    let _roundhouse = yard.roundhouse().await;
    // goodshed has a stationmaster of its own here, as this one serves one component. The accounts are
    // the same.
    let storage = yard.folder.path().join("goodshed");
    let folder = yard.folder.path();
    let mut station = Stationmaster::new("goodshed", &storage, folder, TIMES).await;
    let actions = ["goodshed:PullImage", "goodshed:PushImage"];
    may(&mut station, DEV, &actions, "*:shop:*");

    let config = yard.folder.path().join("goodshed.yaml");
    let text = format!(
        "server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{}' }}\nlimits: {{ keep_free: 1MiB }}\nstationmaster: {{ url: 'http://{}', public_key: '{}' }}\n",
        storage.display(), station.address, station.identity.key.public()
    );
    std::fs::write(&config, text).unwrap();
    let log = yard.folder.path().join("goodshed.log");
    let child = Command::new(program)
        .args(["run", config.to_str().unwrap()])
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut goodshed = Program {
        child,
        address: String::new(),
    };
    let start = Instant::now();
    while goodshed.address.is_empty() {
        let text = std::fs::read_to_string(&log).unwrap();
        let listens = text
            .split_inclusive('\n')
            .find_map(|line| line.strip_prefix("listening on ")?.strip_suffix('\n'));
        goodshed.address = listens.unwrap_or_default().into();
        assert!(goodshed.child.try_wait().unwrap().is_none(), "{text}");
        assert!(start.elapsed() < Duration::from_secs(20), "{text}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let url = format!("http://{}", goodshed.address);

    let file = declare(&yard, "build/resize.wasm");
    let apply = ["apply", "-f", &file];
    // goodshed needs a moment until it has the permissions.
    let start = Instant::now();
    loop {
        let output = ask_with(&yard, &yard.address, &url, &apply).await;
        if !String::from_utf8_lossy(&output.stderr).contains("(503)") {
            said(&output, 0);
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{}",
            std::fs::read_to_string(&log).unwrap()
        );
    }
    // Again, with what is there already.
    said(&ask_with(&yard, &yard.address, &url, &apply).await, 0);

    let file = declare(&yard, "resize:v1");
    let output = ask_with(&yard, &yard.address, &url, &["apply", "-f", &file]).await;
    let wrong = said(&output, 1);
    assert!(wrong.contains("there is no `resize:v1`"), "{wrong}");

    // Without the permission, in goodshed's words.
    may(&mut station, DEV, &["goodshed:PullImage"], "*:shop:*");
    station.settled().await;
    let file = declare(&yard, "build/resize.wasm");
    std::fs::write(yard.folder.path().join("build/resize.wasm"), b"other code").unwrap();
    let start = Instant::now();
    loop {
        let output = ask_with(&yard, &yard.address, &url, &["apply", "-f", &file]).await;
        if output.status.code() == Some(1) {
            let wrong = said(&output, 1);
            assert!(
                wrong.contains("goodshed: ") && wrong.contains("(403)"),
                "{wrong}"
            );
            assert!(!wrong.contains("goodshed:  "), "{wrong}");
            println!("{wrong}");
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "it still may");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn yard_shows_how_every_component_is() {
    let goodshed = Ready::new().await;
    let stationmaster = Ready::new().await;
    let mut yard = Yard::new().await;
    yard.stop().await;
    yard.goodshed = goodshed.address.clone();
    yard.stationmaster = stationmaster.address.clone();
    yard.start().await;
    let health = |version: &str| Health {
        ready: true,
        reason: String::new(),
        version: version.into(),
    };
    let says = std::sync::Arc::new(std::sync::Mutex::new(health("0.13.0")));
    let _roundhouse = yard.roundhouse_saying(says).await;

    let status = async |code| {
        said(
            &ask_as(&yard, OPS, &yard.address, "http://127.0.0.1:1", &["status"]).await,
            code,
        )
    };
    let start = Instant::now();
    let shown = loop {
        // pointsman is not there, so not all is well.
        let shown = status(1).await;
        if shown.matches(" ready ").count() == 3 {
            break shown;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{shown}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let lines: Vec<Vec<&str>> = shown
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(lines[0], ["component", "health", "for", "version"]);
    assert_eq!(lines[1][..2], ["roundhouse", "ready"]);
    assert_eq!(lines[1].last(), Some(&"0.13.0"));
    assert_eq!(lines[2][..2], ["pointsman", "unknown"]);
    assert!(shown.contains("is not connected"), "{shown}");
    assert_eq!(lines[3][..2], ["stationmaster", "ready"]);
    assert_eq!(lines[4][..2], ["goodshed", "ready"]);

    // Only operators see it.
    let refused = ask(&yard, &yard.address, &["status"]).await;
    let refused = said(&refused, 1);
    assert!(refused.contains("403"), "{refused}");
    assert!(!refused.contains("roundhouse "), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn yard_shows_what_a_tenant_used() {
    let mut yard = Yard::new().await;
    yard.may(DEV, &["signalbox:ReadUsage"], "signalbox:shop:usage");
    yard.station.settled().await;
    let address = yard.address.clone();
    let shown = async |args: &[&str], code| said(&ask(&yard, &address, args).await, code);
    let nothing = shown(&["usage", "--tenant", "shop"], 0).await;
    assert_eq!(nothing, "nothing was used in the last 7 days\n");

    let calls = Usage::default();
    calls.add("shop", "function/resize", "calls", 1204);
    calls.add("shop", "function/resize", "failed", 3);
    calls.add("shop", "function/resize", "run_ms", 41_200);
    let _roundhouse = yard.roundhouse_counting(&calls).await;
    let events = Usage::default();
    events.add("shop", "", "received", 1210);
    events.add("shop", "subscription/orders", "delivered", 1198);
    events.add("shop", "subscription/orders", "failed_attempts", 5);
    let _pointsman = yard.pointsman_counting(&events).await;

    let expected = "\
function/resize           1204 calls, 3 failed, 0 throttled, 41 s of run time
subscription/orders       1198 delivered, 5 failed attempts, 0 dead-lettered
events received           1210
";
    let start = Instant::now();
    loop {
        let now = shown(&["usage", "--since", "30d", "--tenant", "shop"], 0).await;
        if now == expected {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{now}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for wrong in ["0d", "91d", "7", "d", "-1d"] {
        let said = shown(&["usage", "--tenant", "shop", "--since", wrong], 1).await;
        assert!(said.contains("--since"), "{said}");
    }
    // Another tenant's is not theirs to see.
    let refused = shown(&["usage", "--tenant", "other"], 1).await;
    assert!(refused.contains("403"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_signalbox_says_goes_to_logbook() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let logbook = listener.local_addr().unwrap();
    let (records, mut received) = mpsc::unbounded_channel();
    tokio::spawn(serve(listener, 8, std::future::pending(), move |request| {
        let records = records.clone();
        async move {
            // It is also asked whether it is ready.
            if request.method() == http::Method::POST {
                let within = Duration::from_secs(5);
                let body = read(request.into_body(), 1 << 20, within).await.unwrap();
                let _ = records.send(String::from_utf8(body.to_vec()).unwrap());
            }
            answer(http::StatusCode::OK, "{}")
        }
    }));
    let mut yard = Yard::new().await;
    yard.stop().await;
    let path = config(&yard);
    let mut yaml = std::fs::read_to_string(&path).unwrap();
    yaml.push_str(&format!("logbook: http://{logbook}\n"));
    std::fs::write(&path, yaml).unwrap();
    let log = yard.folder.path().join("log");
    let _signalbox = Program {
        child: signalbox(&["run", &path])
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address: String::new(),
    };
    // They can come in several parts.
    let mut sent = String::new();
    while !["stationmaster::component/signalbox", "listening on "]
        .iter()
        .all(|text| sent.contains(text))
    {
        let more = tokio::time::timeout(Duration::from_secs(20), received.recv()).await;
        let said = std::fs::read_to_string(&log).unwrap();
        sent += &more.unwrap_or_else(|_| panic!("{said}\n{sent}")).unwrap();
    }
}

/// An operator gives the host. The route comes first in its file, although it needs the function.
#[tokio::test(flavor = "multi_thread")]
async fn yard_applies_routes_and_hosts() {
    let yard = Yard::new().await;
    let (_roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    let file = yard.folder.path().join("file.yaml");
    let file = file.to_str().unwrap();
    let ask = async |who: &str, args: &[&str]| {
        said(
            &ask_as(&yard, who, &yard.address, "http://127.0.0.1:1", args).await,
            0,
        )
    };
    std::fs::write(file, "kind: Host\ntenant: shop\nname: shop.example\n").unwrap();
    let applied = ask(OPS, &["apply", "-f", file]).await;
    assert_eq!(
        applied.split_whitespace().collect::<Vec<_>>(),
        ["host/shop.example", "live"]
    );
    let text = format!(
        "kind: Route\ntenant: shop\nname: web\nhost: shop.example\npath: /*\nto: resize\naccess: public\n\
         ---\nkind: Function\ntenant: shop\nname: resize\nruntime: wasm\ncode: resize@{DIGEST}\n"
    );
    std::fs::write(file, text).unwrap();
    let applied = ask(DEV, &["apply", "-f", file]).await;
    assert_eq!(applied.matches("live").count(), 2, "{applied}");
    // The document is a file next to the one that names it.
    let api = "kind: Api\ntenant: shop\nname: items\nhost: shop.example\npath: /api\nspec: ./items.yaml\n";
    std::fs::write(file, api).unwrap();
    let apply = ["apply", "-f", file];
    let missing = ask_as(&yard, DEV, &yard.address, "http://127.0.0.1:1", &apply).await;
    let missing = said(&missing, 1);
    assert!(missing.contains("items.yaml"), "{missing}");
    let document = "openapi: 3.1.0\npaths:\n  /items:\n    get:\n      operationId: list\n      \
                    x-marshalyard: { function: resize, access: stationmaster }\n";
    std::fs::write(yard.folder.path().join("items.yaml"), document).unwrap();
    let applied = ask(DEV, &["apply", "-f", file]).await;
    assert_eq!(
        applied.split_whitespace().collect::<Vec<_>>(),
        ["api/items", "live"]
    );
    let held = gatehouse.functions()["gatehouse:shop:api/items"].clone();
    assert!(
        held["spec"].as_str().unwrap().contains("operationId"),
        "{held}"
    );
    let gone = ask(DEV, &["delete", "api/items", "--tenant", "shop"]).await;
    assert!(gone.ends_with("deleted\n"), "{gone}");

    let listed = ask(OPS, &["get", "host"]).await;
    assert!(listed.starts_with("host/shop.example "), "{listed}");
    let gone = ask(DEV, &["delete", "route/web", "--tenant", "shop"]).await;
    assert!(gone.ends_with("deleted\n"), "{gone}");
    let gone = ask(OPS, &["delete", "host/shop.example"]).await;
    assert!(gone.ends_with("deleted\n"), "{gone}");
}
