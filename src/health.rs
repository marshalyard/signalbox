//! How each component is: what it says itself, or what its `/readyz` answers.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use serde_json::{json, Value};
use telegraph::client::{self, Http};
use telegraph::connection::Seen;

/// For an asked component to answer.
const ANSWER: Duration = Duration::from_secs(5);
/// Of a reason or a version, in characters.
const TEXT: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Ready,
    NotReady,
    Unknown,
}

/// How one component is at the moment.
#[derive(Clone)]
pub struct Found {
    how: How,
    reason: String,
    version: String,
}

fn found(how: How, reason: &str, version: &str) -> Found {
    // It is printed for people, and comes from another program.
    let line = |text: &str| {
        let plain = |c: char| if c.is_control() { ' ' } else { c };
        text.trim().chars().take(TEXT).map(plain).collect()
    };
    Found {
        how,
        reason: line(reason),
        version: line(version),
    }
}

fn unknown(reason: &str, version: &str) -> Found {
    found(How::Unknown, reason, version)
}

/// What one that connects has said, if it can still be heard. `own` is its name.
pub fn said(own: &str, seen: &Seen) -> Found {
    let health = seen.health.as_ref();
    let version = health.map_or("", |health| health.version.as_str());
    if seen.mismatch.is_some() {
        let why =
            format!("{own} holds the state of another signalbox, and waits until that is accepted");
        return unknown(&why, version);
    }
    match health {
        // Only the connection is known to be lost.
        _ if !seen.connected => unknown("is not connected", version),
        None => unknown("does not say how it is", version),
        Some(health) if health.ready => found(How::Ready, "", version),
        Some(health) => found(How::NotReady, &health.reason, version),
    }
}

/// Those that are asked, and since when each component is as it is.
pub struct Watch {
    client: Http,
    asked: Vec<(&'static str, Uri)>,
    last: Mutex<BTreeMap<&'static str, (Found, Instant)>>,
}

impl Watch {
    /// `asked` names components and where each is.
    pub fn new(asked: &[(&'static str, &str)]) -> Result<Self, String> {
        let mut all = Vec::new();
        for (own, at) in asked {
            let at = format!("{}/readyz", at.trim_end_matches('/'));
            let at: Uri = at.parse().map_err(|problem| format!("{at}: {problem}"))?;
            all.push((*own, at));
        }
        let needs_tls = all.iter().any(|(_, at)| at.scheme_str() == Some("https"));
        let (client, _) = client::http(needs_tls).map_err(|problem| problem.to_string())?;
        Ok(Self {
            client,
            asked: all,
            last: Mutex::default(),
        })
    }

    /// The names of those that are asked.
    pub fn asked(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.asked.iter().map(|(own, _)| *own)
    }

    /// Takes in how a component is now, and gives what is shown of it.
    pub fn note(&self, own: &'static str, now: Found) -> Value {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let since = last.get(own).filter(|(before, _)| before.how == now.how);
        let since = since.map_or_else(Instant::now, |(_, since)| *since);
        last.insert(own, (now.clone(), since));
        shown(&now, since)
    }

    /// What is shown of one that is asked.
    pub fn last(&self, own: &str) -> Value {
        let last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        match last.get(own) {
            Some((found, since)) => shown(found, *since),
            None => shown(&unknown("has not been asked yet", ""), Instant::now()),
        }
    }

    /// Asks all that are to be asked, at once.
    pub async fn ask(&self) {
        let mut all = tokio::task::JoinSet::new();
        for (own, at) in &self.asked {
            let (own, at, client) = (*own, at.clone(), self.client.clone());
            all.spawn(async move {
                let answer = tokio::time::timeout(ANSWER, answer(client, at)).await;
                let found = answer.ok().flatten();
                (own, found.unwrap_or_else(|| unknown("does not answer", "")))
            });
        }
        while let Some(one) = all.join_next().await {
            if let Ok((own, found)) = one {
                self.note(own, found);
            }
        }
    }
}

/// What `/readyz` says. Nothing if there is no whole answer.
async fn answer(client: Http, at: Uri) -> Option<Found> {
    let mut request = Request::new(Full::new(Bytes::new()));
    *request.uri_mut() = at;
    let answer = client.request(request).await.ok()?;
    let status = answer.status();
    let body = Limited::new(answer.into_body(), 4096)
        .collect()
        .await
        .ok()?;
    let body = body.to_bytes();
    let text = String::from_utf8_lossy(&body);
    Some(match status {
        StatusCode::OK => found(How::Ready, "", ""),
        StatusCode::SERVICE_UNAVAILABLE => found(How::NotReady, &text, ""),
        other => unknown(&format!("answers {}", other.as_u16()), ""),
    })
}

fn shown(found: &Found, since: Instant) -> Value {
    let state = match found.how {
        How::Ready => "ready",
        How::NotReady => "not ready",
        How::Unknown => "unknown",
    };
    let mut shown = json!({"state": state, "for_seconds": since.elapsed().as_secs()});
    if !found.reason.is_empty() {
        shown["reason"] = found.reason.as_str().into();
    }
    if !found.version.is_empty() {
        shown["version"] = found.version.as_str().into();
    }
    shown
}
