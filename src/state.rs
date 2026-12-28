//! Everything that signalbox can be asked for, by callers that are known already.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use http::StatusCode;
use serde_json::{json, Value};
use telegraph::access::Ask;
use telegraph::connection::{Claim, Feed, Id, Item, Refusal, Times};
use telegraph::guard::{component, item_id, Guard};
use telegraph::identity::Name;
use telegraph::server::{answer, Reply};
use telegraph::tenant::check_name;

use crate::function::Function;
use crate::metrics::Counts;
use crate::store::{Reported, Store, Thing};

/// The components that are told what to run.
const COMPONENTS: [&str; 1] = ["roundhouse"];
const FUNCTION: &str = "function";
/// The most things, and the most changes, that are given at once.
const THINGS: usize = 1000;
const CHANGES: usize = 100;

/// Some of what was asked for, and from where to go on if there is more.
pub type Page = (Value, Option<String>);

pub struct State {
    pub guard: Guard,
    /// Where roundhouse finds the code of tenants.
    registry: String,
    /// What each component should hold.
    feeds: BTreeMap<&'static str, Feed>,
    /// Held while something changes, so that components are told in the order of the revisions.
    all: Mutex<All>,
}

struct All {
    store: Store,
    /// All that is in the store.
    things: BTreeMap<Name, Thing>,
    reported: BTreeMap<&'static str, Reported>,
}

fn refuse(status: StatusCode, problem: impl AsRef<str>) -> Reply {
    answer(status, problem.as_ref())
}

/// It is our fault. The reason is for the log.
pub fn failed(problem: impl std::fmt::Display) -> Reply {
    eprintln!("error: {problem}");
    answer(StatusCode::INTERNAL_SERVER_ERROR, "it failed")
}

fn missing() -> Reply {
    refuse(StatusCode::NOT_FOUND, "there is no such thing")
}

fn wrong(problem: impl AsRef<str>) -> Reply {
    refuse(StatusCode::BAD_REQUEST, problem)
}

/// What a function is called everywhere. roundhouse owns functions, although they are kept here.
fn function(tenant: &str, own: &str) -> Result<Name, Reply> {
    let name = format!("roundhouse:{tenant}:{FUNCTION}/{own}");
    name.parse().map_err(|problem: String| wrong(problem))
}

fn item(name: &Name, thing: &Thing) -> Item {
    Item {
        id: item_id(name),
        revision: thing.revision,
        spec: thing.item.clone(),
    }
}

impl State {
    pub fn open(
        mut store: Store,
        guard: Guard,
        registry: &str,
        times: Times,
    ) -> Result<Self, String> {
        let mut things = store.things()?;
        for (name, thing) in things.iter_mut().filter(|(_, thing)| !thing.draining) {
            // The registry moved. That is a change like any other, or no component would see it.
            let item = thing.spec.item(registry, name.tenant());
            if item != thing.item {
                let after = Some((thing.spec.clone(), item));
                *thing = store.save("the config of signalbox", name, Some(thing), after)?;
            }
        }
        let (mut feeds, mut reported) = (BTreeMap::new(), BTreeMap::new());
        for own in COMPONENTS {
            let now = Claim {
                identity: store.identity()?,
                revision: store.revision()?,
            };
            let its_own =
                |(name, thing): &(&Name, &Thing)| name.component() == own && !thing.draining;
            let items = things.iter().filter(its_own);
            let items = items.map(|(name, thing)| item(name, thing)).collect();
            let key = guard.identity().key.clone();
            feeds.insert(own, Feed::new(component(own)?, key, now, items, times));
            if let Some(last) = store.reported(own)? {
                reported.insert(own, last);
            }
        }
        Ok(Self {
            guard,
            registry: registry.into(),
            feeds,
            all: Mutex::new(All {
                store,
                things,
                reported,
            }),
        })
    }

