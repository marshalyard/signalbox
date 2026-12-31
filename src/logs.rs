//! How `yard` asks logbook for lines, and shows them.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::time::Duration;

use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use serde_json::Value;
use telegraph::client::Api;

/// The address of the lines that `asked` picks: of a tenant, or without one of the installation.
pub fn path(tenant: Option<&str>, asked: &[(&str, &str)]) -> String {
    let path = match tenant {
        Some(tenant) => format!("/v1/tenants/{}/lines", encoded(tenant)),
        None => "/v1/lines".into(),
    };
    with(path, asked)
}

/// The address where the lines that `asked` picks are deleted.
pub fn deletion_path(tenant: &str, asked: &[(&str, &str)]) -> String {
    let path = format!("/v1/tenants/{}/lines/delete", encoded(tenant));
    with(path, asked)
}

fn with(mut path: String, asked: &[(&str, &str)]) -> String {
    for (at, (name, value)) in asked.iter().enumerate() {
        let start = if at == 0 { '?' } else { '&' };
        let _ = write!(path, "{start}{name}={}", encoded(value));
    }
    path
}

fn encoded(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// The lines, with the date too if they are of more than one day.
pub fn shown(lines: &[Value], named: bool) -> String {
    let dated = lines.first().map(day) != lines.last().map(day);
    lines
        .iter()
        .map(|line| shown_line(line, named, dated))
        .collect()
}

fn day(line: &Value) -> String {
    field(line, "time").chars().take(10).collect()
}

fn field(line: &Value, name: &str) -> String {
    clean(line[name].as_str().unwrap_or_default())
}

/// A line as its time, what it is about if `named`, the start of its call, and its text.
fn shown_line(line: &Value, named: bool, dated: bool) -> String {
    let time = field(line, "time");
    // `2026-12-30T15:04:05.123Z`
    let time = time.strip_suffix('Z').unwrap_or(&time);
    let mut shown = match time.split_once('T') {
        Some((date, clock)) if dated => format!("{date} {clock}"),
        Some((_, clock)) => clock.into(),
        None => time.into(),
    };
    if named {
        let about = field(line, "about");
        let own = about.splitn(3, ':').last().unwrap_or_default();
        let _ = write!(shown, "  {own}");
    }
    let call: String = field(line, "call").chars().take(4).collect();
    let _ = write!(shown, "  {call:<4}  ");
    if let Some(level) = line["level"].as_str() {
        let _ = write!(shown, "{}: ", clean(level));
    }
    shown += &field(line, "text");
    shown.push('\n');
    shown
}

/// Whether each line has to say what it is about: unless one thing was asked for.
pub fn named(asked: &[(&str, &str)]) -> bool {
    !asked
        .iter()
        .any(|(name, value)| *name == "about" && !value.ends_with('*'))
}

/// Says what logbook did not show.
pub fn notes(headers: &HeaderMap) {
    if headers.contains_key("logbook-left-out") {
        eprintln!("note: there are lines that you may not read");
    }
    if headers.contains_key("logbook-incomplete") {
        eprintln!("note: some lines could not be read and are missing");
    }
}

/// How long to wait for more before the connection is taken for lost. logbook says something every
/// 15 s.
const SILENCE: Duration = Duration::from_secs(45);
/// The pauses between tries to connect again.
const PAUSE: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(10));

/// What was shown of a follow, so that it can go on after a connection is lost.
#[derive(Default)]
struct Shown {
    /// The latest time of a line of the store, and the lines of that time.
    last: String,
    at_last: HashSet<String>,
    /// The day of the line before.
    day: Option<String>,
}

