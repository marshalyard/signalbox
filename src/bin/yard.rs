//! yard: tells signalbox what should exist.

use std::path::Path;
use std::process::ExitCode;

use serde_json::Value;
use signalbox::client::{documents, Client, Document};
use signalbox::store::DAYS;
use telegraph::tenant::DEFAULT;

const KINDS: [&str; 2] = ["function", "subscription"];
const USAGE: &str = "usage:
  yard apply -f <file.yaml>
  yard get function|subscription [--tenant <tenant>]
  yard get function|subscription/<name> [--tenant <tenant>]
  yard delete function|subscription/<name> [--tenant <tenant>]
  yard status
  yard usage [--tenant <tenant>] [--since <days>d]
  yard --version | --help

`code` in a file can name a file, as ./resize.wasm, or a tag, as resize:v1. It is pushed to goodshed, or
looked up there, before the function is declared.

SIGNALBOX_URL is where signalbox is, GOODSHED_URL where goodshed is, STATIONMASTER_ACCOUNT who you are, and
STATIONMASTER_KEY the file with your key.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (mut args, mut tenant, mut since) = (&args[..], None, None);
    loop {
        match *args {
            [ref rest @ .., "--tenant", value] if tenant.is_none() => {
                (args, tenant) = (rest, Some(value));
            }
            [ref rest @ .., "--since", value] if since.is_none() => {
                (args, since) = (rest, Some(value));
            }
            _ => break,
        }
    }
    let tenant = tenant.unwrap_or(DEFAULT);
    // What `function/resize` and the like name.
    let one = |thing: &str| {
        let (kind, name) = thing.split_once('/')?;
        let kind = KINDS.into_iter().find(|known| *known == kind)?;
        Some(Document {
            kind,
            tenant: tenant.into(),
            name: name.into(),
            spec: Value::Null,
        })
    };
    // Only usage is over a time.
    if since.is_some() && args != ["usage"] {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let result = match *args {
        ["usage"] => days(since.unwrap_or("7d"))
            .and_then(|days| ask(async |client| client.usage(tenant, days).await)),
        ["--version" | "-V"] => {
            println!("yard {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ["apply", "-f", path] => apply(path),
        ["status"] => ask(async |client| client.status().await),
        ["get", kind] if KINDS.contains(&kind) => {
            ask(async |client| client.list(kind, tenant).await.map(|()| true))
        }
        ["get", thing] if one(thing).is_some() => {
            let one = one(thing).expect("checked");
            ask(async |client| client.show(&one).await.map(|()| true))
        }
        ["delete", thing] if one(thing).is_some() => {
            let one = one(thing).expect("checked");
            ask(async |client| client.delete(&one).await)
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        // It has said what is wrong.
        Ok(false) => ExitCode::FAILURE,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

/// Reads `30d`.
fn days(since: &str) -> Result<u32, String> {
    let days = since.strip_suffix('d').and_then(|days| days.parse().ok());
    let days = days.filter(|days| (1..=DAYS).contains(days));
    days.ok_or_else(|| format!("--since is a number of days from 1d to {DAYS}d, not `{since}`"))
}

fn apply(path: &str) -> Result<bool, String> {
    let text = std::fs::read_to_string(path).map_err(|problem| format!("{path}: {problem}"))?;
    let documents = documents(&text).map_err(|problem| format!("{path}: {problem}"))?;
    // A file that is named in it is next to it.
    let folder = Path::new(path).parent().unwrap_or(Path::new("."));
    ask(async |client| client.apply(documents, folder).await)
}

/// Runs one command with a client.
fn ask(command: impl AsyncFnOnce(&Client) -> Result<bool, String>) -> Result<bool, String> {
    let client = Client::new(&|name| std::env::var(name).ok())?;
    let runtime = tokio::runtime::Runtime::new().map_err(|problem| problem.to_string())?;
    runtime.block_on(command(&client))
}
