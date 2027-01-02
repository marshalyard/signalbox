//! Functions, from what a person declares to what roundhouse holds.

mod common;

use common::{fields, Yard, DEV, DIGEST, OPS, RESIZE};
use http::HeaderMap;
use serde_json::{json, Value};
use signalbox::state::store;
use telegraph::connection::Progress;
use telegraph::guard::component;

const NAME: &str = "roundhouse:shop:function/resize";

#[tokio::test(flavor = "multi_thread")]
async fn a_function_goes_live_changes_and_is_deleted() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let put = yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    assert_eq!(put.status, 201, "{}", put.text);
    assert_eq!(put.headers["etag"], "\"1\"");
    assert_eq!(put.json()["name"], NAME);
    yard.until(RESIZE, "live").await;
    let address = format!("goodshed:8070/shop/resize@{DIGEST}");
    let expected = json!({"runtime": "wasm", "component": address, "timeout": "3s"});
    assert_eq!(roundhouse.functions()[NAME], expected);

    // Again, which changes nothing.
    let put = yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    assert_eq!((put.status, &put.json()["revision"]), (200, &json!(1)));
    let put = yard.send(DEV, "PUT", RESIZE, &fields("5s")).await;
    assert_eq!((put.status, &put.json()["revision"]), (200, &json!(2)));
    yard.until(RESIZE, "live").await;
    assert_eq!(roundhouse.functions()[NAME]["timeout"], "5s");

    let list = yard.send(DEV, "GET", "/v1/tenants/shop/function", "").await;
    assert_eq!(list.json()[0]["name"], NAME);
    assert_eq!(list.json().as_array().unwrap().len(), 1);

    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 202);
    yard.until(RESIZE, "gone").await;
    assert!(roundhouse.functions().is_empty());
    assert_eq!(yard.send(DEV, "DELETE", RESIZE, "").await.status, 404);

    let changes = yard.send(DEV, "GET", "/v1/tenants/shop/changes?after=1", "");
    let changes = changes.await.json();
    assert_eq!(changes.as_array().unwrap().len(), 2);
    assert_eq!(changes[0]["who"], DEV);
    assert_eq!(changes[0]["before"]["timeout"], "3s");
    assert_eq!(changes[0]["after"]["timeout"], "5s");
    assert_eq!(changes[1]["after"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_can_be_a_container() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    let container = json!({"port": 3000, "per_instance": 10, "start_timeout": "20s",
        "max_waiting": 5, "idle_after": "1m", "command": ["serve", "--fast"]});
    let allowed = json!(["https://api.example.com"]);
    let fields = json!({"runtime": "container", "code": format!("resize@{DIGEST}"),
        "allow_http": allowed, "container": container});
    let put = yard.send(DEV, "PUT", RESIZE, &fields.to_string()).await;
    assert_eq!(put.status, 201, "{}", put.text);
    assert_eq!(put.json()["spec"]["container"], container);
    yard.until(RESIZE, "live").await;
    let address = format!("goodshed:8070/shop/resize@{DIGEST}");
    let expected = json!({"runtime": "container", "component": address, "allow_http": allowed,
        "container": container});
    assert_eq!(roundhouse.functions()[NAME], expected);

    // roundhouse has a default for each.
    let fields = json!({"runtime": "container", "code": format!("resize@{DIGEST}")});
    let put = yard.send(DEV, "PUT", RESIZE, &fields.to_string()).await;
    assert_eq!(put.status, 200, "{}", put.text);
    yard.until(RESIZE, "live").await;
    let expected = json!({"runtime": "container", "component": address});
    assert_eq!(roundhouse.functions()[NAME], expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_roundhouse_says_of_one_holds_up_no_other() {
    let yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    yard.until(RESIZE, "live").await;

    roundhouse.says(NAME, Err("it needs 512MiB".into()));
    yard.send(DEV, "PUT", RESIZE, &fields("4s")).await;
    let why = yard.until(RESIZE, "refused").await;
    assert_eq!(why, "roundhouse: it needs 512MiB");
    let other = "/v1/tenants/shop/function/other";
    yard.send(DEV, "PUT", other, &fields("3s")).await;
    yard.until(other, "live").await;
    // The version from before still runs.
    assert_eq!(roundhouse.functions()[NAME]["timeout"], "3s");

    roundhouse.says(NAME, Ok(Progress::Working("fetching its code".into())));
    let start = std::time::Instant::now();
    while yard.until(RESIZE, "pending").await != "roundhouse: fetching its code" {
        assert!(start.elapsed().as_secs() < 20);
    }
    roundhouse.says(NAME, Ok(Progress::Done));
    yard.until(RESIZE, "live").await;
    assert_eq!(roundhouse.functions()[NAME]["timeout"], "4s");

    // It is there until roundhouse lets go of it, and can come back before that.
    roundhouse.says(NAME, Err("still receiving events".into()));
    yard.send(DEV, "DELETE", RESIZE, "").await;
    let start = std::time::Instant::now();
    while yard.until(RESIZE, "draining").await != "roundhouse: still receiving events" {
        assert!(start.elapsed().as_secs() < 20);
    }
    let put = yard.send(DEV, "PUT", RESIZE, &fields("5s")).await;
    assert_eq!(put.status, 201, "{}", put.text);
    roundhouse.says(NAME, Ok(Progress::Done));
    yard.until(RESIZE, "live").await;
    assert_eq!(roundhouse.functions()[NAME]["timeout"], "5s");
}

#[tokio::test(flavor = "multi_thread")]
async fn everything_survives_a_restart_and_roundhouse_catches_up() {
    let mut yard = Yard::new().await;
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    let why = yard.until(RESIZE, "pending").await;
    assert_eq!(why, "roundhouse is not connected");
    let roundhouse = yard.roundhouse().await;
    yard.until(RESIZE, "live").await;
    drop(roundhouse);
    yard.until(RESIZE, "unknown").await;

    yard.stop().await;
    yard.start().await;
    // What was last known is still known.
    let now = yard.send(DEV, "GET", RESIZE, "").await.json();
    assert_eq!(now["status"]["state"], "unknown");
    assert_eq!(now["status"]["last"], "live");
    assert!(now["status"]["since"].as_str().unwrap().ends_with('Z'));

    // Deleted while nobody listens, and signalbox stops before roundhouse is back.
    let other = "/v1/tenants/shop/function/other";
    yard.send(DEV, "PUT", other, &fields("3s")).await;
    yard.send(DEV, "DELETE", RESIZE, "").await;
    yard.stop().await;
    yard.start().await;
    yard.until(RESIZE, "draining").await;
    let roundhouse = yard.roundhouse().await;
    yard.until(RESIZE, "gone").await;
    yard.until(other, "live").await;
    let held: Vec<String> = roundhouse.functions().into_keys().collect();
    assert_eq!(held, ["roundhouse:shop:function/other"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registry_that_moves_reaches_roundhouse() {
    let mut yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    yard.until(RESIZE, "live").await;
    yard.stop().await;
    yard.registry = "registry.example".into();
    yard.start().await;
    yard.until(RESIZE, "live").await;
    let component = roundhouse.functions()[NAME]["component"].clone();
    assert_eq!(component, format!("registry.example/shop/resize@{DIGEST}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn another_database_changes_nothing_until_it_is_accepted() {
    let mut yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    yard.until(RESIZE, "live").await;
    yard.stop().await;
    for file in ["signalbox.db", "signalbox.db-wal", "signalbox.db-shm"] {
        let _ = std::fs::remove_file(yard.storage().join(file));
    }
    yard.start().await;
    let path = "/v1/component/roundhouse";
    let start = std::time::Instant::now();
    while yard.send(OPS, "GET", path, "").await.json()["status"]["waits_for_accept"] != true {
        assert!(start.elapsed().as_secs() < 20);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let other = "/v1/tenants/shop/function/other";
    yard.send(DEV, "PUT", other, &fields("3s")).await;
    let why = yard.until(other, "pending").await;
    assert!(why.contains("another signalbox"), "{why}");
    assert!(roundhouse.functions().contains_key(NAME));

    let accept = format!("{path}/accept");
    assert_eq!(yard.send(DEV, "POST", &accept, "").await.status, 403);
    assert_eq!(yard.send(OPS, "POST", &accept, "").await.status, 200);
    yard.until(other, "live").await;
    assert!(!roundhouse.functions().contains_key(NAME));
    assert_eq!(yard.send(OPS, "POST", &accept, "").await.status, 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_action_needs_its_own_permission() {
    let mut yard = Yard::new().await;
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    let list = "/v1/tenants/shop/function";
    let changes = "/v1/tenants/shop/changes";
    let component = "/v1/component/roundhouse";
    let all = [
        ("PUT", RESIZE, "roundhouse:PutFunction", 200),
        ("GET", RESIZE, "roundhouse:ReadFunction", 200),
        ("GET", list, "roundhouse:ReadFunction", 200),
        ("GET", changes, "signalbox:ReadChanges", 200),
        ("GET", component, "signalbox:ReadComponent", 200),
        ("GET", "/v1/component", "signalbox:ReadComponent", 200),
        // One that is only asked for its `/readyz`.
        (
            "GET",
            "/v1/component/goodshed",
            "signalbox:ReadComponent",
            200,
        ),
        ("DELETE", RESIZE, "roundhouse:DeleteFunction", 202),
    ];
    for (number, (method, path, action, status)) in all.into_iter().enumerate() {
        // Components belong to the installation, which no policy of a tenant can be about.
        let (tenant, resource) = match path.contains("/tenants/") {
            true => ("shop", "*:shop:*"),
            false => ("", "*::*"),
        };
        let who = format!("stationmaster:{tenant}:account/a{number}");
        yard.may(&who, &[action], resource);
        let other = format!("stationmaster:{tenant}:account/b{number}");
        let actions = all.map(|(_, _, action, _)| action);
        let others: Vec<&str> = actions.into_iter().filter(|a| *a != action).collect();
        yard.may(&other, &others, resource);
        yard.station.settled().await;
        let body = fields("3s");
        let refused = yard.send(&other, method, path, &body).await;
        assert_eq!(refused.status, 403, "{method} {path}: {}", refused.text);
        let done = yard.send(&who, method, path, &body).await;
        assert_eq!(done.status, status, "{method} {path}: {}", done.text);
    }
    // Another tenant's, whether it is there or not.
    for path in ["/v1/tenants/bank/function/x", "/v1/tenants/bank/function"] {
        assert_eq!(yard.send(DEV, "GET", path, "").await.status, 403);
    }
    let stranger = yard.send_with(HeaderMap::new(), "GET", RESIZE, "").await;
    assert_eq!(stranger.status, 401);
    assert_eq!(stranger.headers["www-authenticate"], "Bearer");
    // A token for another component is none for this one.
    let headers = yard
        .station
        .identity(DEV)
        .headers(&self::component("roundhouse").unwrap());
    assert_eq!(yard.send_with(headers, "GET", RESIZE, "").await.status, 401);
    // Only roundhouse itself is told what it should run.
    for who in [DEV, OPS] {
        for path in ["/v1/connect?nonce=x", "/v1/report"] {
            assert_eq!(yard.send(who, "GET", path, "").await.status, 403, "{path}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_wrong_is_refused_with_a_reason() {
    let yard = Yard::new().await;
    let code = format!("resize@{DIGEST}");
    let with = |more: Value| {
        let mut all = json!({"runtime": "wasm", "code": code});
        let fields = more.as_object().unwrap().clone();
        all.as_object_mut().unwrap().extend(fields);
        all.to_string()
    };
    let image = |container: Value| json!({"runtime": "container", "container": container});
    for (more, reason) in [
        (json!({"cod": "x"}), "unknown field `cod`"),
        (json!({"runtime": "python"}), "unknown variant `python`"),
        (json!({"code": "resize:v1"}), "a tag could mean other code"),
        (json!({"code": "./resize.wasm"}), "with 64 digits"),
        (json!({"code": "resize@sha256:4b1d"}), "with 64 digits"),
        (
            json!({"code": format!("bank/{code}")}),
            "neither a name of your own",
        ),
        (
            json!({"code": format!("../bank/{code}")}),
            "neither a name of your own",
        ),
        (
            json!({"code": format!("goodshed:8070/shop/../bank/{code}")}),
            "neither a name",
        ),
        (json!({"timeout": "0s"}), "longer than zero"),
        (json!({"timeout": "soon"}), "timeout: "),
        (json!({"memory": "5GiB"}), "at most 4GiB"),
        (json!({"concurrency": 0}), "at least 1"),
        (json!({"env": {"A=B": "x"}}), "not a name for a variable"),
        // roundhouse would read its own key, and give it to the function.
        (
            json!({"env": {"A": "${file:/var/lib/roundhouse/identity.key}"}}),
            "the name of a variable",
        ),
        (json!({"env": {"A": "x${B"}}), "the name of a variable"),
        // These could spell the prefix of another tenant.
        (json!({"env": {"A": "${B__KEY}"}}), "without `__`"),
        (json!({"env": {"A": "${_KEY}"}}), "not starting with `_`"),
        (
            json!({"allow_http": ["https://${KEY}.example"]}),
            "only be used in env",
        ),
        (json!({"container": {}}), "only for `runtime: container`"),
        (image(json!({"user": "root"})), "unknown field `user`"),
        (image(json!({"volumes": ["/"]})), "unknown field `volumes`"),
        (
            image(json!({"port": 0})),
            "container.port: must be at least 1",
        ),
        (image(json!({"port": 99999})), "99999"),
        (
            image(json!({"per_instance": 0})),
            "container.per_instance: ",
        ),
        (image(json!({"max_waiting": 0})), "container.max_waiting: "),
        (
            image(json!({"idle_after": "0s"})),
            "container.idle_after: must be longer",
        ),
        (
            image(json!({"start_timeout": "x"})),
            "container.start_timeout: ",
        ),
        (
            json!({"runtime": "container", "memory": "8MiB"}),
            "at least 16MiB for a container",
        ),
        (
            json!({"runtime": "container", "env": {"PORT": "1"}}),
            "`PORT` is set from `container.port`",
        ),
        (
            json!({"runtime": "container", "env": {"a-b": "1"}}),
            "only have letters, digits and `_`",
        ),
    ] {
        let answer = yard.send(DEV, "PUT", RESIZE, &with(more.clone())).await;
        assert_eq!(answer.status, 400, "{more}");
        assert!(answer.text.contains(reason), "{more}: {}", answer.text);
        assert_eq!(answer.text.lines().count(), 1, "{}", answer.text);
    }
    let bad = "/v1/tenants/shop/function/resize-";
    assert_eq!(
        yard.send(DEV, "PUT", bad, &with(json!({}))).await.status,
        400
    );
    assert_eq!(yard.send(DEV, "GET", RESIZE, "").await.status, 404);
    // Names of variables stay names.
    let good = with(json!({"env": {"KEY": "Bearer ${API_KEY}"}, "memory": "4GiB"}));
    let put = yard.send(DEV, "PUT", RESIZE, &good).await;
    assert_eq!(put.status, 201, "{}", put.text);
    assert_eq!(put.json()["spec"]["env"]["KEY"], "Bearer ${API_KEY}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_can_name_only_variables_of_its_own() {
    let mut yard = Yard::new().await;
    let other = "stationmaster:my-shop:account/dev";
    yard.may(other, &["roundhouse:*"], "*:my-shop:*");
    yard.station.settled().await;
    let roundhouse = yard.roundhouse().await;
    let env = json!({"A": "${KEY}-${API_KEY}", "B": "$${KEY}", "C": "as it is"});
    let code = format!("resize@{DIGEST}");
    let fields = json!({"runtime": "wasm", "code": code, "env": env}).to_string();
    let path = "/v1/tenants/my-shop/function/resize";
    assert_eq!(yard.send(other, "PUT", path, &fields).await.status, 201);
    let start = std::time::Instant::now();
    while roundhouse.functions().is_empty() {
        assert!(start.elapsed().as_secs() < 20);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let held = &roundhouse.functions()["roundhouse:my-shop:function/resize"];
    let expected = json!({"A": "${TENANT_MY_SHOP__KEY}-${TENANT_MY_SHOP__API_KEY}",
        "B": "$${TENANT_MY_SHOP__KEY}", "C": "as it is"});
    assert_eq!(held["env"], expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_can_ask_that_nobody_else_was_faster() {
    let yard = Yard::new().await;
    let send = async |method: &str, read: &str, timeout: &str| {
        let mut headers = yard
            .station
            .identity(DEV)
            .headers(&component("signalbox").unwrap());
        headers.insert("if-match", read.parse().unwrap());
        yard.send_with(headers, method, RESIZE, &fields(timeout))
            .await
            .status
    };
    assert_eq!(send("PUT", "\"1\"", "3s").await, 412);
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    yard.send(DEV, "PUT", RESIZE, &fields("4s")).await;
    assert_eq!(send("PUT", "\"1\"", "5s").await, 412);
    assert_eq!(send("DELETE", "\"1\"", "5s").await, 412);
    assert_eq!(send("PUT", "\"2\"", "5s").await, 200);
    assert_eq!(send("DELETE", "\"3\"", "5s").await, 202);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_list_says_where_the_rest_is() {
    let yard = Yard::new().await;
    let mut all = 0;
    for number in 0..101 {
        let path = format!("/v1/tenants/shop/function/f{number}");
        assert_eq!(
            yard.send(DEV, "PUT", &path, &fields("3s")).await.status,
            201
        );
    }
    let mut next = Some("/v1/tenants/shop/changes".to_string());
    let mut pages = 0;
    while let Some(path) = next {
        let page = yard.send(DEV, "GET", &path, "").await;
        all += page.json().as_array().unwrap().len();
        pages += 1;
        let link = page.headers.get("link").map(|link| link.to_str().unwrap());
        next = link.map(|link| link[1..].split('>').next().unwrap().to_string());
    }
    assert_eq!((all, pages), (101, 2));
    // Those of functions work the same way, from any name.
    let some = yard
        .send(DEV, "GET", "/v1/tenants/shop/function?after=f98", "")
        .await;
    assert_eq!(some.json()[0]["name"], "roundhouse:shop:function/f99");
    assert_eq!(some.json().as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_holds_only_what_is_of_its_tenant() {
    let mut yard = Yard::new().await;
    // One that sorts after `shop`, so that a list that did not stop there would show it.
    let other = "stationmaster:zoo:account/dev";
    yard.may(other, &["roundhouse:*"], "*:zoo:*");
    yard.station.settled().await;
    let far = "/v1/tenants/zoo/function/feed";
    assert_eq!(
        yard.send(other, "PUT", far, &fields("3s")).await.status,
        201
    );
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    let list = yard.send(DEV, "GET", "/v1/tenants/shop/function", "").await;
    assert_eq!(list.json().as_array().unwrap().len(), 1, "{}", list.text);
    assert_eq!(list.json()[0]["name"], NAME);
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_restore_what_components_said_is_forgotten() {
    let mut yard = Yard::new().await;
    let roundhouse = yard.roundhouse().await;
    yard.send(DEV, "PUT", RESIZE, &fields("3s")).await;
    yard.until(RESIZE, "live").await;
    drop(roundhouse);
    yard.stop().await;
    // What `signalbox restored` does.
    store(&yard.storage()).unwrap().renew().unwrap();
    yard.start().await;
    let status = yard.send(DEV, "GET", RESIZE, "").await.json()["status"].clone();
    let expected = json!({"state": "pending", "reason": "roundhouse is not connected"});
    assert_eq!(status, expected);
}
