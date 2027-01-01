//! APIs from OpenAPI documents, from what a person declares to what gatehouse holds.

mod common;

use common::{fields, Yard, DEV, OPS, RESIZE};
use serde_json::{json, Value};
use telegraph::connection::Progress;

const CATALOG: &str = "/v1/tenants/shop/api/catalog";
const NAME: &str = "gatehouse:shop:api/catalog";

/// One operation, with this under `x-marshalyard`, after this for the whole document.
fn document(all: &str, own: &str) -> String {
    format!(
        "openapi: 3.1.0\ninfo: {{ title: Catalog, version: 'no' }}\n{all}\npaths:\n  /items:\n    \
         get:\n      operationId: list\n      x-marshalyard: {own}\n"
    )
}

fn api(document: &str) -> String {
    json!({ "host": "shop.example", "path": "/catalog", "spec": document }).to_string()
}

const CLOSED: &str = "{ function: resize, access: stationmaster }";

async fn put(yard: &Yard, body: &str, status: u16) -> String {
    let answer = yard.send(DEV, "PUT", CATALOG, body).await;
    assert_eq!(answer.status, status, "{}", answer.text);
    answer.text
}

async fn function(yard: &Yard, name: &str) -> String {
    let path = RESIZE.replace("resize", name);
    let answer = yard.send(DEV, "PUT", &path, &fields("3s")).await;
    assert_eq!(answer.status, 201, "{}", answer.text);
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn gatehouse_gets_the_document_as_it_was_understood() {
    let yard = Yard::new().await;
    let (roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    function(&yard, "resize").await;
    let check = "roundhouse:shop:function/check";
    roundhouse.says(check, Ok(Progress::Working("fetching".into())));
    function(&yard, "check").await;
    let with = "{ function: resize, access: { authorizer: { function: check } } }";
    let text = document("", with);
    put(&yard, &api(&text), 201).await;
    assert_eq!(
        yard.until(CATALOG, "pending").await,
        "waits for function/check"
    );
    roundhouse.says(check, Ok(Progress::Done));
    yard.until(CATALOG, "live").await;
    let held = gatehouse.functions()[NAME].clone();
    assert_eq!(
        (&held["host"], &held["path"]),
        (&json!("shop.example"), &json!("/catalog"))
    );
    // As JSON, which leaves nothing to understand in another way.
    let read: Value = serde_json::from_str(held["spec"].as_str().unwrap()).unwrap();
    assert_eq!(read["info"]["version"], "no");
    assert_eq!(read["paths"]["/items"]["get"]["operationId"], "list");
    // A person gets back what they wrote.
    let shown = yard.send(DEV, "GET", CATALOG, "").await.json();
    assert_eq!(shown["spec"]["spec"], text);

    // What it uses cannot go, also while gatehouse still has the version before.
    for name in ["resize", "check"] {
        let path = RESIZE.replace("resize", name);
        let refused = yard.send(DEV, "DELETE", &path, "").await;
        assert_eq!(refused.status, 409, "{}", refused.text);
        assert!(refused.text.contains("api/catalog"), "{}", refused.text);
    }
    roundhouse.says(
        "roundhouse:shop:function/new",
        Ok(Progress::Working("fetching".into())),
    );
    function(&yard, "new").await;
    put(
        &yard,
        &api(&document("", "{ function: new, access: stationmaster }")),
        200,
    )
    .await;
    yard.until(CATALOG, "pending").await;
    for name in ["resize", "check", "new"] {
        let path = RESIZE.replace("resize", name);
        assert_eq!(
            yard.send(DEV, "DELETE", &path, "").await.status,
            409,
            "{name}"
        );
    }
    roundhouse.says("roundhouse:shop:function/new", Ok(Progress::Done));
    yard.until(CATALOG, "live").await;
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 202);
}

/// Whatever way a document has of opening an operation, it takes the right to open one.
#[tokio::test(flavor = "multi_thread")]
async fn a_document_opens_nothing_without_the_right() {
    let mut yard = Yard::new().await;
    let _roundhouse = yard.roundhouse().await;
    for name in ["resize", "other"] {
        let path = function(&yard, name).await;
        yard.until(&path, "live").await;
    }
    let who = "stationmaster:shop:account/some";
    let policy = |open: bool| {
        let mut actions = vec!["gatehouse:PutRoute"];
        actions.extend(open.then_some("gatehouse:OpenRoute"));
        serde_json::from_value(json!({"policy": {"applies_to": "holders", "statements": [
            {"effect": "allow", "actions": actions, "resources": ["gatehouse:shop:api/*"]},
            {"effect": "allow", "actions": ["roundhouse:CallFunction"],
             "resources": ["roundhouse:shop:function/resize"]}]}}))
        .unwrap()
    };
    yard.may(who, &["gatehouse:PutRoute"], "gatehouse:shop:api/*");
    yard.station
        .set("stationmaster:shop:policy/some", &policy(false));
    yard.station.settled().await;
    let closed = document("", CLOSED);
    assert_eq!(
        yard.send(who, "PUT", CATALOG, &api(&closed)).await.status,
        201
    );

    let shared = "x-marshalyard: { function: resize, access: public }";
    let second = "    post:\n      operationId: add\n      x-marshalyard: ";
    let mut published: Value = serde_json::from_str(&api(&closed)).unwrap();
    published["publish"] = "/openapi.json".into();
    let open = [
        api(&document("", "{ function: resize, access: public }")),
        api(&document("", "{ function: resize, access: function }")),
        api(&document(
            "",
            "{ function: resize, \"acc\\u0065ss\": \"publi\\x63\" }",
        )),
        api(&document(
            "",
            "{ function: resize, access: { authorizer: { function: resize } } }",
        )),
        api(&document(shared, "{}")),
        api(&format!(
            "{closed}{second}{{ function: resize, access: public }}\n"
        )),
        published.to_string(),
    ];
    for body in &open {
        let answer = yard.send(who, "PUT", CATALOG, body).await;
        assert_eq!(answer.status, 403, "{body}: {}", answer.text);
        assert!(answer.text.contains("OpenRoute"), "{}", answer.text);
    }
    // Nor does it call a function that its author may not call.
    for own in [
        "{ function: other, access: stationmaster }",
        "{ function: resize, access: { authorizer: { function: other } } }",
    ] {
        let answer = yard
            .send(who, "PUT", CATALOG, &api(&document("", own)))
            .await;
        assert_eq!(answer.status, 403, "{own}");
    }
    yard.station
        .set("stationmaster:shop:policy/some", &policy(true));
    yard.station.settled().await;
    for body in &open {
        let answer = yard.send(who, "PUT", CATALOG, body).await;
        assert_eq!(answer.status, 200, "{body}: {}", answer.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_right_is_refused_at_once() {
    let yard = Yard::new().await;
    let _roundhouse = yard.roundhouse().await;
    function(&yard, "resize").await;
    let long = format!("{}# {}\n", document("", CLOSED), "x".repeat(512 << 10));
    for (text, why) in [
        (document("", "{ function: resize }"), "paths./items.get"),
        (
            document("", "{ function: resize, access: Public }"),
            "access",
        ),
        (document("", "{ access: stationmaster }"), "function"),
        (
            document("", "{ function: [resize], access: stationmaster }"),
            "function",
        ),
        (
            document("", "{ function: nobody, access: stationmaster }"),
            "nobody",
        ),
        (
            document(
                "",
                "{ function: resize, access: public, access: stationmaster }",
            ),
            "access",
        ),
        (document("x-a: &a 1", "*a"), "$ref"),
        ("a: [".into(), "line"),
        ("a: \"\\x7f\"".into(), "control character"),
        (long, "512 KiB"),
    ] {
        let said = put(&yard, &api(&text), 400).await;
        assert!(said.contains(why), "{why}: {said}");
    }
    let mut other: Value = serde_json::from_str(&api("")).unwrap();
    other["sepc"] = 1.into();
    assert!(put(&yard, &other.to_string(), 400).await.contains("sepc"));
}

/// A list and the record of changes would otherwise be as long as all documents together.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_document_is_taken_and_shown_only_alone() {
    let yard = Yard::new().await;
    let (_roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    function(&yard, "resize").await;
    let notes = "line of \"text\"\\n".repeat(25_000);
    let text = document(
        &format!("tags: \"{}\"", notes.replace("\"text\"", "text")),
        CLOSED,
    );
    assert!(
        (300 << 10..512 << 10).contains(&text.len()),
        "{}",
        text.len()
    );
    put(&yard, &api(&text), 201).await;
    yard.until(CATALOG, "live").await;
    assert!(gatehouse.functions()[NAME].to_string().len() > 300 << 10);
    for path in ["/v1/tenants/shop/api", "/v1/tenants/shop/changes"] {
        let listed = yard.send(DEV, "GET", path, "").await;
        assert!(listed.text.contains("bytes)"), "{path}");
        assert!(listed.text.len() < 5_000, "{path}: {}", listed.text.len());
    }
    // One that grows too large on its way is refused, and not lost there.
    let quotes = document(&format!("tags: '{}'", "\"".repeat(400 << 10)), CLOSED);
    assert!(put(&yard, &api(&quotes), 400).await.contains("512 KiB"));
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_there_after_a_restart_and_goes_with_its_tenant() {
    let mut yard = Yard::new().await;
    {
        let _roundhouse = yard.roundhouse().await;
        let path = function(&yard, "resize").await;
        yard.until(&path, "live").await;
        put(&yard, &api(&document("", CLOSED)), 201).await;
        let host = r#"{"tenant":"shop"}"#;
        let answer = yard.send(OPS, "PUT", "/v1/host/shop.example", host).await;
        assert_eq!(answer.status, 201);
    }
    yard.stop().await;
    yard.start().await;
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 409);
    let refused = yard.send(OPS, "DELETE", "/v1/host/shop.example", "").await;
    assert!(refused.text.contains("api/catalog"), "{}", refused.text);
    let (_roundhouse, gatehouse) = (yard.roundhouse().await, yard.gatehouse().await);
    yard.until(CATALOG, "live").await;
    yard.station.delete_tenant("shop");
    yard.until(RESIZE, "gone").await;
    yard.until(CATALOG, "gone").await;
    assert!(gatehouse.functions().is_empty());
}
