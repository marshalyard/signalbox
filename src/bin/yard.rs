//! yard: tells signalbox what should exist.

use std::path::Path;
use std::process::ExitCode;

use serde_json::Value;
use signalbox::client::{documents, Client, Document, KINDS};
use signalbox::store::DAYS;
use telegraph::tenant::DEFAULT;

const USAGE: &str = "usage:
  yard apply -f <file.yaml>
  yard get <kind> [--tenant <tenant>]
  yard get <kind>/<name> [--tenant <tenant>]
  yard delete <kind>/<name> [--tenant <tenant>]
  yard logs [function/<name>] [--tenant <tenant>] [--follow] [--since <time>] [--until <time>] [--text <text>]
            [--level <level>] [--call <id>] [--trace <id>] [--event <id>] [--limit <number>]
  yard logs --installation [component/<name>] [the same options]
  yard logs delete function/<name> --since <time> --until <time> [--tenant <tenant>]
  yard status
  yard usage [--tenant <tenant>] [--since <days>d]
  yard --version | --help

A <kind> is function, subscription, route, api or host. Hosts belong to no tenant and are for operators.

`code` in a file can name a file, as ./resize.wasm, or a tag, as resize:v1. It is pushed to goodshed, or
looked up there, before the function is declared. `spec` of an Api names the file of its OpenAPI document.

SIGNALBOX_URL is where signalbox is, GOODSHED_URL where goodshed is, STATIONMASTER_ACCOUNT who you are, and
STATIONMASTER_KEY the file with your key. `yard logs` asks logbook, at LOGBOOK_URL. A <time> is such as 10m,
or 2026-12-30T15:04:05Z; without --since it is the last hour. `yard logs delete` takes both, and nothing brings
the lines back; `--until 0s` is now. `--installation` shows what the components say themselves, which only
operators may read.";

/// The options of `yard logs`, which are logbook's parameters.
const ASKED: [&str; 8] = [
    "--since", "--until", "--text", "--level", "--call", "--trace", "--event", "--limit",
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // The options that take no value.
    let follow = args.contains(&"--follow");
    let installation = args.contains(&"--installation");
    let args: Vec<&str> = args
        .into_iter()
        .filter(|arg| !["--follow", "--installation"].contains(arg))
        .collect();
    let (mut args, mut tenant, mut asked) = (&args[..], None, Vec::new());
    loop {
        match *args {
            [ref rest @ .., "--tenant", value] if tenant.is_none() => {
                (args, tenant) = (rest, Some(value));
            }
            [ref rest @ .., option, value] if ASKED.contains(&option) => {
                if asked.iter().any(|(known, _)| *known == &option[2..]) {
                    break;
                }
                asked.insert(0, (&option[2..], value));
                args = rest;
            }
            _ => break,
        }
    }
    // Lines of the installation are of no tenant, and only `yard logs` shows them.
    let wrong = installation
        && (tenant.is_some() || args.first() != Some(&"logs") || args.get(1) == Some(&"delete"));
    let tenant = tenant.unwrap_or(DEFAULT);
    let of = (!installation).then_some(tenant);
    // What `function/resize` and the like name.
    let one = |thing: &str| {
        let (kind, name) = thing.split_once('/')?;
        let (_, kind) = KINDS.into_iter().find(|(_, known)| *known == kind)?;
        Some(Document {
            kind,
            tenant: if kind == "host" { "" } else { tenant }.into(),
            name: name.into(),
            spec: Value::Null,
        })
    };
    // Only usage is over a time too, and it takes nothing else of these.
    let since = asked.iter().find(|(name, _)| *name == "since");
    let since = since.map(|(_, value)| *value);
    let takes_these = match args {
        // Both times, so that nothing goes that was not meant.
        ["logs", "delete", ..] => {
            !follow
                && asked.len() == 2
                && since.is_some()
                && asked.iter().any(|(name, _)| *name == "until")
        }
        ["logs", ..] => true,
        ["usage"] => asked.len() == usize::from(since.is_some()),
        _ => asked.is_empty(),
    };
    if wrong || !takes_these || (follow && args.first() != Some(&"logs")) {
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
        ["logs"] => logs(of, &asked, follow),
        ["logs", "delete", thing] if thing.contains('/') => {
            asked.insert(0, ("about", thing));
            ask(async |client| client.delete_logs(tenant, &asked).await)
        }
        // Only what a component calls `kind/name`, as other words are a mistake.
        ["logs", thing] if thing.contains('/') => {
            asked.insert(0, ("about", thing));
            logs(of, &asked, follow)
        }
        ["status"] => ask(async |client| client.status().await),
        ["get", kind] if KINDS.iter().any(|(_, known)| *known == kind) => {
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

fn logs(tenant: Option<&str>, asked: &[(&str, &str)], follow: bool) -> Result<bool, String> {
    ask(async |client| {
        if follow {
            client.follow(tenant, asked).await
        } else {
            client.logs(tenant, asked).await
        }
    })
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
