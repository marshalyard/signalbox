//! What a subscription is declared as, and what pointsman is told of it: a destination together with what
//! it matches.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use telegraph::config::{duration, size};
use telegraph::tenant::check_name;

/// The fields that a person writes. What is left out gets pointsman's default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    #[serde(rename = "match")]
    matches: Matches,
    /// The function, of the same tenant, that gets what matches.
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    concurrency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry: Option<Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dead_letter_max_size: Option<String>,
}

/// One set of attributes, or several: an event that fits any of them is delivered once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Matches {
    One(BTreeMap<String, String>),
    Several(Vec<BTreeMap<String, String>>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backoff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_backoff: Option<String>,
}

impl Subscription {
    /// Reads and checks what someone sent. pointsman has the last word, and may still refuse it.
    pub fn read(fields: &[u8]) -> Result<Self, String> {
        let subscription: Self = serde_json::from_slice(fields).map_err(|p| p.to_string())?;
        subscription.check()?;
        Ok(subscription)
    }

    fn check(&self) -> Result<(), String> {
        check_name(&self.to).map_err(|problem| format!("to: {problem}"))?;
        let all = match &self.matches {
            Matches::One(one) => std::slice::from_ref(one),
            Matches::Several(several) => several,
        };
        if all.is_empty() {
            return Err("match: lists nothing".into());
        }
        for (name, pattern) in all.iter().flatten() {
            let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
            if name.is_empty() || name == "data" || !name.bytes().all(allowed) {
                return Err(format!("match: `{name}` is not a CloudEvents attribute"));
            }
            // pointsman fills nothing in.
            if pattern.contains("${") {
                return Err("match: `${…}` cannot be used here".into());
            }
        }
        let retry = self.retry.as_ref();
        for (field, text) in [
            ("timeout", self.timeout.as_ref()),
            ("retry.backoff", retry.and_then(|r| r.backoff.as_ref())),
            (
                "retry.max_backoff",
                retry.and_then(|r| r.max_backoff.as_ref()),
            ),
        ] {
            let Some(text) = text else { continue };
            let long = duration(text).map_err(|problem| format!("{field}: {problem}"))?;
            if long.is_zero() {
                return Err(format!("{field}: must be longer than zero"));
            }
        }
        if let Some(text) = &self.dead_letter_max_size {
            size(text).map_err(|problem| format!("dead_letter_max_size: {problem}"))?;
        }
        for (field, number) in [
            ("concurrency", self.concurrency),
            ("retry.max_attempts", retry.and_then(|r| r.max_attempts)),
        ] {
            if number == Some(0) {
                return Err(format!("{field}: must be at least 1"));
            }
        }
        Ok(())
    }

    /// What pointsman is told, when the function is at `url`.
    pub fn item(&self, url: &str) -> Value {
        let mut item = json!(self);
        if let Some(fields) = item.as_object_mut() {
            fields.remove("to");
            fields.insert("url".into(), url.into());
            fields.insert("sign_for".into(), "roundhouse".into());
        }
        item
    }
}
