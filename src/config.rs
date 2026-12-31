//! Loading and checking the config file.

use std::net::SocketAddr;
use std::path::PathBuf;

use serde::Deserialize;
use telegraph::config::{address, parse, Check, StationmasterFile, TracingFile};
pub use telegraph::config::{Errors, Tracing};
use telegraph::guard::Settings;

use crate::function::is_host;

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Where the database and the key are kept.
    pub storage: PathBuf,
    /// Where roundhouse finds code that is named without a registry.
    pub registry: String,
    /// Where pointsman reaches roundhouse.
    pub roundhouse: String,
    /// Where goodshed is asked how it is.
    pub goodshed: String,
    /// Where logbook is asked how it is, and where signalbox's own lines go, if there is one.
    pub logbook: Option<String>,
    pub stationmaster: Settings,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
}

// The file as written, before checking.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    server: ServerFile,
    #[serde(default)]
    storage: StorageFile,
    registry: Option<String>,
    roundhouse: Option<String>,
    goodshed: Option<String>,
    logbook: Option<String>,
    stationmaster: Option<StationmasterFile>,
    #[serde(default)]
    tracing: TracingFile,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerFile {
    listen: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageFile {
    path: Option<String>,
}

/// Reads a config file's `text`. `env` looks up environment variables.
pub fn load(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, Errors> {
    let file: File = parse(text)?;
    let mut check = Check::new(env);
    let everywhere = SocketAddr::from(([0, 0, 0, 0], 8050));
    let listen = check.value("server.listen", file.server.listen, everywhere, address);
    let storage = "/var/lib/signalbox".into();
    let storage = check.value("storage.path", file.storage.path, storage, |text| {
        Ok(PathBuf::from(text))
    });
    let registry = "goodshed:8070".into();
    let registry = check.value("registry", file.registry, registry, |text| {
        let problem = "is not a host such as goodshed.example or localhost:8070";
        is_host(text).then(|| text.into()).ok_or(problem.into())
    });
    let roundhouse = file.roundhouse;
    let roundhouse = roundhouse.unwrap_or_else(|| "http://roundhouse:8090".into());
    let roundhouse = check.url("roundhouse", &roundhouse);
    let goodshed = file.goodshed;
    let goodshed = goodshed.unwrap_or_else(|| "http://goodshed:8070".into());
    let goodshed = check.url("goodshed", &goodshed);
    // No default: one that is not there would never be ready.
    let logbook = file.logbook.and_then(|url| check.url("logbook", &url));
    let is_there = file.stationmaster.is_some();
    let stationmaster = check.stationmaster(file.stationmaster);
    let tracing = check.tracing(file.tracing);
    if !is_there {
        // Whoever can change signalbox can run code on every machine.
        let problem = "is needed, as nobody can be let in without permissions";
        check.fail("stationmaster", problem);
    }
    let Some(stationmaster) = stationmaster else {
        // What is wrong with it was noted already.
        return check.finish(()).and(Err(Errors(Vec::new())));
    };
    let (Some(roundhouse), Some(goodshed)) = (roundhouse, goodshed) else {
        return check.finish(()).and(Err(Errors(Vec::new())));
    };
    check.finish(Config {
        listen,
        storage,
        registry,
        roundhouse: roundhouse.to_string(),
        goodshed: goodshed.to_string(),
        logbook: logbook.map(|url| url.to_string()),
        stationmaster,
        tracing,
    })
}
