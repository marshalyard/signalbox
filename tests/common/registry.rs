//! Stands in for goodshed: enough of the OCI distribution API to push and to look up a tag.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::LOCATION;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use tokio::net::TcpListener;

/// The digest of these bytes, as a registry names them.
pub fn digest(bytes: &[u8]) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

#[derive(Clone, Default)]
pub struct Registry(Arc<Mutex<Stored>>);

#[derive(Default)]
pub struct Stored {
    /// By `<repository>/<digest>`.
    pub files: BTreeMap<String, Vec<u8>>,
    /// By `<repository>/<digest or tag>`.
    pub images: BTreeMap<String, Vec<u8>>,
    pub uploads: usize,
    /// Refuse everything, as to someone without permission.
    pub refuses: bool,
}

impl Registry {
    /// Listens on a port of its own, and gives its address.
    pub async fn start(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let registry = self.clone();
        tokio::spawn(telegraph::server::serve(
            listener,
            16,
            std::future::pending(),
            move |request| {
                let registry = registry.clone();
                async move { registry.answer(request).await }
            },
        ));
        url
    }

    pub fn stored(&self) -> std::sync::MutexGuard<'_, Stored> {
        self.0.lock().unwrap()
    }

    async fn answer(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let (head, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let reply = |status: StatusCode, text: &str| {
            let mut answer = Response::new(Full::new(Bytes::from(text.to_string())));
            *answer.status_mut() = status;
            answer
        };
        if !head.headers.contains_key("marshalyard-token") {
            return reply(StatusCode::UNAUTHORIZED, "no token");
        }
        let mut stored = self.stored();
        if stored.refuses {
            return reply(StatusCode::FORBIDDEN, "you may not push here");
        }
        let path = head.uri.path().strip_prefix("/v2/").unwrap();
        if let Some(repository) = path.strip_suffix("/blobs/uploads/") {
            let mut answer = reply(StatusCode::ACCEPTED, "");
            let next = format!("/v2/{repository}/blobs/uploads/1?state=a");
            answer.headers_mut().insert(LOCATION, next.parse().unwrap());
            return answer;
        }
        if let Some((repository, _)) = path.split_once("/blobs/uploads/") {
            let query = head.uri.query().unwrap();
            let named = query.split('&').find_map(|q| q.strip_prefix("digest="));
            if named != Some(digest(&body).as_str()) {
                return reply(StatusCode::BAD_REQUEST, "not the digest of the file");
            }
            let at = format!("{repository}/{}", digest(&body));
            stored.files.insert(at, body.to_vec());
            stored.uploads += 1;
            return reply(StatusCode::CREATED, "");
        }
        if let Some((repository, file)) = path.split_once("/blobs/") {
            let there = stored.files.contains_key(&format!("{repository}/{file}"));
            let status = if there {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            return reply(status, "");
        }
        let (repository, reference) = path.split_once("/manifests/").unwrap();
        let at = format!("{repository}/{reference}");
        if head.method == Method::PUT {
            stored.images.insert(at, body.to_vec());
            return reply(StatusCode::CREATED, "");
        }
        match stored.images.get(&at) {
            Some(image) => {
                let mut answer = reply(StatusCode::OK, "");
                let named = digest(image).parse().unwrap();
                answer.headers_mut().insert("docker-content-digest", named);
                answer
            }
            None => reply(StatusCode::NOT_FOUND, "there is no such image"),
        }
    }
}
