//! A running signalbox, with a stationmaster and a roundhouse that do what the test says.

#![allow(dead_code)]

pub mod registry;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, Method, Request};
use http_body_util::{BodyExt, Full};
use serde_json::{json, Value};
use telegraph::client::http;
use telegraph::connection::{Apply, Follower, Health, Id, Item, Progress, Usage};
use telegraph::deletion::Deletions;
use telegraph::guard::{component, Entry, Guard, Settings};
use telegraph::identity::Identity;
use telegraph::server::{operate, serve};
use telegraph::testing::{signs, Stationmaster, TIMES};
use telegraph::trace::Tracer;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use signalbox::server::Server;
use signalbox::state::{store, State};

pub const DIGEST: &str = "sha256:4b1d0000000000000000000000000000000000000000000000000000000000aa";
pub const DEV: &str = "stationmaster:shop:account/dev";
pub const OPS: &str = "stationmaster::account/ops";
pub const RESIZE: &str = "/v1/tenants/shop/function/resize";

pub struct Yard {
    pub folder: tempfile::TempDir,
    pub station: Stationmaster,
    pub address: String,
    pub registry: String,
    /// What is asked for its `/readyz`, as is stationmaster.
    pub goodshed: String,
    /// Asked only if it is somewhere.
    pub logbook: Option<String>,
    pub stationmaster: String,
    running: Option<Running>,
}

struct Running {
    stop: oneshot::Sender<()>,
    server: JoinHandle<()>,
    follow: JoinHandle<()>,
}

fn well() -> Health {
    Health {
        ready: true,
        reason: String::new(),
        version: "1.0.0".into(),
    }
}

/// Something that answers `/readyz` as the test says.
pub struct Ready {
    pub address: String,
    says: Arc<Mutex<Result<(), String>>>,
    run: JoinHandle<()>,
}

impl Ready {
    pub async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let says = Arc::new(Mutex::new(Ok(())));
        let read = says.clone();
        let run = tokio::spawn(serve(listener, 8, std::future::pending(), move |request| {
            let now = read.lock().unwrap().clone();
            async move { operate(&request, || now, String::new).unwrap() }
        }));
        Self { address, says, run }
    }

    pub fn says(&self, what: Result<(), &str>) {
        *self.says.lock().unwrap() = what.map_err(String::from);
    }

    /// It no longer answers.
    pub fn stop(&self) {
        self.run.abort();
    }
}

/// Tells a stationmaster of an account that may do this and nothing else.
pub fn may(station: &mut Stationmaster, who: &str, actions: &[&str], resource: &str) {
    let policy = who.replace("account/", "policy/");
    let says = json!({"policy": {"applies_to": "holders", "statements": [
        {"effect": "allow", "actions": actions, "resources": [resource]}]}});
    station.set(&policy, &serde_json::from_value(says).unwrap());
    let account = station.identity(who);
    let entry = Entry {
        holds: vec![policy.parse().unwrap()],
        ..signs(&account, &[])
    };
    station.set(who, &entry);
}

pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub text: String,
}

impl Answer {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text)
            .unwrap_or_else(|_| panic!("{}: {}", self.status, self.text))
    }
}