    fn all(&self) -> MutexGuard<'_, All> {
        // What is in memory changes only after the store has.
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn allowed(&self, caller: &Name, action: &str, resource: &Name) -> Result<(), Reply> {
        let ask = Ask {
            caller,
            action,
            resource,
            facts: &[],
        };
        self.guard.allow(&ask, None)
    }

    /// What this caller should hold, if it is a component.
    pub fn feed(&self, caller: &Name) -> Option<&Feed> {
        let mut all = self.feeds.iter();
        let its_own = |own: &str| component(own).is_ok_and(|name| name == *caller);
        all.find_map(|(own, feed)| its_own(own).then_some(feed))
    }

    /// Makes or replaces a function. Says whether it is new, and what is there now. `check` looks at the
    /// revision of what was there.
    pub fn put(
        &self,
        caller: &Name,
        tenant: &str,
        own: &str,
        fields: &[u8],
        check: impl FnOnce(Option<u64>) -> Result<(), Reply>,
    ) -> Result<(bool, Value), Reply> {
        let name = function(tenant, own)?;
        self.allowed(caller, "roundhouse:PutFunction", &name)?;
        // Both become a part of an address.
        check_name(own).map_err(wrong)?;
        check_name(tenant).map_err(|problem| wrong(format!("tenant: {problem}")))?;
        let spec = Function::read(fields).map_err(wrong)?;
        let mut all = self.all();
        let All { store, things, .. } = &mut *all;
        let before = things.get(&name);
        let there = before.filter(|thing| !thing.draining);
        check(there.map(|thing| thing.revision))?;
        let is_new = there.is_none();
        if there.is_none_or(|thing| thing.spec != spec) {
            let item = spec.item(&self.registry, tenant);
            let saved = store.save(caller.as_str(), &name, before, Some((spec, item)));
            let thing = saved.map_err(failed)?;
            self.feeds[name.component()]
                .set(self::item(&name, &thing))
                .map_err(failed)?;
            things.insert(name.clone(), thing);
        }
        Ok((is_new, self.show(&all, &name).ok_or_else(missing)?))
    }

    /// Has a function deleted. It is there until its component has let go of it.
    pub fn delete(
        &self,
        caller: &Name,
        tenant: &str,
        own: &str,
        check: impl FnOnce(Option<u64>) -> Result<(), Reply>,
    ) -> Result<Value, Reply> {
        let name = function(tenant, own)?;
        self.allowed(caller, "roundhouse:DeleteFunction", &name)?;
        let mut all = self.all();
        let All { store, things, .. } = &mut *all;
        let thing = things.get_mut(&name).ok_or_else(missing)?;
        check(Some(thing.revision))?;
        if !thing.draining {
            let saved = store.save(caller.as_str(), &name, Some(thing), None);
            let gone = saved.map_err(failed)?;
            self.feeds[name.component()]
                .remove(&item_id(&name), gone.revision)
                .map_err(failed)?;
            *thing = gone;
        }
        self.show(&all, &name).ok_or_else(missing)
    }

    pub fn get(&self, caller: &Name, tenant: &str, own: &str) -> Result<Value, Reply> {
        let name = function(tenant, own)?;
        self.allowed(caller, "roundhouse:ReadFunction", &name)?;
        self.show(&self.all(), &name).ok_or_else(missing)
    }

    /// The functions of a tenant that come after the one called `after`.
    pub fn list(&self, caller: &Name, tenant: &str, after: &str) -> Result<Page, Reply> {
        let whole = format!("roundhouse:{tenant}:{FUNCTION}");
        let whole: Name = whole.parse().map_err(|problem: String| wrong(problem))?;
        self.allowed(caller, "roundhouse:ReadFunction", &whole)?;
        let start = match after {
            "" => Bound::Excluded(whole.clone()),
            after => Bound::Excluded(function(tenant, after)?),
        };
        let all = self.all();
        let same = |name: &&Name| name.tenant() == tenant && name.kind() == FUNCTION;
        let mut names = all.things.range((start, Bound::Unbounded));
        let mut names = names.by_ref().map(|(name, _)| name).take_while(same);
        let some: Vec<&Name> = names.by_ref().take(THINGS).collect();
        let last = some
            .last()
            .and_then(|name| name.as_str().rsplit('/').next());
        let more = names.next().and(last).map(String::from);
        let shown = some.iter().filter_map(|name| self.show(&all, name));
        Ok((shown.collect(), more))
    }

