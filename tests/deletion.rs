//! A tenant that stationmaster says was deleted.

mod common;

use std::time::{Duration, Instant};

use common::{fields, Yard, DEV, RESIZE};
use serde_json::json;
use signalbox::state::store;
use telegraph::connection::Usage;

const OTHER: &str = "stationmaster:shop2:account/dev";
const ORDERS: &str = "/v1/tenants/shop/subscription/orders";
const THEIRS: &str = "/v1/tenants/shop2/function/resize";

async fn eventually(what: &str, holds: impl Fn() -> bool) {
    let start = Instant::now();
    while !holds() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether signalbox has said that it is done with everything.
fn is_done(yard: &Yard) -> bool {
    let seen = yard.station.feed.seen();
    seen.working.is_empty() && seen.refused.is_empty()
}

/// A yard where `shop` and `shop2` each have a function, and `shop` also a subscription.
async fn filled() -> Yard {
    let mut yard = Yard::new().await;
    yard.may(OTHER, &["roundhouse:*"], "*:shop2:*");
    yard.station.settled().await;
    assert_eq!(
        yard.send(DEV, "PUT", RESIZE, &fields("3s")).await.status,
        201
    );
    let theirs = yard.send(OTHER, "PUT", THEIRS, &fields("3s")).await;
    assert_eq!(theirs.status, 201, "{}", theirs.text);
    let orders = json!({"match": {"type": "order.*"}, "to": "resize"}).to_string();
    assert_eq!(yard.send(DEV, "PUT", ORDERS, &orders).await.status, 201);
    yard
}

#[tokio::test(flavor = "multi_thread")]
async fn all_of_it_goes_and_nothing_of_another() {
    let mut yard = filled().await;
    let usage = Usage::default();
    usage.add("shop", "function/resize", "calls", 3);
    usage.add("shop2", "function/resize", "calls", 4);
    let roundhouse = yard.roundhouse_counting(&usage).await;
    let pointsman = yard.pointsman().await;
    eventually("all is there", || {
        roundhouse.functions().len() == 2 && pointsman.functions().len() == 1
    })
    .await;

    yard.station.delete_tenant("shop");
    yard.station.settled().await;
    eventually("it is done", || is_done(&yard)).await;
    assert!(pointsman.functions().is_empty());
    let left: Vec<String> = roundhouse.functions().into_keys().collect();
    assert_eq!(left, ["roundhouse:shop2:function/resize"]);

    // The policies are still here in this test, and it is refused all the same.
    let again = yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    assert_eq!(again.status, 409, "{}", again.text);
    assert!(again.text.contains("deleted"), "{}", again.text);
    // A total that comes late counts for nothing.
    usage.add("shop", "function/resize", "calls", 1);
    usage.add("shop2", "function/resize", "calls", 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(roundhouse);
    drop(pointsman);
    yard.stop().await;
    let kept = store(&yard.storage()).unwrap();
    assert!(kept.used("shop", 7, "now").unwrap().is_empty());
    assert_eq!(kept.used("shop2", 7, "now").unwrap()[0].2, 5);
    drop(kept);

    // And after a restart it is still so.
    yard.start().await;
    yard.station.settled().await;
    let again = yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    assert_eq!(again.status, 409, "{}", again.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_not_done_while_a_component_still_holds_something() {
    let mut yard = filled().await;
    let roundhouse = yard.roundhouse().await;
    let pointsman = yard.pointsman().await;
    eventually("all is there", || pointsman.functions().len() == 1).await;
    drop(pointsman);
    tokio::time::sleep(Duration::from_millis(700)).await;

    yard.station.delete_tenant("shop");
    yard.station.settled().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!is_done(&yard), "pointsman may still have it");
    // The function stays while events may go to it.
    assert_eq!(roundhouse.functions().len(), 2);

    let pointsman = yard.pointsman().await;
    eventually("it is done", || is_done(&yard)).await;
    assert!(pointsman.functions().is_empty());
    assert_eq!(roundhouse.functions().len(), 1);
}
