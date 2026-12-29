//! Subscriptions, from what a person declares to what pointsman holds.

mod common;

use common::{fields, Yard, DEV, DIGEST, RESIZE};
use serde_json::{json, Value};
use telegraph::connection::Progress;

const FUNCTION: &str = "roundhouse:shop:function/resize";
const NAME: &str = "pointsman:shop:subscription/orders";
const ORDERS: &str = "/v1/tenants/shop/subscription/orders";

fn orders(to: &str) -> String {
    json!({"match": {"type": "order.*"}, "to": to, "retry": {"max_attempts": 3}}).to_string()
}

async fn put(yard: &Yard, path: &str, body: &str, status: u16) -> Value {
    let answer = yard.send(DEV, "PUT", path, body).await;
    assert_eq!(answer.status, status, "{}", answer.text);
    serde_json::from_str(&answer.text).unwrap_or(Value::String(answer.text))
}

fn working() -> Result<Progress, String> {
    Ok(Progress::Working("fetching its code".into()))
}

/// What pointsman is told of `orders` when it goes to this function.
fn item(to: &str) -> Value {
    let url = format!("http://roundhouse:8090/tenants/shop/functions/{to}");
    json!({"match": {"type": "order.*"}, "url": url, "sign_for": "roundhouse",
           "retry": {"max_attempts": 3}})
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_sent_once_roundhouse_has_the_function() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let pointsman = yard.pointsman().await;
    roundhouse.says(FUNCTION, working());
    put(&yard, RESIZE, &fields("3s"), 201).await;
    let made = put(&yard, ORDERS, &orders("resize"), 201).await;
    assert_eq!(made["name"], NAME);
    yard.until(RESIZE, "pending").await;
    let why = yard.until(ORDERS, "pending").await;
    assert_eq!(why, "waits for function/resize");
    assert!(pointsman.functions().is_empty());

    roundhouse.says(FUNCTION, Ok(Progress::Done));
    yard.until(ORDERS, "live").await;
    assert_eq!(pointsman.functions()[NAME], item("resize"));
    let list = yard
        .send(DEV, "GET", "/v1/tenants/shop/subscription", "")
        .await;
    assert_eq!(list.json()[0]["name"], NAME);
    assert_eq!(list.json().as_array().unwrap().len(), 1);

    pointsman.says(NAME, Err("too many open files".into()));
    let slower = orders("resize").replace("3", "9");
    put(&yard, ORDERS, &slower, 200).await;
    let why = yard.until(ORDERS, "refused").await;
    assert_eq!(why, "pointsman: too many open files");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_stays_while_a_subscription_delivers_to_it() {
    let yard = Yard::new().await;
    let _roundhouse = yard.roundhouse().await;
    let pointsman = yard.pointsman().await;
    put(&yard, RESIZE, &fields("3s"), 201).await;
    put(&yard, ORDERS, &orders("resize"), 201).await;
    yard.until(ORDERS, "live").await;
    let answer = yard.send(DEV, "DELETE", RESIZE, "").await;
    assert_eq!(answer.status, 409, "{}", answer.text);
    assert!(
        answer.text.contains("subscription/orders"),
        "{}",
        answer.text
    );

    pointsman.says(NAME, Ok(Progress::Working("events are waiting".into())));
    assert_eq!(yard.send(DEV, "DELETE", ORDERS, "").await.status, 202);
    let why = yard.until(ORDERS, "draining").await;
    assert_eq!(
        yard.send(DEV, "DELETE", RESIZE, "").await.status,
        409,
        "{why}"
    );

    pointsman.says(NAME, Ok(Progress::Done));
    yard.until(ORDERS, "gone").await;
    assert!(pointsman.functions().is_empty());
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 202);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_keeps_the_old_function_until_roundhouse_has_the_new_one() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let pointsman = yard.pointsman().await;
    let other = RESIZE.replace("resize", "other");
    put(&yard, RESIZE, &fields("3s"), 201).await;
    put(&yard, ORDERS, &orders("resize"), 201).await;
    yard.until(ORDERS, "live").await;
    roundhouse.says("roundhouse:shop:function/other", working());
    put(&yard, &other, &fields("3s"), 201).await;
    put(&yard, ORDERS, &orders("other"), 200).await;
    assert_eq!(
        yard.until(ORDERS, "pending").await,
        "waits for function/other"
    );
    assert_eq!(pointsman.functions()[NAME], item("resize"));
    // Both are in use.
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 409);
    assert_eq!(yard.send(DEV, "DELETE", &other, "").await.status, 409);

    roundhouse.says("roundhouse:shop:function/other", Ok(Progress::Done));
    yard.until(ORDERS, "live").await;
    assert_eq!(pointsman.functions()[NAME], item("other"));
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 202);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_holds_back_what_it_held_back_and_keeps_what_it_sent() {
    let mut yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let pointsman = yard.pointsman().await;
    put(&yard, RESIZE, &fields("3s"), 201).await;
    put(&yard, ORDERS, &orders("resize"), 201).await;
    yard.until(ORDERS, "live").await;
    let other = RESIZE.replace("resize", "other");
    let late = ORDERS.replace("orders", "late");
    roundhouse.says("roundhouse:shop:function/other", working());
    put(&yard, &other, &fields("3s"), 201).await;
    put(&yard, &late, &orders("other"), 201).await;
    yard.until(&late, "pending").await;

    yard.stop().await;
    yard.start().await;
    yard.station.settled().await;
    yard.until(ORDERS, "live").await;
    assert_eq!(
        yard.until(&late, "pending").await,
        "waits for function/other"
    );
    assert_eq!(pointsman.functions().keys().collect::<Vec<_>>(), [NAME]);
    roundhouse.says("roundhouse:shop:function/other", Ok(Progress::Done));
    yard.until(&late, "live").await;
    assert_eq!(pointsman.functions().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_takes_the_permission_to_call_the_function_too() {
    let mut yard = Yard::new().await;
    put(&yard, RESIZE, &fields("3s"), 201).await;
    for (without, actions) in [
        (
            "call",
            ["pointsman:PutSubscription", "roundhouse:PutFunction"],
        ),
        (
            "subscribe",
            ["roundhouse:CallFunction", "roundhouse:PutFunction"],
        ),
    ] {
        yard.may(DEV, &actions, "*:shop:*");
        yard.station.settled().await;
        let answer = yard.send(DEV, "PUT", ORDERS, &orders("resize")).await;
        assert_eq!(answer.status, 403, "{without}: {}", answer.text);
    }
    let both = ["pointsman:PutSubscription", "roundhouse:CallFunction"];
    yard.may(DEV, &both, "*:shop:*");
    yard.station.settled().await;
    put(&yard, ORDERS, &orders("resize"), 201).await;
    // Another tenant's.
    let theirs = ORDERS.replace("shop", "bank");
    put(&yard, &theirs, &orders("resize"), 403).await;
    // Making one does not let them read or delete it.
    assert_eq!(yard.send(DEV, "GET", ORDERS, "").await.status, 403);
    assert_eq!(yard.send(DEV, "DELETE", ORDERS, "").await.status, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_right_is_not_taken() {
    let yard = Yard::new().await;
    let code = format!("resize@{DIGEST}");
    put(&yard, RESIZE, &fields("3s"), 201).await;
    for (spec, why) in [
        (
            json!({"match": {}, "to": "nothing"}),
            "there is no function `nothing`",
        ),
        (json!({"match": {}, "to": "../resize"}), "to:"),
        (json!({"to": "resize"}), "match"),
        (json!({"match": [], "to": "resize"}), "match"),
        (json!({"match": {"Type": "a"}, "to": "resize"}), "Type"),
        (json!({"match": {"type": "${HOME}"}, "to": "resize"}), "${"),
        (
            json!({"match": {}, "to": "resize", "timeout": "0s"}),
            "timeout",
        ),
        (
            json!({"match": {}, "to": "resize", "concurrency": 0}),
            "concurrency",
        ),
        (
            json!({"match": {}, "to": "resize", "retry": {"backoff": "soon"}}),
            "backoff",
        ),
        (
            json!({"match": {}, "to": "resize", "url": "http://elsewhere"}),
            "url",
        ),
        (json!({"match": {}, "to": code}), "to:"),
    ] {
        let answer = yard.send(DEV, "PUT", ORDERS, &spec.to_string()).await;
        assert_eq!(answer.status, 400, "{spec}: {}", answer.text);
        assert!(answer.text.contains(why), "{spec}: {}", answer.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn made_again_while_it_drains_it_is_kept_until_the_new_function_is_there() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let pointsman = yard.pointsman().await;
    let other = RESIZE.replace("resize", "other");
    put(&yard, RESIZE, &fields("3s"), 201).await;
    put(&yard, ORDERS, &orders("resize"), 201).await;
    yard.until(ORDERS, "live").await;
    pointsman.says(NAME, Ok(Progress::Working("events are waiting".into())));
    assert_eq!(yard.send(DEV, "DELETE", ORDERS, "").await.status, 202);
    yard.until(ORDERS, "draining").await;

    roundhouse.says("roundhouse:shop:function/other", working());
    put(&yard, &other, &fields("3s"), 201).await;
    put(&yard, ORDERS, &orders("other"), 201).await;
    assert_eq!(
        yard.until(ORDERS, "pending").await,
        "waits for function/other"
    );
    // pointsman is told to keep what it has, so it does not finish removing it.
    pointsman.says(NAME, Ok(Progress::Done));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(pointsman.functions()[NAME], item("resize"));
}
