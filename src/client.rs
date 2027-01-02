//! What `yard` does: it asks a running signalbox.

use std::path::Path;
use std::time::{Duration, Instant};

use http::{Method, StatusCode};
use serde_json::{Map, Value};
use telegraph::client::{account, Answer, Api};
use telegraph::tenant::check_name;

use crate::logs;
use crate::push::Goodshed;

/// How long to wait until components have done what they are told.
const PATIENCE: Duration = Duration::from_secs(60);
const BETWEEN: Duration = Duration::from_millis(200);

/// One thing of a file, or of the command line.
#[derive(Debug, PartialEq)]
pub struct Document {
    /// Such as `function`, as in paths and names.
    pub kind: &'static str,
    /// Empty for a host, which is the installation's.
    pub tenant: String,
    pub name: String,
    pub spec: Value,
}

/// What can be declared, in the order in which one needs the other, each as in a file and in paths.
pub const KINDS: [(&str, &str); 5] = [
    ("Function", "function"),
    ("Host", "host"),
    ("Subscription", "subscription"),
    ("Route", "route"),
    ("Api", "api"),
];

/// Reads YAML documents.
pub fn documents(text: &str) -> Result<Vec<Document>, String> {
    let mut all = Vec::new();
    for read in telegraph::config::documents(text)? {
        let at = read.line;
        all.push(document(read.fields).map_err(|p| format!("the document at line {at}: {p}"))?);
    }
    Ok(all)
}

fn document(mut fields: Map<String, Value>) -> Result<Document, String> {
    let mut text = |field: &str| match fields.remove(field) {
        None => Err(format!("it has no `{field}`")),
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(format!("`{field}` is not text")),
    };
    let written = text("kind")?;
    let kind = KINDS.iter().find(|(known, _)| *known == written);
    let (_, kind) = *kind.ok_or_else(|| format!("there is no kind `{written}`"))?;
    let (mut tenant, name) = (text("tenant")?, text("name")?);
    if kind == "host" {
        fields.insert("tenant".into(), std::mem::take(&mut tenant).into());
    }
    Ok(Document {
        kind,
        tenant,
        name,
        spec: Value::Object(fields),
    })
}

/// A signalbox, a goodshed and a logbook, and who asks them.
pub struct Client {
    signalbox: Api,
    logbook: Api,
    goodshed: Goodshed,
}

impl Client {
    /// `env` looks up environment variables.
    pub fn new(env: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let url = env("SIGNALBOX_URL").unwrap_or_else(|| "http://localhost:8050".into());
        let goodshed = env("GOODSHED_URL").unwrap_or_else(|| "http://localhost:8070".into());
        let logbook = env("LOGBOOK_URL").unwrap_or_else(|| "http://localhost:8030".into());
        let caller = account(env)?;
        Ok(Self {
            goodshed: Goodshed::new(&goodshed, caller.clone())?,
            signalbox: Api::new(&url, "signalbox", caller.clone())?,
            logbook: Api::new(&logbook, "logbook", caller)?,
        })
    }

    /// Asks about one thing. Nothing if there is none.
    async fn ask(&self, method: Method, one: &Document) -> Result<Option<Value>, String> {
        let path = path(one.kind, &one.tenant, &one.name);
        let body = match method {
            Method::PUT => one.spec.to_string(),
            _ => String::new(),
        };
        let Answer { status, text, .. } = self.signalbox.send(method, &path, &body).await?;
        match status {
            StatusCode::NOT_FOUND => Ok(None),
            status if status.is_success() => read(&text).map(Some),
            _ => Err(format!("{}: {text} ({})", shown(one), status.as_u16())),
        }
    }

    /// Declares everything in `documents`, stopping at the first that signalbox refuses, and waits for
    /// what becomes of it. Says whether all is live. Code that is a file or a tag goes to goodshed or is
    /// looked up there first, so that nothing is declared if that fails. A file is found from `folder`.
    pub async fn apply(&self, mut documents: Vec<Document>, folder: &Path) -> Result<bool, String> {
        for one in &mut documents {
            document_of(one, folder).map_err(|problem| format!("{}: {problem}", shown(one)))?;
            let known = self.code(one, folder).await;
            known.map_err(|problem| format!("{}: {problem}", shown(one)))?;
        }
        let documents = &documents;
        // One can need another, wherever in the file it is.
        for (_, kind) in KINDS {
            for one in documents.iter().filter(|one| one.kind == kind) {
                self.ask(Method::PUT, one).await?;
            }
        }
        let end = Instant::now() + PATIENCE;
        let mut is_well = true;
        for one in documents {
            let (state, line) = loop {
                let now = self.ask(Method::GET, one).await?;
                let (state, line) = match &now {
                    Some(now) => state(now),
                    None => ("deleted", "deleted by someone else".into()),
                };
                if state != "pending" || Instant::now() > end {
                    break (state.to_string(), line);
                }
                tokio::time::sleep(BETWEEN).await;
            };
            println!("{:<32}{line}", shown(one));
            is_well &= state == "live";
        }
        Ok(is_well)
    }

