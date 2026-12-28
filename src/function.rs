//! What a function is declared as, and what roundhouse is told of it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use telegraph::config::{duration, size};
use telegraph::tenant::check_name;

/// The most memory a WebAssembly function can address.
const MOST_MEMORY: u64 = 4 << 30;

/// The fields that a person writes. What is left out gets roundhouse's default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Function {
    runtime: Runtime,
    code: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allow_http: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    concurrency: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Runtime {
    Wasm,
}

impl Function {
    /// Reads and checks what someone sent. roundhouse has the last word, and may still refuse it.
    pub fn read(fields: &[u8]) -> Result<Self, String> {
        let function: Self = serde_json::from_slice(fields).map_err(|p| p.to_string())?;
        function.check()?;
        Ok(function)
    }

    fn check(&self) -> Result<(), String> {
        place(&self.code)?;
        for (name, value) in &self.env {
            let is_name = !name.is_empty() && !name.contains(['=', '\0']);
            if !is_name {
                return Err(format!("env: `{name}` is not a name for a variable"));
            }
            names_only(value).map_err(|problem| format!("env.{name}: {problem}"))?;
        }
        // roundhouse fills in `${NAME}` here too, and would show the value in what it refuses.
        if self.allow_http.iter().any(|address| address.contains("${")) {
            return Err("allow_http: `${…}` can only be used in env".into());
        }
        if let Some(text) = &self.timeout {
            let long = duration(text).map_err(|problem| format!("timeout: {problem}"))?;
            if long.is_zero() {
                return Err("timeout: must be longer than zero".into());
            }
        }
        if let Some(text) = &self.memory {
            let most = size(text).map_err(|problem| format!("memory: {problem}"))?;
            if most > MOST_MEMORY {
                return Err("memory: must be at most 4GiB".into());
            }
        }
        if self.concurrency == Some(0) {
            return Err("concurrency: must be at least 1".into());
        }
        Ok(())
    }

    /// The function as in roundhouse's own file, with the whole address of its code. A variable that
    /// `env` names gets the tenant in front, or a tenant could read what was meant for another, or for
    /// roundhouse itself.
    pub fn item(&self, registry: &str, tenant: &str) -> Value {
        let mut item = json!(self);
        if let Some(fields) = item.as_object_mut() {
            fields.remove("code");
            let own = !self.code.contains('/');
            let component = match own {
                true => format!("{registry}/{tenant}/{}", self.code),
                false => self.code.clone(),
            };
            fields.insert("component".into(), component.into());
            if !self.env.is_empty() {
                let from = format!("${{{}", prefix(tenant));
                let env = self.env.iter();
                let env = env.map(|(name, value)| (name, value.replace("${", &from)));
                fields.insert("env".into(), json!(env.collect::<BTreeMap<_, _>>()));
            }
        }
        item
    }
}

/// What the variables of a tenant start with where roundhouse runs: `TENANT_SHOP__` for `shop`.
fn prefix(tenant: &str) -> String {
    format!("TENANT_{}__", tenant.to_ascii_uppercase().replace('-', "_"))
}

/// Checks where the code is: `resize@sha256:…` of the tenant's own, or with a host in front.
fn place(code: &str) -> Result<(), String> {
    let wrong = || format!("code: `{code}` is not like resize@sha256:4b1d…, with 64 digits");
    let (place, digest) = code
        .split_once('@')
        .ok_or_else(|| format!("{}; a tag could mean other code tomorrow", wrong()))?;
    let digits = digest.strip_prefix("sha256:").ok_or_else(wrong)?;
    let is_digit = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if digits.len() != 64 || !digits.bytes().all(is_digit) {
        return Err(wrong());
    }
    let Some((host, path)) = place.split_once('/') else {
        return check_name(place).map_err(|problem| format!("code: {problem}"));
    };
    // `other/resize` looks like another tenant's, and is no address.
    let is_far = host == "localhost" || host.contains(['.', ':']);
    let part = |part: &str| {
        let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b);
        let ends = |c: char| c.is_ascii_alphanumeric();
        part.bytes().all(allowed) && part.starts_with(ends) && part.ends_with(ends)
    };
    if !is_far || !is_host(host) || !path.split('/').all(part) {
        let problem = "is neither a name of your own code nor an address with a host";
        return Err(format!("code: `{place}` {problem}"));
    }
    Ok(())
}

/// Whether this can be the address of a registry.
pub fn is_host(text: &str) -> bool {
    let (host, port) = text.rsplit_once(':').unwrap_or((text, "80"));
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-.".contains(&b);
    // `..` would lead elsewhere in a path.
    let ends = |c: char| c.is_ascii_alphanumeric();
    let is_whole = host.starts_with(ends) && host.ends_with(ends);
    is_whole && host.bytes().all(allowed) && port.parse::<u16>().is_ok()
}

/// A value may name a variable of roundhouse, as `${NAME}`. It may not name a file, as roundhouse would
/// read any of its own, its key included.
fn names_only(value: &str) -> Result<(), String> {
    for part in value.split("${").skip(1) {
        let name = part.split_once('}').map(|(name, _)| name);
        let is_name = |name: &str| {
            let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            // With `__` at its start or inside, a name could spell the prefix of another tenant.
            let is_own = !name.starts_with('_') && !name.contains("__");
            !name.is_empty() && is_own && name.bytes().all(allowed)
        };
        if !name.is_some_and(is_name) {
            let problem = "`${…}` can only hold the name of a variable, as in ${API_KEY}, \
                           without `__` and not starting with `_`";
            return Err(problem.into());
        }
    }
    Ok(())
}
