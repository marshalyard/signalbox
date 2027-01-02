//! Routes and hosts, from what a person declares to what gatehouse holds.

mod common;

use common::{fields, Yard, DEV, OPS, RESIZE};
use serde_json::{json, Value};
use telegraph::connection::Progress;

const ORDERS: &str = "/v1/tenants/shop/route/orders";
const NAME: &str = "gatehouse:shop:route/orders";
const HOST: &str = "/v1/host/shop.example";

fn route(to: &str, access: Value) -> Value {
    json!({ "host": "shop.example", "path": "/orders/*", "to": to, "access": access })
}

fn closed(to: &str) -> String {
    route(to, "stationmaster".into()).to_string()
}

async fn put(yard: &Yard, who: &str, path: &str, body: &str, status: u16) -> String {
    let answer = yard.send(who, "PUT", path, body).await;
    assert_eq!(answer.status, status, "{path}: {}", answer.text);
    answer.text
}

/// A host and two functions of `shop`.
async fn ready(yard: &Yard) {
    put(yard, OPS, HOST, r#"{"tenant":"shop"}"#, 201).await;
    for name in ["resize", "check"] {
        let path = RESIZE.replace("resize", name);
        put(yard, DEV, &path, &fields("3s"), 201).await;
        yard.until(&path, "live").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn gatehouse_gets_a_route_once_its_functions_are_there() {
    let yard = Yard::new().await;
    let (roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    let check = "roundhouse:shop:function/check";
    roundhouse.says(check, Ok(Progress::Working("fetching".into())));
    put(&yard, OPS, HOST, r#"{"tenant":"shop"}"#, 201).await;
    put(&yard, DEV, RESIZE, &fields("3s"), 201).await;
    yard.until(RESIZE, "live").await;
    put(
        &yard,
        DEV,
        &RESIZE.replace("resize", "check"),
        &fields("3s"),
        201,
    )
    .await;
    let spec = route("resize", json!({ "authorizer": { "function": "check" } }));
    put(&yard, DEV, ORDERS, &spec.to_string(), 201).await;
    assert_eq!(
        yard.until(ORDERS, "pending").await,
        "waits for function/check"
    );
    assert!(!gatehouse.functions().contains_key(NAME));

    roundhouse.says(check, Ok(Progress::Done));
    yard.until(ORDERS, "live").await;
    assert_eq!(gatehouse.functions()[NAME], spec);
    assert_eq!(
        gatehouse.functions()["gatehouse::host/shop.example"],
        json!({ "tenant": "shop" })
    );

    gatehouse.says(NAME, Err("path: is wrong".into()));
    put(&yard, DEV, ORDERS, &closed("resize"), 200).await;
    assert_eq!(
        yard.until(ORDERS, "refused").await,
        "gatehouse: path: is wrong"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_route_needs_stays_until_the_route_is_gone() {
    let yard = Yard::new().await;
    let (_roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    ready(&yard).await;
    let spec = route("resize", json!({ "authorizer": { "function": "check" } }));
    put(&yard, DEV, ORDERS, &spec.to_string(), 201).await;
    yard.until(ORDERS, "live").await;
    let refused = async |who: &str, method: &str, path: &str, body: &str| {
        let answer = yard.send(who, method, path, body).await;
        assert_eq!(answer.status, 409, "{method} {path}: {}", answer.text);
        assert!(answer.text.contains("route/orders"), "{}", answer.text);
    };
    let check = RESIZE.replace("resize", "check");
    refused(DEV, "DELETE", RESIZE, "").await;
    refused(DEV, "DELETE", &check, "").await;
    refused(OPS, "DELETE", HOST, "").await;
    refused(OPS, "PUT", HOST, r#"{"tenant":"bank"}"#).await;

    // Also while gatehouse has not let go of it.
    gatehouse.says(NAME, Ok(Progress::Working("busy".into())));
    assert_eq!(yard.send(DEV, "DELETE", ORDERS, "").await.status, 202);
    yard.until(ORDERS, "draining").await;
    refused(DEV, "DELETE", RESIZE, "").await;
    gatehouse.says(NAME, Ok(Progress::Done));
    yard.until(ORDERS, "gone").await;
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 202);
    assert_eq!(yard.send(OPS, "DELETE", HOST, "").await.status, 202);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_right_that_a_route_needs_is_asked_for() {
    let mut yard = Yard::new().await;
    let _roundhouse = yard.roundhouse().await;
    ready(&yard).await;
    let who = "stationmaster:shop:account/some";
    let with = json!({ "authorizer": { "function": "check" } });
    let all = [
        "gatehouse:PutRoute",
        "gatehouse:OpenRoute",
        "roundhouse:CallFunction",
    ];
    for (access, needs) in [
        (json!("stationmaster"), &[0, 2][..]),
        (json!("public"), &[0, 1, 2]),
        (json!("function"), &[0, 1, 2]),
        (with.clone(), &[0, 1, 2]),
    ] {
        let spec = route("resize", access.clone()).to_string();
        for left_out in needs {
            let has: Vec<&str> = needs
                .iter()
                .filter(|n| *n != left_out)
                .map(|n| all[*n])
                .collect();
            yard.may(who, &has, "*:shop:*");
            yard.station.settled().await;
            let answer = yard.send(who, "PUT", ORDERS, &spec).await;
            assert_eq!(answer.status, 403, "{access} without {}", all[*left_out]);
        }
        let has: Vec<&str> = needs.iter().map(|n| all[*n]).collect();
        yard.may(who, &has, "*:shop:*");
        yard.station.settled().await;
        let answer = yard.send(who, "PUT", ORDERS, &spec).await;
        assert!(answer.status < 300, "{access}: {}", answer.text);
    }
    // Nor does the right to call the one function make up for the other.
    let policy = json!({"policy": {"applies_to": "holders", "statements": [
        {"effect": "allow", "actions": &all[..2], "resources": ["*:shop:*"]},
        {"effect": "allow", "actions": [all[2]], "resources": ["roundhouse:shop:function/resize"]}]}});
    let policy = serde_json::from_value(policy).unwrap();
    yard.station.set("stationmaster:shop:policy/some", &policy);
    yard.station.settled().await;
    let spec = route("resize", with).to_string();
    assert_eq!(yard.send(who, "PUT", ORDERS, &spec).await.status, 403);
}

fn later(event: Value, access: Value) -> String {
    json!({ "host": "shop.example", "path": "/hook", "event": event, "access": access }).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_can_be_answered_later() {
    let yard = Yard::new().await;
    let (_roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    ready(&yard).await;
    let event = json!({ "type": "order.received", "keep_headers": { "X-GitHub-Event": "kind" } });
    let spec = later(event, json!("public"));
    put(&yard, DEV, ORDERS, &spec, 201).await;
    yard.until(ORDERS, "live").await;
    let sent: Value = serde_json::from_str(&spec).unwrap();
    assert_eq!(gatehouse.functions()[NAME], sent);

    // It uses no function, but its authorizer.
    let spec = later(
        json!({ "type": "a" }),
        json!({ "authorizer": { "function": "check" } }),
    );
    put(&yard, DEV, ORDERS, &spec, 200).await;
    yard.until(ORDERS, "live").await;
    let check = RESIZE.replace("resize", "check");
    assert_eq!(yard.send(DEV, "DELETE", &check, "").await.status, 409);
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 202);

    let both = json!({ "host": "shop.example", "path": "/", "access": "public", "to": "check",
                       "event": { "type": "a" } });
    let neither = json!({ "host": "shop.example", "path": "/", "access": "public" });
    for (spec, problem) in [
        (both.to_string(), "either `to` or `event`"),
        (neither.to_string(), "either `to` or `event`"),
        (later(json!({}), json!("public")), "event.type"),
        (later(json!({ "type": 1 }), json!("public")), "event.type"),
        (later(json!({ "type": "" }), json!("public")), "event.type"),
        (later(json!("order.received"), json!("public")), "event"),
    ] {
        let answer = yard.send(DEV, "PUT", ORDERS, &spec).await;
        assert_eq!(answer.status, 400, "{spec}");
        assert!(answer.text.contains(problem), "{spec}: {}", answer.text);
    }
}

/// Or a route would send what the one who made it may not.
#[tokio::test(flavor = "multi_thread")]
async fn a_route_sends_only_events_that_its_maker_may_send() {
    let mut yard = Yard::new().await;
    let _roundhouse = yard.roundhouse().await;
    ready(&yard).await;
    let who = "stationmaster:shop:account/some";
    yard.may(
        who,
        &["gatehouse:PutRoute", "gatehouse:OpenRoute"],
        "*:shop:*",
    );
    yard.station.settled().await;
    let order = later(json!({ "type": "order.received" }), json!("public"));
    let refused = yard.send(who, "PUT", ORDERS, &order).await;
    assert_eq!(refused.status, 403);
    assert!(
        refused.text.contains("pointsman:SendEvent"),
        "{}",
        refused.text
    );

    // With a policy for some events, only those.
    let policy = json!({"policy": {"applies_to": "holders", "statements": [
        {"effect": "allow", "actions": ["gatehouse:PutRoute", "gatehouse:OpenRoute"],
         "resources": ["gatehouse:shop:*"]},
        {"effect": "allow", "actions": ["pointsman:SendEvent"],
         "resources": ["pointsman:shop:events"],
         "conditions": {"event.type": ["order.*"], "event.source": ["/gatehouse/shop/orders"]}}]}});
    let policy = serde_json::from_value(policy).unwrap();
    yard.station.set("stationmaster:shop:policy/some", &policy);
    yard.station.settled().await;
    let other = ORDERS.replace("orders", "other");
    let salary = later(json!({ "type": "salary.paid" }), json!("public"));
    assert_eq!(yard.send(who, "PUT", ORDERS, &salary).await.status, 403);
    assert_eq!(yard.send(who, "PUT", &other, &order).await.status, 403);
    assert_eq!(yard.send(who, "PUT", ORDERS, &order).await.status, 201);
    // Nor by a change of one that is there.
    assert_eq!(yard.send(who, "PUT", ORDERS, &salary).await.status, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_operators_give_hosts() {
    let yard = Yard::new().await;
    for method in ["PUT", "GET", "DELETE"] {
        let answer = yard.send(DEV, method, HOST, r#"{"tenant":"shop"}"#).await;
        assert_eq!(answer.status, 403, "{method}");
    }
    assert_eq!(yard.send(DEV, "GET", "/v1/host", "").await.status, 403);
    // Nor by another way to the same thing.
    let inside = "/v1/tenants/shop/host/shop.example";
    assert_eq!(
        yard.send(OPS, "PUT", inside, r#"{"tenant":"shop"}"#)
            .await
            .status,
        404
    );
    put(&yard, OPS, HOST, r#"{"tenant":"shop"}"#, 201).await;
    let list = yard.send(OPS, "GET", "/v1/host", "").await.json();
    assert_eq!(list[0]["name"], "gatehouse::host/shop.example");
    assert_eq!(list[0]["spec"], json!({ "tenant": "shop" }));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_right_is_refused_at_once() {
    let yard = Yard::new().await;
    let _roundhouse = yard.roundhouse().await;
    ready(&yard).await;
    for (field, value, why) in [
        ("access", Value::Null, "access"),
        ("access", "Public".into(), "access"),
        ("access", json!(["public"]), "access"),
        (
            "access",
            json!({ "authorizer": { "function": "check", "and": 1 } }),
            "access",
        ),
        (
            "access",
            json!({ "authorizer": { "function": "check" }, "public": 1 }),
            "access",
        ),
        (
            "access",
            json!({ "authorizer": { "function": "../x" } }),
            "access",
        ),
        ("to", "nobody".into(), "nobody"),
        ("to", "a/b".into(), "to"),
        ("acess", "public".into(), "acess"),
    ] {
        let mut spec = route("resize", "stationmaster".into());
        spec[field] = value.clone();
        let text = put(&yard, DEV, ORDERS, &spec.to_string(), 400).await;
        assert!(text.contains(why), "{field} {value}: {text}");
    }
    for (host, tenant) in [
        ("Shop.example", "shop"),
        ("a..b", "shop"),
        ("b.example", "No"),
    ] {
        let body = json!({ "tenant": tenant }).to_string();
        put(&yard, OPS, &format!("/v1/host/{host}"), &body, 400).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_tenant_loses_its_routes_and_hosts() {
    let mut yard = Yard::new().await;
    let (_roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    ready(&yard).await;
    put(
        &yard,
        OPS,
        "/v1/host/bank.example",
        r#"{"tenant":"bank"}"#,
        201,
    )
    .await;
    put(&yard, DEV, ORDERS, &closed("resize"), 201).await;
    yard.until(ORDERS, "live").await;
    yard.station.delete_tenant("shop");
    yard.until(RESIZE, "gone").await;
    yard.until(ORDERS, "gone").await;
    let left: Vec<String> = gatehouse.functions().into_keys().collect();
    assert_eq!(left, ["gatehouse::host/bank.example"]);
    put(&yard, OPS, HOST, r#"{"tenant":"shop"}"#, 409).await;
}

/// An installation may have no gatehouse, which is then no problem to show.
#[tokio::test(flavor = "multi_thread")]
async fn gatehouse_is_shown_once_there_is_something_of_it() {
    let yard = Yard::new().await;
    let names = async || {
        let all = yard.send(OPS, "GET", "/v1/component", "").await.text;
        all.contains("component/gatehouse")
    };
    assert!(!names().await);
    put(&yard, OPS, HOST, r#"{"tenant":"shop"}"#, 201).await;
    assert!(names().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn routes_and_hosts_are_there_after_a_restart() {
    let mut yard = Yard::new().await;
    {
        let _roundhouse = yard.roundhouse().await;
        ready(&yard).await;
        put(&yard, DEV, ORDERS, &closed("resize"), 201).await;
    }
    yard.stop().await;
    yard.start().await;
    let gatehouse = yard.gatehouse().await;
    yard.until(ORDERS, "live").await;
    assert_eq!(gatehouse.functions().len(), 2);
}