    /// Makes `code` a digest, as signalbox wants it.
    async fn code(&self, one: &mut Document, folder: &Path) -> Result<(), String> {
        let Some(code) = one.spec["code"].as_str().filter(|_| one.kind == "function") else {
            return Ok(());
        };
        let code = code.to_string();
        if code.contains('@') {
            return Ok(());
        }
        // Both go into a path at goodshed.
        let repository = |name: &str| -> Result<String, String> {
            check_name(&one.tenant)?;
            check_name(name)?;
            Ok(format!("{}/{name}", one.tenant))
        };
        let is_file = code.starts_with(['.', '/']) || code.ends_with(".wasm");
        let known = if is_file {
            if one.spec["runtime"] == "container" {
                return Err(format!(
                    "{code}: push the image with `docker push`, and write its name and tag, \
                     such as {}:v1",
                    one.name
                ));
            }
            let path = folder.join(&code);
            let bytes =
                std::fs::read(&path).map_err(|problem| format!("{}: {problem}", path.display()))?;
            let digest = self.goodshed.push(&repository(&one.name)?, bytes).await?;
            format!("{}@{digest}", one.name)
        } else {
            let is_tag = |tag: &str| {
                let allowed = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
                !tag.is_empty() && !tag.starts_with(['.', '-']) && tag.bytes().all(allowed)
            };
            match code.split_once(':') {
                Some((name, tag)) if !name.contains('/') && is_tag(tag) => {
                    let digest = self.goodshed.resolve(&repository(name)?, tag).await?;
                    format!("{name}@{digest}")
                }
                // signalbox says what is wrong with it.
                _ => return Ok(()),
            }
        };
        one.spec["code"] = known.into();
        Ok(())
    }

    /// Deletes a thing and waits until it is gone. Says whether it is.
    pub async fn delete(&self, one: &Document) -> Result<bool, String> {
        let mut now = self.ask(Method::DELETE, one).await?;
        let end = Instant::now() + PATIENCE;
        while let Some(there) = &now {
            if Instant::now() > end {
                println!("{:<32}{}", shown(one), state(there).1);
                return Ok(false);
            }
            tokio::time::sleep(BETWEEN).await;
            now = self.ask(Method::GET, one).await?;
        }
        println!("{:<32}deleted", shown(one));
        Ok(true)
    }

    /// Prints how each component is. Says whether all are ready.
    pub async fn status(&self) -> Result<bool, String> {
        let answer = self.signalbox.send(Method::GET, "/v1/component", "");
        let Answer { status, text, .. } = answer.await?;
        if !status.is_success() {
            return Err(format!("{text} ({})", status.as_u16()));
        }
        let all = read(&text)?;
        println!("{}", row(["component", "health", "for", "version", ""]));
        let mut is_well = true;
        for one in all.as_array().into_iter().flatten() {
            let name = one["name"].as_str().unwrap_or_default();
            let health = &one["status"]["health"];
            // A signalbox from before it showed any.
            let state = health["state"].as_str().unwrap_or("unknown");
            let version = health["version"].as_str().unwrap_or("-");
            let seconds = health["for_seconds"].as_u64().map_or("-".into(), span);
            let reason = health["reason"].as_str().unwrap_or_default();
            let name = name.rsplit('/').next().unwrap_or_default();
            println!("{}", row([name, state, &seconds, version, reason]));
            is_well &= state == "ready";
        }
        Ok(is_well)
    }

    /// Prints what a tenant used over the last `days`.
    pub async fn usage(&self, tenant: &str, days: u32) -> Result<bool, String> {
        let path = format!("/v1/tenants/{tenant}/usage?days={days}");
        let Answer { status, text, .. } = self.signalbox.send(Method::GET, &path, "").await?;
        if !status.is_success() {
            return Err(format!("{text} ({})", status.as_u16()));
        }
        let all = read(&text)?;
        let mut all: Vec<&Value> = all.as_array().into_iter().flatten().collect();
        if all.is_empty() {
            println!("nothing was used in the last {days} days");
        }
        // What is the tenant's as a whole comes last.
        all.sort_by_key(|one| one["resource"] == "");
        for one in all {
            let resource = one["resource"].as_str().unwrap_or_default();
            let number = |measure: &str| one["used"][measure].as_u64().unwrap_or(0);
            let counted = |measure: &str, word: &str| format!("{} {word}", number(measure));
            let (name, said) = match resource.split_once('/') {
                Some(("function", _)) => {
                    let ran = match number("run_ms") {
                        ms @ 0..1000 => format!("{ms} ms"),
                        ms => span(ms / 1000),
                    };
                    let calls = [
                        counted("calls", "calls"),
                        counted("failed", "failed"),
                        counted("throttled", "throttled"),
                        format!("{ran} of run time"),
                    ];
                    (resource, calls.join(", "))
                }
                Some(("subscription", _)) => {
                    let deliveries = [
                        counted("delivered", "delivered"),
                        counted("failed_attempts", "failed attempts"),
                        counted("dead_lettered", "dead-lettered"),
                    ];
                    (resource, deliveries.join(", "))
                }
                _ => ("events received", number("received").to_string()),
            };
            println!("{name:<26}{said}");
        }
        Ok(true)
    }