    /// Who changed what in a tenant.
    pub fn changes(&self, caller: &Name, tenant: &str, after: u64) -> Result<Page, Reply> {
        let record = format!("signalbox:{tenant}:changes");
        let record: Name = record.parse().map_err(|problem: String| wrong(problem))?;
        self.allowed(caller, "signalbox:ReadChanges", &record)?;
        let some = self.all().store.changes(tenant, after, CHANGES + 1);
        let mut some = some.map_err(failed)?;
        let is_more = some.len() > CHANGES;
        some.truncate(CHANGES);
        let last = some.last().map(|change| change.revision.to_string());
        Ok((json!(some), last.filter(|_| is_more)))
    }

    fn of_component(&self, caller: &Name, action: &str, own: &str) -> Result<&Feed, Reply> {
        let name = format!("signalbox::component/{own}");
        let name: Name = name.parse().map_err(|problem: String| wrong(problem))?;
        self.allowed(caller, action, &name)?;
        self.feeds.get(own).ok_or_else(missing)
    }

    pub fn component(&self, caller: &Name, own: &str) -> Result<Value, Reply> {
        let feed = self.of_component(caller, "signalbox:ReadComponent", own)?;
        Ok(self.show_component(own, feed))
    }

    pub fn components(&self, caller: &Name) -> Result<Value, Reply> {
        let whole: Result<Name, String> = "signalbox::component".parse();
        self.allowed(caller, "signalbox:ReadComponent", &whole.map_err(failed)?)?;
        let all = self.feeds.iter();
        Ok(all
            .map(|(own, feed)| self.show_component(own, feed))
            .collect())
    }

    fn show_component(&self, own: &str, feed: &Feed) -> Value {
        let seen = feed.seen();
        let mut status = json!({"connected": seen.connected,
            // It changes nothing until an operator accepts that this is another database.
            "waits_for_accept": seen.mismatch.is_some()});
        if let Some(last) = self.all().reported.get(own) {
            status["revision"] = json!(last.revision);
            status["refused"] = json!(last.refused);
            status["working"] = json!(last.working);
            status["since"] = json!(last.since);
        }
        json!({"name": format!("signalbox::component/{own}"), "status": status})
    }

    /// Lets a component take what is here, although it holds the state of another database, such as from
    /// before a backup was restored.
    pub fn accept(&self, caller: &Name, own: &str) -> Result<Value, Reply> {
        let feed = self.of_component(caller, "signalbox:AcceptComponent", own)?;
        if !feed.accept() {
            let problem = "the component does not wait for this";
            return Err(refuse(StatusCode::CONFLICT, problem));
        }
        Ok(self.show_component(own, feed))
    }

    fn show(&self, all: &All, name: &Name) -> Option<Value> {
        let thing = all.things.get(name)?;
        let status = self.status(all, name, thing);
        Some(
            json!({"name": name, "revision": thing.revision, "spec": thing.spec,
            "status": status}),
        )
    }

