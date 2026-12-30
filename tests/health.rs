//! How the components are, as operators see it.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Ready, Yard, OPS};
use serde_json::Value;
use telegraph::connection::Health;

async fn health(yard: &Yard, own: &str) -> Value {
    let path = format!("/v1/component/{own}");
    let answer = yard.send(OPS, "GET", &path, "").await;
    assert_eq!(answer.status, 200, "{}", answer.text);
    answer.json()["status"]["health"].clone()
}

/// Waits until it is so, and gives all that is said of it.
async fn until(yard: &Yard, own: &str, state: &str, reason: &str) -> Value {
    let start = Instant::now();
    loop {
        let now = health(yard, own).await;
        if now["state"] == state && now["reason"].as_str().unwrap_or_default() == reason {
            return now;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{own} is {now}, not {state} {reason}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn says(ready: bool, reason: &str) -> Health {
    Health {
        ready,
        reason: reason.into(),
        version: "0.13.0".into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_component_is_as_it_says_until_it_is_silent() {
    let yard = Yard::new().await;
    until(&yard, "roundhouse", "unknown", "is not connected").await;
    let now = Arc::new(Mutex::new(says(true, "")));
    let roundhouse = yard.roundhouse_saying(now.clone()).await;
    let ready = until(&yard, "roundhouse", "ready", "").await;
    assert_eq!(ready["version"], "0.13.0");

    *now.lock().unwrap() = says(false, "the disk\nis full");
    // It is shown to people, so it stays on one line.
    until(&yard, "roundhouse", "not ready", "the disk is full").await;

    // Only the connection is known to be lost.
    drop(roundhouse);
    let lost = until(&yard, "roundhouse", "unknown", "is not connected").await;
    assert_eq!(lost["version"], "0.13.0");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_says_nothing_of_itself_is_unknown() {
    let yard = Yard::new().await;
    let _older = yard.roundhouse().await;
    until(&yard, "roundhouse", "unknown", "does not say how it is").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn those_that_do_not_connect_are_asked() {
    let goodshed = Ready::new().await;
    let mut yard = Yard::new().await;
    yard.stop().await;
    yard.goodshed = goodshed.address.clone();
    yard.start().await;
    until(&yard, "goodshed", "ready", "").await;
    until(&yard, "stationmaster", "unknown", "does not answer").await;

    goodshed.says(Err("the disk is full"));
    until(&yard, "goodshed", "not ready", "the disk is full").await;
    goodshed.stop();
    until(&yard, "goodshed", "unknown", "does not answer").await;

    let all = yard.send(OPS, "GET", "/v1/component", "").await.json();
    let names: Vec<&str> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["name"].as_str().unwrap().rsplit('/').next().unwrap())
        .collect();
    assert_eq!(
        names,
        ["roundhouse", "pointsman", "stationmaster", "goodshed"]
    );
    // There is nothing of it to accept.
    let path = "/v1/component/goodshed/accept";
    assert_eq!(yard.send(OPS, "POST", path, "").await.status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn how_long_counts_from_when_the_state_changed() {
    let yard = Yard::new().await;
    let now = Arc::new(Mutex::new(says(false, "one")));
    let _roundhouse = yard.roundhouse_saying(now.clone()).await;
    until(&yard, "roundhouse", "not ready", "one").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // Another reason for the same state.
    *now.lock().unwrap() = says(false, "two");
    let still = until(&yard, "roundhouse", "not ready", "two").await;
    assert!(still["for_seconds"].as_u64().unwrap() >= 1, "{still}");
    *now.lock().unwrap() = says(true, "");
    let new = until(&yard, "roundhouse", "ready", "").await;
    assert_eq!(new["for_seconds"], 0);
}

#[test]
fn goodshed_is_asked_where_the_file_says() {
    let key = "a".repeat(64);
    let file = |more: &str| {
        let text = format!("stationmaster: {{ url: 'http://s:1', public_key: '{key}' }}\n{more}");
        signalbox::config::load(&text, &|_| None)
    };
    let said = |text: &str| file(text).map(|config| config.goodshed).unwrap();
    assert_eq!(said(""), "http://goodshed:8070/");
    assert_eq!(said("goodshed: http://other:9"), "http://other:9/");
    let wrong = file("goodshed: nowhere").unwrap_err().to_string();
    assert!(wrong.contains("goodshed"), "{wrong}");
}

#[tokio::test(flavor = "multi_thread")]
async fn logbook_is_asked_if_the_file_says_where_it_is() {
    let logbook = Ready::new().await;
    let mut yard = Yard::new().await;
    let names = |all: serde_json::Value| -> Vec<String> {
        let all = all.as_array().unwrap().iter();
        all.map(|one| {
            one["name"]
                .as_str()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap()
                .into()
        })
        .collect()
    };
    // An installation without one is not missing anything.
    let without = names(yard.send(OPS, "GET", "/v1/component", "").await.json());
    assert!(!without.contains(&"logbook".into()), "{without:?}");

    yard.stop().await;
    yard.logbook = Some(logbook.address.clone());
    yard.start().await;
    until(&yard, "logbook", "ready", "").await;
    logbook.says(Err("the disk is full"));
    until(&yard, "logbook", "not ready", "the disk is full").await;
    let with = names(yard.send(OPS, "GET", "/v1/component", "").await.json());
    assert_eq!(with.last().map(String::as_str), Some("logbook"), "{with:?}");
}

#[test]
fn logbook_is_nowhere_unless_the_file_says() {
    let key = "a".repeat(64);
    let file = |more: &str| {
        let text = format!("stationmaster: {{ url: 'http://s:1', public_key: '{key}' }}\n{more}");
        signalbox::config::load(&text, &|_| None)
    };
    assert_eq!(file("").unwrap().logbook, None);
    let said = file("logbook: http://logbook:8030").unwrap().logbook;
    assert_eq!(said.as_deref(), Some("http://logbook:8030/"));
    let wrong = file("logbook: nowhere").unwrap_err().to_string();
    assert!(wrong.contains("logbook"), "{wrong}");
}
