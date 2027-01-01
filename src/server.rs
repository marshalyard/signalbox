//! The HTTP API, as the [conventions](https://marshalyard.github.io/docs/architecture/api.html) say.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{ALLOW, ETAG, IF_MATCH, LINK};
use http::request::Parts;
use http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use serde_json::Value;
use telegraph::connection::{Stream, CONNECT, REPORT};
use telegraph::identity::Name;
use telegraph::server::{answer, operate, read, serve, with, Reply};
use telegraph::trace::{Context, Kind as SpanKind, Tracer};
use tokio::net::TcpListener;

use crate::metrics::Metrics;
use crate::state::{failed, Page, State};
use crate::store::DAYS;

/// Further connections wait to be accepted.
const MAX_CONNECTIONS: usize = 128;
const MAX_BODY: usize = 256 * 1024;
/// The document of an API is text in JSON, where it can be twice as long.
const MAX_API: usize = 1024 * 1024 + 64 * 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_DAYS: u32 = 7;

pub struct Server {
    listener: TcpListener,
    shared: Arc<Shared>,
}

struct Shared {
    state: Arc<State>,
    metrics: Metrics,
    tracer: Tracer,
}

/// What a path names.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    Things {
        kind: &'a str,
        tenant: &'a str,
    },
    Thing {
        kind: &'a str,
        tenant: &'a str,
        name: &'a str,
    },
    Changes {
        tenant: &'a str,
    },
    Usage {
        tenant: &'a str,
    },
    Components,
    Component {
        name: &'a str,
    },
    Accept {
        name: &'a str,
    },
}

impl Server {
    pub async fn bind(listen: SocketAddr, state: Arc<State>, tracer: Tracer) -> io::Result<Self> {
        let listener = TcpListener::bind(listen).await?;
        let shared = Arc::new(Shared {
            state,
            metrics: Metrics::default(),
            tracer,
        });
        Ok(Self { listener, shared })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts connections until `stop` completes, then returns once the requests already in
    /// progress have been answered.
    pub async fn run_until(self, stop: impl Future<Output = ()>) {
        let shared = self.shared;
        let listening = tokio::spawn(shared.state.clone().listen());
        let closing = shared.clone();
        let stop = async move {
            stop.await;
            closing.state.close();
        };
        serve(self.listener, MAX_CONNECTIONS, stop, move |request| {
            let shared = shared.clone();
            async move { respond(&shared, request).await }
        })
        .await;
        listening.abort();
    }
}

/// A whole answer, or the changes for a component, which never end.
type Answer = Response<Either<Full<Bytes>, Stream>>;

async fn respond(shared: &Arc<Shared>, request: Request<Incoming>) -> Answer {
    let metrics = || {
        let (now, spans) = (shared.state.counts(), shared.tracer.counts());
        shared.metrics.render(&now, &shared.state.guard, spans)
    };
    if let Some(answer) = operate(&request, || Ok(()), metrics) {
        return answer.map(Either::Left);
    }
    let parent = request.headers().get("traceparent");
    let parent = parent.and_then(|v| Context::parse(v.to_str().ok()?));
    let span = shared
        .tracer
        .start_span("request", SpanKind::Server, parent);
    let answer = match checked(shared, request).await {
        Ok(answer) => answer,
        Err(refusal) => refusal.map(Either::Left),
    };
    let status = answer.status();
    shared.metrics.answered(status.as_u16());
    if let Some(mut span) = span {
        span.number("http.response.status_code", status.as_u16().into());
        let problem = status.is_server_error();
        span.end(problem.then(|| format!("answered {status}")));
    }
    answer
}

async fn checked(shared: &Arc<Shared>, request: Request<Incoming>) -> Result<Answer, Reply> {
    let (mut head, body) = request.into_parts();
    // Before anything else, so that a stranger learns nothing of what there is.
    let caller = shared.state.guard.caller(&mut head.headers, true);
    let caller = caller?;
    let path = head.uri.path();
    if matches!(path, CONNECT | REPORT) {
        let problem = "only a component that is told what to run can connect";
        let feed = shared.state.feed(&caller);
        let feed = feed.ok_or_else(|| answer(StatusCode::FORBIDDEN, problem))?;
        if path == CONNECT {
            return Ok(feed.connect(head.uri.query()).map(Either::Right));
        }
        let body = read(body, MAX_REPORT, BODY_TIMEOUT).await?;
        return Ok(feed.report(&body).map(Either::Left));
    }
    let most = match target(path) {
        Some(Target::Thing { kind: "api", .. }) => MAX_API,
        _ => MAX_BODY,
    };
    let body = read(body, most, BODY_TIMEOUT).await?;
    let state = shared.state.clone();
    // Writing to the disk takes a while. It is not cut off if the caller leaves.
    let work = tokio::task::spawn_blocking(move || perform(&state, &caller, &head, &body));
    let done = work.await.unwrap_or_else(|problem| Err(failed(problem)))?;
    Ok(done.map(Either::Left))
}

/// A report names everything that is refused, each with a reason.
const MAX_REPORT: usize = 4 * 1024 * 1024;

fn perform(state: &State, caller: &Name, head: &Parts, body: &[u8]) -> Result<Reply, Reply> {
    let path = head.uri.path();
    let target = target(path);
    let target =
        target.ok_or_else(|| answer(StatusCode::NOT_FOUND, "there is nothing at this path"))?;
    let unchanged = |revision| unchanged(head, revision);
    Ok(match (&target, &head.method) {
        (Target::Things { kind, tenant }, &Method::GET) => {
            page(path, state.list(caller, kind, tenant, after(head)?)?)
        }
        (Target::Thing { kind, tenant, name }, &Method::GET) => {
            json(StatusCode::OK, &state.get(caller, kind, tenant, name)?)
        }
        (Target::Thing { kind, tenant, name }, &Method::PUT) => {
            match state.put(caller, kind, tenant, name, body, unchanged)? {
                (true, value) => json(StatusCode::CREATED, &value),
                (false, value) => json(StatusCode::OK, &value),
            }
        }
        (Target::Thing { kind, tenant, name }, &Method::DELETE) => {
            // Not finished: its component has to let go of it.
            let value = state.delete(caller, kind, tenant, name, unchanged)?;
            json(StatusCode::ACCEPTED, &value)
        }
        (Target::Changes { tenant }, &Method::GET) => {
            let after = match after(head)? {
                "" => 0,
                text => text
                    .parse::<u32>()
                    .map_err(|_| answer(StatusCode::BAD_REQUEST, "`after=` needs a revision"))?,
            };
            page(path, state.changes(caller, tenant, after.into())?)
        }
        (Target::Usage { tenant }, &Method::GET) => {
            json(StatusCode::OK, &state.usage(caller, tenant, days(head)?)?)
        }
        (Target::Components, &Method::GET) => json(StatusCode::OK, &state.components(caller)?),
        (Target::Component { name }, &Method::GET) => {
            json(StatusCode::OK, &state.component(caller, name)?)
        }
        (Target::Accept { name }, &Method::POST) => {
            json(StatusCode::OK, &state.accept(caller, name)?)
        }
        (target, _) => {
            let allow = match target {
                Target::Accept { .. } => "POST",
                Target::Thing { .. } => "GET, PUT, DELETE",
                _ => "GET",
            };
            let answer = answer(StatusCode::METHOD_NOT_ALLOWED, "not with this method");
            with(answer, ALLOW, allow)
        }
    })
}

fn target(path: &str) -> Option<Target<'_>> {
    let parts: Vec<&str> = path.strip_prefix("/v1/")?.split('/').collect();
    if parts.contains(&"") {
        return None;
    }
    Some(match parts[..] {
        // Of the installation, and given to tenants.
        [kind @ "host"] => Target::Things { kind, tenant: "" },
        [kind @ "host", name] => Target::Thing {
            kind,
            tenant: "",
            name,
        },
        ["tenants", tenant, kind @ ("function" | "subscription" | "route" | "api")] => {
            Target::Things { kind, tenant }
        }
        ["tenants", tenant, kind @ ("function" | "subscription" | "route" | "api"), name] => {
            Target::Thing { kind, tenant, name }
        }
        ["tenants", tenant, "changes"] => Target::Changes { tenant },
        ["tenants", tenant, "usage"] => Target::Usage { tenant },
        ["component"] => Target::Components,
        ["component", name] => Target::Component { name },
        ["component", name, "accept"] => Target::Accept { name },
        _ => return None,
    })
}