    /// What became of a thing.
    fn status(&self, all: &All, name: &Name, thing: &Thing) -> Value {
        let own = name.component();
        let seen = self.feeds[own].seen();
        let away = if seen.mismatch.is_some() {
            Some(format!(
                "{own} holds the state of another signalbox, and waits until that is accepted"
            ))
        } else {
            (!seen.connected).then(|| format!("{own} is not connected"))
        };
        // A report from before the change says nothing about it.
        let last = all.reported.get(own);
        let last = last.filter(|last| last.revision >= thing.revision);
        let id = item_id(name);
        let said =
            last.map(
                |last| match (reason(&last.refused, &id), reason(&last.working, &id)) {
                    (Some(why), _) => ("refused", Some(format!("{own}: {why}"))),
                    (None, Some(why)) => ("pending", Some(format!("{own}: {why}"))),
                    (None, None) => ("live", None),
                },
            );
        let (state, why) = match (said, away) {
            (said, away) if thing.draining => ("draining", away.or(said.and_then(|(_, why)| why))),
            (None, Some(away)) => ("pending", Some(away)),
            (None, None) => ("pending", Some(format!("{own} has not answered yet"))),
            (Some((state, _)), Some(away)) => {
                let since = last.map(|last| &last.since);
                return json!({"state": "unknown", "reason": away, "last": state, "since": since});
            }
            (Some(said), None) => said,
        };
        let mut status = json!({"state": state});
        if let Some(why) = why {
            status["reason"] = why.into();
        }
        status
    }

    /// Takes in what a component has reported, whenever it does. Never returns.
    pub async fn listen(self: Arc<Self>) {
        let mut all = tokio::task::JoinSet::new();
        for (own, feed) in &self.feeds {
            let (own, mut heard, state) = (*own, feed.heard(), self.clone());
            all.spawn(async move {
                loop {
                    let state = state.clone();
                    let work = tokio::task::spawn_blocking(move || state.heard(own));
                    if let Ok(Err(problem)) = work.await {
                        eprintln!("error: {problem}");
                    }
                    if heard.changed().await.is_err() {
                        return;
                    }
                }
            });
        }
        while all.join_next().await.is_some() {}
    }

    fn heard(&self, own: &'static str) -> Result<(), String> {
        let mut all = self.all();
        let seen = self.feeds[own].seen();
        let Some(revision) = seen.revision else {
            return Ok(());
        };
        let All {
            store,
            things,
            reported,
        } = &mut *all;
        // Most reports say the same as the last, and writing each would wear the disk.
        let is_same = reported.get(own).is_some_and(|last| {
            last.revision == revision
                && last.refused == seen.refused
                && last.working == seen.working
        });
        if !is_same {
            let last = store.report(own, revision, seen.refused, seen.working)?;
            reported.insert(own, last);
        }
        let Some(last) = reported.get(own) else {
            return Ok(());
        };
        let has_drained = |(name, thing): &(&Name, &Thing)| {
            let id = item_id(name);
            let is_held = reason(&last.refused, &id)
                .or(reason(&last.working, &id))
                .is_some();
            thing.draining && name.component() == own && thing.revision <= revision && !is_held
        };
        let gone: Vec<Name> = things
            .iter()
            .filter(has_drained)
            .map(|(n, _)| n.clone())
            .collect();
        for name in gone {
            store.forget(&name)?;
            things.remove(&name);
        }
        Ok(())
    }

    /// Ends all connections. Needed before the server can stop.
    pub fn close(&self) {
        for feed in self.feeds.values() {
            feed.close();
        }
    }

    pub fn counts(&self) -> Counts {
        let all = self.all();
        let components = self.feeds.iter();
        Counts {
            functions: all.things.values().filter(|thing| !thing.draining).count(),
            revision: all.store.revision().unwrap_or(0),
            components: components
                .map(|(own, feed)| (*own, feed.seen().connected))
                .collect(),
        }
    }
}

fn reason<'a>(all: &'a [Refusal], id: &Id) -> Option<&'a str> {
    let found = all.iter().find(|refusal| refusal.id == *id);
    found.map(|refusal| refusal.reason.as_str())
}

/// Opens what is kept in `directory`.
pub fn store(directory: &Path) -> Result<Store, String> {
    std::fs::create_dir_all(directory)
        .map_err(|problem| format!("{}: {problem}", directory.display()))?;
    Store::open(directory)
}