    /// Prints the lines of a tenant that `asked` picks, as parameters of logbook's address.
    pub async fn logs(&self, tenant: Option<&str>, asked: &[(&str, &str)]) -> Result<bool, String> {
        let path = logs::path(tenant, asked);
        let answer = self.logbook.send(Method::GET, &path, "").await?;
        let status = answer.status;
        if !status.is_success() {
            return Err(format!("{} ({})", answer.text, status.as_u16()));
        }
        let lines = answer.text.lines().map(read);
        let lines = lines.collect::<Result<Vec<_>, _>>()?;
        print!("{}", logs::shown(&lines, logs::named(asked)));
        logs::notes(&answer.headers);
        Ok(true)
    }

    /// Removes the lines of a tenant that `asked` picks, and says how many there were.
    pub async fn delete_logs(&self, tenant: &str, asked: &[(&str, &str)]) -> Result<bool, String> {
        let path = logs::deletion_path(tenant, asked);
        let answer = self.logbook.send(Method::POST, &path, "").await?;
        let status = answer.status;
        if !status.is_success() {
            return Err(format!("{} ({})", answer.text, status.as_u16()));
        }
        match read(&answer.text)?["deleted"].as_u64() {
            Some(1) => println!("deleted 1 line"),
            Some(count) => println!("deleted {count} lines"),
            None => return Err("logbook does not say how many lines it deleted".into()),
        }
        Ok(true)
    }

    /// Like [`logs`](Self::logs), and goes on with the lines that come.
    pub async fn follow(
        &self,
        tenant: Option<&str>,
        asked: &[(&str, &str)],
    ) -> Result<bool, String> {
        logs::follow(&self.logbook, tenant, asked).await
    }

    /// Prints one thing in full.
    pub async fn show(&self, one: &Document) -> Result<(), String> {
        let now = self.ask(Method::GET, one).await?;
        let now = now.ok_or_else(|| format!("{}: there is no such thing", shown(one)))?;
        println!("{now:#}");
        Ok(())
    }

    /// Prints a line for each thing of one kind in a tenant.
    pub async fn list(&self, kind: &str, tenant: &str) -> Result<(), String> {
        let mut next = Some(things(kind, tenant));
        while let Some(path) = next {
            let Answer {
                status,
                text,
                next: more,
                ..
            } = self.signalbox.send(Method::GET, &path, "").await?;
            if !status.is_success() {
                return Err(format!("{text} ({})", status.as_u16()));
            }
            for one in read(&text)?.as_array().into_iter().flatten() {
                let name = one["name"].as_str().unwrap_or_default();
                let name = name.rsplit(':').next().unwrap_or_default();
                println!("{name:<32}{}", state(one).1);
            }
            next = more;
        }
        Ok(())
    }
}

/// Puts the document of an API in the place of its file's name, which means nothing elsewhere.
fn document_of(one: &mut Document, folder: &Path) -> Result<(), String> {
    let Some(file) = one.spec["spec"].as_str().filter(|_| one.kind == "api") else {
        return Ok(());
    };
    let path = folder.join(file);
    let text = std::fs::read_to_string(&path);
    one.spec["spec"] = text
        .map_err(|problem| format!("spec: {}: {problem}", path.display()))?
        .into();
    Ok(())
}

fn row([name, health, span, version, reason]: [&str; 5]) -> String {
    let row = format!("{name:<16}{health:<12}{span:<9}{version:<10}{reason}");
    row.trim_end().into()
}

/// A length of time in its largest whole unit.
fn span(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        3600..86400 => format!("{} h", seconds / 3600),
        _ => format!("{} d", seconds / 86400),
    }
}

fn path(kind: &str, tenant: &str, name: &str) -> String {
    format!("{}/{name}", things(kind, tenant))
}

fn things(kind: &str, tenant: &str) -> String {
    match kind {
        "host" => "/v1/host".into(),
        _ => format!("/v1/tenants/{tenant}/{kind}"),
    }
}

fn shown(one: &Document) -> String {
    format!("{}/{}", one.kind, one.name)
}

fn read(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|problem| format!("the answer is not JSON: {problem}"))
}

/// The state of a thing, and a line that says why.
fn state(thing: &Value) -> (&str, String) {
    let status = &thing["status"];
    let state = status["state"].as_str().unwrap_or("unknown");
    let line = match (status["reason"].as_str(), status["last"].as_str()) {
        (Some(why), Some(last)) => format!("{state}: {why}; it was {last}"),
        (Some(why), None) => format!("{state}: {why}"),
        _ => state.into(),
    };
    (state, line)
}
