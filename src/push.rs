//! What `yard` asks of goodshed, through the [OCI distribution API] and with the caller's own token. So
//! signalbox never holds code, and needs no permission for it.
//!
//! [OCI distribution API]: https://github.com/opencontainers/distribution-spec/blob/main/spec.md

use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use serde_json::{json, Value};
use telegraph::client::{describe, http, Http};
use telegraph::guard::component;
use telegraph::identity::{Identity, Name};

const IMAGE: &str = "application/vnd.oci.image.manifest.v1+json";
const WASM: &str = "application/wasm";
/// What an image without a config holds in its place.
const EMPTY: &[u8] = b"{}";
const EMPTY_TYPE: &str = "application/vnd.oci.empty.v1+json";

const TIMEOUT: Duration = Duration::from_secs(30);
/// Code can be large, and the way to goodshed slow.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// The largest image that goodshed takes.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

pub struct Goodshed {
    url: String,
    identity: Identity,
    audience: Name,
    http: Http,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Goodshed {
    pub fn new(url: &str, identity: Identity) -> Result<Self, String> {
        let (http, _) = http(url.starts_with("https:")).map_err(|problem| problem.to_string())?;
        Ok(Self {
            url: url.trim_end_matches('/').into(),
            identity,
            audience: component("goodshed")?,
            http,
        })
    }

    /// Stores `code` as a WebAssembly image of `repository`, and gives the image's digest. The same code
    /// gives the same digest, and what is there is not sent again.
    pub async fn push(&self, repository: &str, code: Vec<u8>) -> Result<String, String> {
        let file = |media_type: &str, bytes: &[u8]| json!({"mediaType": media_type, "digest": digest(bytes), "size": bytes.len()});
        let image = json!({
            "schemaVersion": 2,
            "mediaType": IMAGE,
            "artifactType": WASM,
            "config": file(EMPTY_TYPE, EMPTY),
            "layers": [file(WASM, &code)],
        })
        .to_string();
        self.upload(repository, Bytes::from_static(EMPTY)).await?;
        self.upload(repository, code.into()).await?;
        // Without a tag. goodshed keeps it until someone deletes it.
        let digest = digest(image.as_bytes());
        let path = format!("/v2/{repository}/manifests/{digest}");
        let answer = self
            .send(
                Method::PUT,
                &path,
                (CONTENT_TYPE, IMAGE),
                image.into(),
                TIMEOUT,
            )
            .await?;
        expect(&answer, StatusCode::CREATED)?;
        Ok(digest)
    }

    /// The digest of the image that `tag` names now.
    pub async fn resolve(&self, repository: &str, tag: &str) -> Result<String, String> {
        let path = format!("/v2/{repository}/manifests/{tag}");
        let answer = self
            .send(Method::GET, &path, (ACCEPT, IMAGE), Bytes::new(), TIMEOUT)
            .await?;
        if answer.status == StatusCode::NOT_FOUND {
            let name = repository.rsplit('/').next().unwrap_or(repository);
            return Err(format!("goodshed: there is no `{name}:{tag}`"));
        }
        expect(&answer, StatusCode::OK)?;
        let digest = answer.headers.get("docker-content-digest");
        let digest = digest.and_then(|value| value.to_str().ok());
        digest
            .map(String::from)
            .ok_or_else(|| "goodshed: its answer has no digest".into())
    }

    async fn upload(&self, repository: &str, bytes: Bytes) -> Result<(), String> {
        let digest = digest(&bytes);
        let octets = (CONTENT_TYPE, "application/octet-stream");
        let path = format!("/v2/{repository}/blobs/{digest}");
        let answer = self
            .send(Method::HEAD, &path, octets.clone(), Bytes::new(), TIMEOUT)
            .await?;
        // A refusal of this has no words. The next request gets them.
        if answer.status == StatusCode::OK {
            return Ok(());
        }
        let path = format!("/v2/{repository}/blobs/uploads/");
        let answer = self
            .send(Method::POST, &path, octets.clone(), Bytes::new(), TIMEOUT)
            .await?;
        expect(&answer, StatusCode::ACCEPTED)?;
        let next = answer.headers.get(LOCATION);
        let next = next.and_then(|value| value.to_str().ok());
        // The token goes nowhere else.
        let next = next
            .map(|next| next.strip_prefix(&self.url).unwrap_or(next))
            .filter(|next| next.starts_with('/'))
            .ok_or("goodshed: its answer does not say where to send the file")?;
        let and = if next.contains('?') { '&' } else { '?' };
        let path = format!("{next}{and}digest={digest}");
        let answer = self
            .send(Method::PUT, &path, octets, bytes, UPLOAD_TIMEOUT)
            .await?;
        expect(&answer, StatusCode::CREATED)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        (name, value): (http::HeaderName, &'static str),
        body: Bytes,
        timeout: Duration,
    ) -> Result<Answer, String> {
        let uri = format!("{}{path}", self.url);
        let mut headers = self.identity.headers(&self.audience);
        headers.insert(name, http::HeaderValue::from_static(value));
        let mut request = Request::new(Full::new(body));
        *request.method_mut() = method;
        *request.uri_mut() = uri
            .parse()
            .map_err(|_| format!("{uri} is not an address"))?;
        *request.headers_mut() = headers;
        let answer = async {
            let answer = self.http.request(request).await.map_err(|p| describe(&p))?;
            let (head, body) = answer.into_parts();
            let body = Limited::new(body, MAX_ANSWER).collect().await;
            let body = body.map_err(|problem| problem.to_string())?.to_bytes();
            Ok(Answer {
                status: head.status,
                headers: head.headers,
                text: String::from_utf8_lossy(&body).into_owned(),
            })
        };
        let answer = tokio::time::timeout(timeout, answer).await;
        let answer = answer.unwrap_or_else(|_| Err("no answer in time".into()));
        answer.map_err(|problem: String| format!("goodshed at {}: {problem}", self.url))
    }
}

/// Fails with what goodshed says, unless it answered with `status`.
fn expect(answer: &Answer, status: StatusCode) -> Result<(), String> {
    if answer.status == status {
        return Ok(());
    }
    // The standard puts the text into a list of errors.
    let read = serde_json::from_str::<Value>(&answer.text).ok();
    let said = read.as_ref();
    let said = said.and_then(|read| read["errors"][0]["message"].as_str());
    let said = said.unwrap_or(answer.text.trim());
    Err(format!("goodshed: {said} ({})", answer.status.as_u16()))
}

fn digest(bytes: &[u8]) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}
