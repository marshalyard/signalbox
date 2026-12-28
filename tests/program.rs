//! The two programs, as people run them.

mod common;

use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{Yard, DEV, DIGEST};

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
    let key = yard.folder.path().join(DEV.replace([':', '/'], "-"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_yard"));
    command
        .args(args)
        .env("SIGNALBOX_URL", format!("http://{address}"))
        .env("STATIONMASTER_ACCOUNT", DEV)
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
        2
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
