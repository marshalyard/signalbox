//! What a route, an API and a host are declared as. gatehouse gets a route and a host as they are, and of an API
//! what was read in its document.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use telegraph::openapi::{operations, parse, LARGEST};
use telegraph::tenant::check_name;

/// The fields that a person writes. gatehouse says what is wrong in those that only it uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub host: String,
    path: String,
    /// A function of the same tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    /// In place of `to`: pointsman gets each request as such an event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<Value>,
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
        match (&route.to, &route.event) {
            (Some(to), None) => check_name(to).map_err(|problem| format!("to: {problem}"))?,
            (None, Some(_)) => {
                let kind = route.sends().filter(|kind| !kind.is_empty());
                kind.ok_or("event.type: has to say the type of the event")?;
            }
            _ => return Err("needs either `to` or `event`".into()),
        }
        access(&route.access)?;
        Ok(route)
    }

    /// The functions that it has called.
    pub fn functions(&self) -> Vec<&str> {
        let mut all: Vec<&str> = self.to.iter().map(String::as_str).collect();
        if let Ok(Access::Authorizer(function)) = access(&self.access) {
            all.push(function);
        }
        all
    }

    /// The type of the events that it sends, if it does.
    pub fn sends(&self) -> Option<&str> {
        self.event.as_ref()?.get("type")?.as_str()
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

/// Many routes, from an OpenAPI document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Api {
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<Value>,
    /// The document itself, as it was written.
    spec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publish: Option<Value>,
    #[serde(skip)]
    read: Read,
}

/// What matters here of a document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Read {
    functions: BTreeSet<String>,
    is_open: bool,
    /// The document as JSON, for gatehouse.
    json: String,
}

impl Read {
    fn new(text: &str) -> Result<Self, String> {
        let document = parse(text)?;
        let json = document.to_string();
        if json.len() > LARGEST {
            return Err("is larger than 512 KiB as JSON".into());
        }
        // gatehouse must find in it what was found here.
        if parse(&json).as_ref() != Ok(&document) {
            return Err("has a control character, which cannot be passed on".into());
        }
        let (mut functions, mut is_open) = (BTreeSet::new(), false);
        for operation in operations(&document) {
            let at = |problem: String| {
                let (path, method) = (operation.path, operation.method);
                format!("paths.{path}.{method}.x-marshalyard.{problem}")
            };
            let says = &operation.extension;
            let function = says.get("function").and_then(Value::as_str);
            let function = function.ok_or_else(|| at("function: has to name one".into()))?;
            check_name(function).map_err(|problem| at(format!("function: {problem}")))?;
            functions.insert(function.to_string());
            match access(says.get("access").unwrap_or(&Value::Null)).map_err(at)? {
                Access::Stationmaster => {}
                Access::Open => is_open = true,
                Access::Authorizer(function) => {
                    is_open = true;
                    functions.insert(function.to_string());
                }
            }
        }
        Ok(Self {
            functions,
            is_open,
            json,
        })
    }
}

impl Api {
    /// Reads and checks what someone sent. gatehouse has the last word, and may still refuse it.
    pub fn read(fields: &[u8]) -> Result<Self, String> {
        let mut api: Self =
            serde_json::from_slice(fields).map_err(|problem| problem.to_string())?;
        api.read = Read::new(&api.spec).map_err(|problem| format!("spec: {problem}"))?;
        Ok(api)
    }

    /// One that was stored. A later version may not read its document any more, and then leaves it to
    /// gatehouse.
    pub fn stored(fields: Value) -> serde_json::Result<Self> {
        let mut api: Self = serde_json::from_value(fields)?;
        api.read = Read::new(&api.spec).unwrap_or_else(|_| Read {
            json: api.spec.clone(),
            is_open: true,
            functions: BTreeSet::new(),
        });
        Ok(api)
    }

    /// The functions that it has called.
    pub fn functions(&self) -> Vec<&str> {
        self.read.functions.iter().map(String::as_str).collect()
    }

    /// Whether others than those whom policies allow can reach something of it. Its document counts.
    pub fn is_open(&self) -> bool {
        self.read.is_open || self.publish.is_some()
    }

    pub fn is_on(&self, host: &str) -> bool {
        self.host.eq_ignore_ascii_case(host)
    }

    /// What gatehouse is told.
    pub fn item(&self) -> Value {
        let mut item = json!(self);
        item["spec"] = self.read.json.as_str().into();
        item
    }

    /// Without the document, for where many are shown.
    pub fn brief(&self) -> Value {
        let mut brief = json!(self);
        brief["spec"] = format!("({} bytes)", self.spec.len()).into();
        brief
    }
}

/// The functions that what gatehouse holds of an API or a route has called.
pub fn held(item: &Value) -> Vec<String> {
    let functions = match item.get("spec").is_some() {
        true => Api::stored(item.clone()).map(|api| api.read.functions.into_iter().collect()),
        false => serde_json::from_value(item.clone()).map(|route: Route| {
            let functions = route.functions().into_iter();
            functions.map(String::from).collect()
        }),
    };
    functions.unwrap_or_default()
}
