//! Which of the totals that a component reports are its to count.

use telegraph::connection::{Total, Used};
use telegraph::tenant::check_name;

/// The most that is believed of one total. Sums of many days of it still fit.
const MOST: u64 = 1 << 53;

/// The measures that a component has of one kind of resource. No kind is for the tenant as a whole.
fn measures(component: &str, kind: &str) -> &'static [&'static str] {
    match (component, kind) {
        ("roundhouse", "function") => &["calls", "failed", "throttled", "run_ms"],
        ("pointsman", "subscription") => &["delivered", "failed_attempts", "dead_lettered"],
        ("pointsman", "") => &["received"],
        _ => &[],
    }
}

/// Those of `used` that `component` may count. The tenant is taken as it says, as it is trusted to
/// run that tenant's code.
pub fn accepted(component: &str, used: Vec<Used>) -> Vec<Used> {
    let is_its_own = |total: &Total| {
        let (kind, name) = match total.resource.split_once('/') {
            Some((kind, name)) => (kind, Some(name)),
            None => ("", None),
        };
        let is_named = match name {
            Some(name) => check_name(name).is_ok(),
            None => total.resource.is_empty(),
        };
        is_named
            && check_name(&total.tenant).is_ok()
            && measures(component, kind).contains(&total.measure.as_str())
    };
    let accepted = used.into_iter().filter_map(|mut one| {
        one.total.number = one.total.number.min(MOST);
        (one.run.len() <= 64 && is_its_own(&one.total)).then_some(one)
    });
    accepted.collect()
}