/// What follows `?after=`.
fn after(head: &Parts) -> Result<&str, Reply> {
    let Some(query) = head.uri.query() else {
        return Ok("");
    };
    let problem = "the query can only be `after=` and where to go on";
    let after = query
        .strip_prefix("after=")
        .filter(|after| !after.contains('&'));
    after.ok_or_else(|| answer(StatusCode::BAD_REQUEST, problem))
}

/// What follows `?days=`: over how many days, with today, usage is summed.
fn days(head: &Parts) -> Result<u32, Reply> {
    let Some(query) = head.uri.query() else {
        return Ok(DEFAULT_DAYS);
    };
    let days = query
        .strip_prefix("days=")
        .and_then(|days| days.parse().ok());
    let days = days.filter(|days| (1..=DAYS).contains(days));
    let problem = format!("the query can only be `days=`, from 1 to {DAYS}");
    days.ok_or_else(|| answer(StatusCode::BAD_REQUEST, &problem))
}

/// Refuses a change of what has changed since the caller has read it, if it says what it has read.
fn unchanged(head: &Parts, revision: Option<u64>) -> Result<(), Reply> {
    let Some(read) = head.headers.get(IF_MATCH) else {
        return Ok(());
    };
    if revision.is_some_and(|revision| read == "*" || *read == tag(revision)) {
        return Ok(());
    }
    let problem = "it has changed since, so read it again";
    Err(answer(StatusCode::PRECONDITION_FAILED, problem))
}

fn tag(revision: u64) -> String {
    format!("\"{revision}\"")
}

fn json(status: StatusCode, value: &Value) -> Reply {
    let answer = telegraph::server::json(status, value);
    match value["revision"].as_u64() {
        Some(revision) => with_text(answer, ETAG, &tag(revision)),
        None => answer,
    }
}

fn page(path: &str, (some, more): Page) -> Reply {
    let answer = json(StatusCode::OK, &some);
    match more {
        Some(last) => {
            let next = format!("<{path}?after={last}>; rel=\"next\"");
            with_text(answer, LINK, &next)
        }
        None => answer,
    }
}

fn with_text(mut answer: Reply, name: HeaderName, value: &str) -> Reply {
    // A path and a name have nothing that cannot be in a header.
    if let Ok(value) = HeaderValue::from_str(value) {
        answer.headers_mut().insert(name, value);
    }
    answer
}
