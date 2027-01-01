//! What a route and a host are declared as. gatehouse gets both as they are.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use telegraph::tenant::check_name;

/// The fields that a person writes. gatehouse says what is wrong in those that only it uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub host: String,
    path: String,
    /// A function of the same tenant.
    to: String,
    access: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    methods: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    concurrency: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_from: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rate: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cors: Option<Value>,
}

/// Who may call, as far as it matters to whether someone may declare it.
enum Access<'a> {
    Stationmaster,
    /// Policies have no say in who calls.
    Open,
    Authorizer(&'a str),
}

fn access(value: &Value) -> Result<Access<'_>, String> {
    let choices = "`public`, `function`, `stationmaster` or `{ authorizer: { function: … } }`";
    let wrong = || format!("access: write {choices}");
    if let Some(word) = value.as_str() {
        return match word {
            "stationmaster" => Ok(Access::Stationmaster),
            "public" | "function" => Ok(Access::Open),
            _ => Err(wrong()),
        };
    }
    let map = value.as_object().filter(|map| map.len() == 1);
    let authorizer = map.and_then(|map| map.get("authorizer")?.as_object());
    let authorizer = authorizer.ok_or_else(wrong)?;
    let known = ["function", "identity", "keep", "timeout"];
    if let Some(other) = authorizer.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(format!("access.authorizer: `{other}` is not known"));
    }
    let function = authorizer.get("function").and_then(Value::as_str);
    let function = function.ok_or_else(wrong)?;
    check_name(function).map_err(|problem| format!("access.authorizer.function: {problem}"))?;
    Ok(Access::Authorizer(function))
}

impl Route {
    /// Reads and checks what someone sent. gatehouse has the last word, and may still refuse it.
    pub fn read(fields: &[u8]) -> Result<Self, String> {
        let route: Self = serde_json::from_slice(fields).map_err(|problem| problem.to_string())?;
        check_name(&route.to).map_err(|problem| format!("to: {problem}"))?;
        access(&route.access)?;
        Ok(route)
    }

    /// The functions that it has called.
    pub fn functions(&self) -> Vec<&str> {
        let mut all = vec![self.to.as_str()];
        if let Ok(Access::Authorizer(function)) = access(&self.access) {
            all.push(function);
        }
        all
    }

    /// Whether others than those whom policies allow can reach its function.
    pub fn is_open(&self) -> bool {
        !matches!(access(&self.access), Ok(Access::Stationmaster))
    }

    pub fn is_on(&self, host: &str) -> bool {
        self.host.eq_ignore_ascii_case(host)
    }
}

/// A name that an operator gives to a tenant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub tenant: String,
}

impl Host {
    /// Reads what someone sent about the host called `name`.
    pub fn read(name: &str, fields: &[u8]) -> Result<Self, String> {
        let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        let label = |label: &str| !label.is_empty() && label.bytes().all(allowed);
        if name.len() > 253 || !name.split('.').all(label) {
            return Err("a host is written in lowercase, as in shop.example".into());
        }
        let host: Self = serde_json::from_slice(fields).map_err(|problem| problem.to_string())?;
        check_name(&host.tenant).map_err(|problem| format!("tenant: {problem}"))?;
        Ok(host)
    }
}