impl Yard {
    /// With `dev`, who may do everything with functions in `shop`, and `ops`, an operator.
    pub async fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let storage = folder.path().join("signalbox");
        let station = Stationmaster::new("signalbox", &storage, folder.path(), TIMES).await;
        let mut yard = Self {
            folder,
            station,
            address: String::new(),
            registry: "goodshed:8070".into(),
            // Nothing is there.
            goodshed: "http://127.0.0.1:1".into(),
            logbook: None,
            stationmaster: "http://127.0.0.1:1".into(),
            running: None,
        };
        let actions = [
            "roundhouse:*",
            "pointsman:*",
            "gatehouse:*",
            "signalbox:ReadChanges",
        ];
        yard.may(DEV, &actions, "*:shop:*");
        yard.may(OPS, &["signalbox:*", "gatehouse:*"], "*::*");
        let roundhouse = yard.station.identity("stationmaster::component/roundhouse");
        yard.station
            .set(roundhouse.name.as_str(), &signs(&roundhouse, &[]));
        let pointsman = yard.station.identity("stationmaster::component/pointsman");
        yard.station
            .set(pointsman.name.as_str(), &signs(&pointsman, &[]));
        let gatehouse = yard.station.identity("stationmaster::component/gatehouse");
        yard.station
            .set(gatehouse.name.as_str(), &signs(&gatehouse, &[]));
        yard.start().await;
        yard.station.settled().await;
        yard
    }

    /// Makes an account that may do this and nothing else.
    pub fn may(&mut self, who: &str, actions: &[&str], resource: &str) {
        may(&mut self.station, who, actions, resource);
    }

    pub fn storage(&self) -> PathBuf {
        self.folder.path().join("signalbox")
    }

    pub async fn start(&mut self) {
        let settings = Settings {
            url: format!("http://{}", self.station.address).parse().unwrap(),
            public_key: self.station.identity.key.public().clone(),
            name: None,
            max_age: None,
        };
        let store = store(&self.storage()).unwrap();
        let mut asked = vec![
            ("stationmaster", self.stationmaster.as_str()),
            ("goodshed", self.goodshed.as_str()),
        ];
        asked.extend(self.logbook.as_deref().map(|at| ("logbook", at)));
        let deletions = Deletions::default();
        let storage = self.storage();
        let opened =
            Guard::open_removing("signalbox", &settings, &storage, TIMES, &deletions).await;
        let (guard, follow) = opened.unwrap();
        let state = Arc::new(
            State::open(
                store,
                guard,
                &self.registry,
                "http://roundhouse:8090",
                TIMES,
            )
            .unwrap()
            .removing(deletions)
            .asking(&asked)
            .unwrap(),
        );
        // The same address again, as components look for it there.
        let listen = match self.address.as_str() {
            "" => "127.0.0.1:0",
            address => address,
        };
        let server = Server::bind(listen.parse().unwrap(), state, Tracer::off()).await;
        let server = server.unwrap();
        self.address = server.local_addr().unwrap().to_string();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = server.run_until(async {
            let _ = stopped.await;
        });
        self.running = Some(Running {
            stop,
            server: tokio::spawn(server),
            follow: tokio::spawn(follow),
        });
    }

    pub async fn stop(&mut self) {
        let running = self.running.take().unwrap();
        running.stop.send(()).unwrap();
        running.server.await.unwrap();
        running.follow.abort();
        // The last of what works in the background lets go of the database.
        let start = Instant::now();
        while let Err(problem) = store(&self.storage()) {
            assert!(start.elapsed() < Duration::from_secs(20), "{problem}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn send(&self, who: &str, method: &str, path: &str, body: &str) -> Answer {
        let audience = component("signalbox").unwrap();
        let headers = self.station.identity(who).headers(&audience);
        self.send_with(headers, method, path, body).await
    }

    pub async fn send_with(
        &self,
        headers: HeaderMap,
        method: &str,
        path: &str,
        body: &str,
    ) -> Answer {
        let mut request = Request::new(Full::new(Bytes::from(body.to_string())));
        *request.method_mut() = method.parse::<Method>().unwrap();
        *request.uri_mut() = format!("http://{}{path}", self.address).parse().unwrap();
        *request.headers_mut() = headers;
        let answer = http(false).unwrap().0.request(request).await.unwrap();
        let (status, headers) = (answer.status().as_u16(), answer.headers().clone());
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        Answer {
            status,
            headers,
            text,
        }
    }

    /// Waits until a function has this status, and gives its reason.
    pub async fn until(&self, path: &str, state: &str) -> String {
        let start = Instant::now();
        loop {
            let now = self.send(DEV, "GET", path, "").await;
            let status = match now.status {
                404 => json!({"state": "gone"}),
                _ => now.json()["status"].clone(),
            };
            if status["state"] == state {
                return status["reason"].as_str().unwrap_or_default().into();
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{status} is not {state}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn roundhouse(&self) -> Roundhouse {
        self.roundhouse_in("roundhouse").await
    }

    /// One that keeps its copy in this folder.
    pub async fn roundhouse_in(&self, folder: &str) -> Roundhouse {
        self.component("roundhouse", "function", folder, None).await
    }

    /// One that also says how it is: what is in `health` at the time.
    pub async fn roundhouse_saying(&self, health: Arc<Mutex<Health>>) -> Roundhouse {
        let says = Some((health, Usage::default()));
        self.component("roundhouse", "function", "roundhouse", says)
            .await
    }

    /// One that reports what is counted in `usage`.
    pub async fn roundhouse_counting(&self, usage: &Usage) -> Roundhouse {
        let says = Some((Arc::new(Mutex::new(well())), usage.clone()));
        self.component("roundhouse", "function", "roundhouse", says)
            .await
    }

    pub async fn pointsman_counting(&self, usage: &Usage) -> Roundhouse {
        let says = Some((Arc::new(Mutex::new(well())), usage.clone()));
        self.component("pointsman", "subscription", "pointsman", says)
            .await
    }

    /// Stands for pointsman, which holds subscriptions.
    pub async fn pointsman(&self) -> Roundhouse {
        self.component("pointsman", "subscription", "pointsman", None)
            .await
    }

    /// Stands for gatehouse, which holds items of several kinds.
    pub async fn gatehouse(&self) -> Roundhouse {
        self.component("gatehouse", "", "gatehouse", None).await
    }

    async fn component(
        &self,
        own: &str,
        kind: &'static str,
        folder: &str,
        says: Option<(Arc<Mutex<Health>>, Usage)>,
    ) -> Roundhouse {
        let identity = format!("stationmaster::component/{own}");
        let identity = self.station.identity(&identity);
        let signalbox = self.signalbox();
        let server = telegraph::connection::Server {
            url: format!("http://{}", self.address).parse().unwrap(),
            client: http(false).unwrap().0,
            identity,
            name: signalbox.name,
            key: signalbox.key.public().clone(),
            times: TIMES,
        };
        let fake = Fake {
            kind,
            ..Fake::default()
        };
        let path = self.folder.path().join(folder);
        std::fs::create_dir_all(&path).unwrap();
        let copy = path.join("signalbox.json");
        let mut follower = Follower::open(server, copy, fake.clone()).await.unwrap();
        if let Some((health, usage)) = says {
            let now = move || health.lock().unwrap().clone();
            follower = follower.telling(now, usage);
        }
        Roundhouse {
            fake,
            run: tokio::spawn(follower.run()),
        }
    }

    pub fn signalbox(&self) -> Identity {
        let key = telegraph::identity::Key::open(&self.storage().join("identity.key"));
        Identity {
            name: component("signalbox").unwrap(),
            key: Arc::new(key.unwrap()),
        }
    }
}

/// What a component does: it holds items of one kind, or of any if that is empty, and says what the test wants of some.
#[derive(Clone, Default)]
pub struct Fake {
    kind: &'static str,
    held: Arc<Mutex<Held>>,
}

#[derive(Default)]
struct Held {
    functions: BTreeMap<String, Value>,
    says: BTreeMap<String, Result<Progress, String>>,
}

pub struct Roundhouse {
    fake: Fake,
    run: JoinHandle<()>,
}

impl Roundhouse {
    /// What it holds, by whole name.
    pub fn functions(&self) -> BTreeMap<String, Value> {
        self.fake.held.lock().unwrap().functions.clone()
    }

    /// What it says from now on of any change of this one. `Done` is what it says by itself.
    pub fn says(&self, name: &str, what: Result<Progress, String>) {
        let mut held = self.fake.held.lock().unwrap();
        held.says.insert(name.into(), what);
    }
}

impl Drop for Roundhouse {
    fn drop(&mut self) {
        self.run.abort();
    }
}

impl Fake {
    fn change(&self, name: &str, spec: Option<Value>) -> Result<Progress, String> {
        let mut held = self.held.lock().unwrap();
        let says = held.says.get(name).cloned().unwrap_or(Ok(Progress::Done));
        if says == Ok(Progress::Done) {
            match spec {
                Some(spec) => held.functions.insert(name.into(), spec),
                None => held.functions.remove(name),
            };
        }
        says
    }
}

impl Apply for Fake {
    async fn set(&mut self, item: &Item) -> Result<Progress, String> {
        assert!(self.kind.is_empty() || item.id.kind == self.kind);
        self.change(&item.id.name, Some(item.spec.clone()))
    }

    async fn remove(&mut self, id: &Id) -> Result<Progress, String> {
        self.change(&id.name, None)
    }
}

/// The fields of a function with this timeout.
pub fn fields(timeout: &str) -> String {
    json!({"runtime": "wasm", "code": format!("resize@{DIGEST}"), "timeout": timeout}).to_string()
}
