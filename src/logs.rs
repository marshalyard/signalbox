//! How `yard` asks logbook for lines, and shows them.

use std::fmt::Write;

use serde_json::Value;

/// The address of the lines of a tenant that `asked` picks.
pub fn path(tenant: &str, asked: &[(&str, &str)]) -> String {
    let mut path = format!("/v1/tenants/{}/lines", encoded(tenant));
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

/// Each line as the time, what it is about if `named`, the start of its call, and its text. The date
/// is shown too if the lines are of more than one day.
pub fn shown(lines: &[Value], named: bool) -> String {
    let field = |line: &Value, name: &str| clean(line[name].as_str().unwrap_or_default());
    let day = |line: &Value| field(line, "time").chars().take(10).collect::<String>();
    let dated = lines.first().map(day) != lines.last().map(day);
    let mut shown = String::new();
    for line in lines {
        let time = field(line, "time");
        // `2026-12-30T15:04:05.123Z`
        let time = time.strip_suffix('Z').unwrap_or(&time);
        let time = match time.split_once('T') {
            Some((date, clock)) if dated => format!("{date} {clock}"),
            Some((_, clock)) => clock.into(),
            None => time.into(),
        };
        shown += &time;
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
    }
    shown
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
