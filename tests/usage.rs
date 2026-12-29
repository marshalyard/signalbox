//! What tenants used, from what components count to what is kept and shown.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Yard, DEV, OPS};
use serde_json::{json, Value};
use signalbox::state::store;
use telegraph::connection::{Total, Usage, Used};

const SHOP: &str = "/v1/tenants/shop/usage";
const READ: &str = "signalbox:ReadUsage";

fn used(run: &str, measure: &str, number: u64) -> Used {
    Used {
        run: run.into(),
        total: Total {
            tenant: "shop".into(),
            resource: "function/resize".into(),
            measure: measure.into(),
            number,
        },
    }
}

/// The calls of `shop` over the `days` up to `today`.
fn calls(folder: &Path, days: u32, today: &str) -> u64 {
    let kept = store(folder).unwrap().used("shop", days, today).unwrap();
    kept.iter()
        .filter(|(_, measure, _)| measure == "calls")
        .map(|(_, _, number)| number)
        .sum()
}

fn count(folder: &Path, component: &str, run: &str, number: u64, today: &str) {
    let mut store = store(folder).unwrap();
    store
        .count(component, &[used(run, "calls", number)], today)
        .unwrap();
}

#[test]
fn a_total_counts_once_whatever_is_restarted() {
    let folder = tempfile::tempdir().unwrap();
    let at = folder.path();
    let day = "2026-03-10";
    count(at, "roundhouse", "a", 5, day);
    // Each is a new signalbox on the same file.
    count(at, "roundhouse", "a", 5, day);
    assert_eq!(calls(at, 1, day), 5);
    count(at, "roundhouse", "a", 8, day);
    assert_eq!(calls(at, 1, day), 8);
    // One that is older than what was seen adds nothing.
    count(at, "roundhouse", "a", 6, day);
    count(at, "roundhouse", "a", 8, day);
    assert_eq!(calls(at, 1, day), 8);
    // A new run starts from zero.
    count(at, "roundhouse", "b", 2, day);
    assert_eq!(calls(at, 1, day), 10);
}

#[test]
fn what_is_added_belongs_to_its_day_and_stays_for_ninety() {
    let folder = tempfile::tempdir().unwrap();
    let at = folder.path();
    count(at, "roundhouse", "a", 5, "2026-03-10");
    count(at, "roundhouse", "a", 7, "2026-03-11");
    assert_eq!(calls(at, 1, "2026-03-11"), 2);
    assert_eq!(calls(at, 2, "2026-03-11"), 7);
    // The 10th is the 90th day, counting itself.
    count(at, "roundhouse", "a", 8, "2026-06-07");
    assert_eq!(calls(at, 90, "2026-06-07"), 8);
    // A day later it is gone, and a run that still reports is not counted anew.
    count(at, "roundhouse", "a", 9, "2026-06-08");
    assert_eq!(calls(at, 90, "2026-06-08"), 4);
}

#[test]
fn a_database_from_before_usage_is_taken_over() {
    let folder = tempfile::tempdir().unwrap();
    let at = folder.path();
    let identity = store(at).unwrap().identity().unwrap();
    let db = rusqlite::Connection::open(at.join("signalbox.db")).unwrap();
    db.execute_batch("DROP TABLE usage; DROP TABLE runs; PRAGMA user_version = 1;")
        .unwrap();
    drop(db);
    count(at, "roundhouse", "a", 5, "2026-03-10");
    assert_eq!(calls(at, 1, "2026-03-10"), 5);
    assert_eq!(store(at).unwrap().identity().unwrap(), identity);
}

/// Waits until `shop` has used this.
async fn until(yard: &Yard, expected: Value) {
    let start = Instant::now();
    loop {
        let now = yard.send(DEV, "GET", SHOP, "").await;
        assert_eq!(now.status, 200, "{}", now.text);
        if now.json() == expected {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{}", now.text);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn reading() -> Yard {
    let mut yard = Yard::new().await;
    yard.may(DEV, &[READ], "signalbox:shop:usage");
    yard.station.settled().await;
    yard
}

#[tokio::test(flavor = "multi_thread")]
async fn what_components_count_is_shown_and_counted_once() {
    let mut yard = reading().await;
    let usage = Usage::default();
    usage.add("shop", "function/resize", "calls", 2);
    let roundhouse = yard.roundhouse_counting(&usage).await;
    let calls = |n| json!([{"resource": "function/resize", "used": {"calls": n}}]);
    until(&yard, calls(2)).await;
    usage.add("shop", "function/resize", "calls", 3);
    until(&yard, calls(5)).await;

    // signalbox starts again, and is sent everything anew.
    yard.stop().await;
    yard.start().await;
    yard.station.settled().await;
    usage.add("shop", "function/resize", "calls", 1);
    until(&yard, calls(6)).await;
    drop(roundhouse);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_component_counts_only_what_is_its_own() {
    let yard = reading().await;
    let usage = Usage::default();
    // pointsman's
    usage.add("shop", "subscription/orders", "delivered", 9);
    usage.add("shop", "", "received", 9);
    // Nobody's
    usage.add("shop", "function/resize", "stolen", 9);
    usage.add("shop", "function/Not a name", "calls", 9);
    usage.add("shop", "function/resize", "calls", 1);
    let _roundhouse = yard.roundhouse_counting(&usage).await;
    let theirs = Usage::default();
    theirs.add("shop", "function/resize", "calls", 9);
    theirs.add("shop", "", "received", 4);
    let _pointsman = yard.pointsman_counting(&theirs).await;
    until(
        &yard,
        json!([{"resource": "", "used": {"received": 4}},
               {"resource": "function/resize", "used": {"calls": 1}}]),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_is_read_only_by_who_may() {
    let mut yard = Yard::new().await;
    // May do all with functions, and nothing with usage.
    assert_eq!(yard.send(DEV, "GET", SHOP, "").await.status, 403);
    // Seeing how components are does not show what tenants did.
    yard.may(OPS, &["signalbox:ReadComponent"], "*::*");
    yard.may(DEV, &[READ], "signalbox:shop:usage");
    yard.station.settled().await;
    assert_eq!(yard.send(OPS, "GET", SHOP, "").await.status, 403);
    assert_eq!(yard.send(DEV, "GET", SHOP, "").await.status, 200);
    let other = "/v1/tenants/other/usage";
    assert_eq!(yard.send(DEV, "GET", other, "").await.status, 403);
    for query in ["days=0", "days=91", "days=x", "after=a", "days=1&days=2"] {
        let path = format!("{SHOP}?{query}");
        let status = yard.send(DEV, "GET", &path, "").await.status;
        assert_eq!(status, 400, "{query}");
    }
    assert_eq!(yard.send(DEV, "DELETE", SHOP, "").await.status, 405);
}