impl Shown {
    /// Prints a line, unless it has been.
    fn print(&mut self, raw: &str, named: bool) -> Result<(), String> {
        if raw.is_empty() || self.at_last.contains(raw) {
            return Ok(());
        }
        let line: Value = serde_json::from_str(raw)
            .map_err(|problem| format!("the answer is not JSON: {problem}"))?;
        let dated = self
            .day
            .as_ref()
            .is_some_and(|before| *before != day(&line));
        self.day = Some(day(&line));
        let shown = shown_line(&line, named && line["about"].is_string(), dated);
        // Whoever read it may have left, as `head` does.
        if std::io::stdout().write_all(shown.as_bytes()).is_err() {
            std::process::exit(0);
        }
        // A line that logbook made up, to say that some are missing, is not one to go on after.
        let Some(time) = line["about"].is_string().then(|| field(&line, "time")) else {
            return Ok(());
        };
        if time > self.last {
            self.last.clone_from(&time);
            self.at_last.clear();
        }
        if time == self.last {
            self.at_last.insert(raw.into());
        }
        Ok(())
    }

    /// What to ask for: what was asked, or what comes after the last line.
    fn asking<'a>(&'a self, asked: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut asking = asked.to_vec();
        if !self.last.is_empty() {
            asking.retain(|(name, _)| !["since", "limit"].contains(name));
            asking.push(("since", &self.last));
            asking.push(("limit", "1000"));
        }
        asking.push(("follow", ""));
        asking
    }
}

/// Prints the lines that `asked` picks, and then each that comes, until it is stopped or
/// refused. A lost connection is made again.
pub async fn follow(
    logbook: &Api,
    tenant: Option<&str>,
    asked: &[(&str, &str)],
) -> Result<bool, String> {
    let named = named(asked);
    let mut shown = Shown::default();
    let mut pause = PAUSE.0;
    // Whether a connection was made, and whether it is missed at the moment.
    let (mut was, mut lost) = (false, false);
    loop {
        let problem = match logbook.open(&path(tenant, &shown.asking(asked))).await {
            Ok(answer) if answer.status().is_success() => {
                if !was {
                    notes(answer.headers());
                }
                (was, lost, pause) = (true, false, PAUSE.0);
                read(answer.into_body(), &mut shown, named).await?;
                "the answer ended".into()
            }
            Ok(answer) => {
                let status = answer.status();
                let body = Limited::new(answer.into_body(), 1 << 16).collect().await;
                let text = body.map(|body| body.to_bytes()).unwrap_or_default();
                let problem = format!(
                    "{} ({})",
                    clean(&String::from_utf8_lossy(&text)),
                    status.as_u16()
                );
                // Asking again does not help against a refusal.
                if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
                    return Err(problem);
                }
                problem
            }
            Err(problem) => problem,
        };
        // The first try has to work: an address that is wrong would else be tried for ever.
        if !was {
            return Err(problem);
        }
        if !lost {
            eprintln!("note: {problem}; connecting again");
            lost = true;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(PAUSE.1);
    }
}

/// Prints the lines of an answer as they come, until it ends or nothing more is heard.
async fn read(mut body: Incoming, shown: &mut Shown, named: bool) -> Result<(), String> {
    let mut unfinished = Vec::new();
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(SILENCE, body.frame()).await {
        let Some(data) = frame.data_ref() else {
            continue;
        };
        unfinished.extend_from_slice(data);
        while let Some(end) = unfinished.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = unfinished.drain(..=end).collect();
            shown.print(&String::from_utf8_lossy(&line[..end]), named)?;
        }
        // No line of logbook is near this long.
        if unfinished.len() > 1 << 20 {
            break;
        }
    }
    Ok(())
}

/// A function chooses its text, so nothing in it may steer the terminal or look like another line.
fn clean(text: &str) -> String {
    let mut clean = String::new();
    for c in text.chars() {
        // Besides control characters, those that end a line or change the direction of text.
        let steers = matches!(
            c,
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
        ) || matches!(c, '\u{2066}'..='\u{2069}');
        if (c.is_control() && c != '\t') || steers {
            clean.extend(c.escape_unicode());
        } else {
            clean.push(c);
        }
    }
    clean
}
