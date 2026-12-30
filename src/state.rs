//! Everything that signalbox can be asked for, by callers that are known already.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::StatusCode;
use serde_json::{json, Value};
use telegraph::access::Ask;
use telegraph::connection::{Claim, Feed, Id, Item, Refusal, Times};
use telegraph::deletion::Deletions;
use telegraph::guard::{component, item_id, Guard};
use telegraph::identity::Name;
use telegraph::server::{answer, Reply};
use telegraph::tenant::{check_name, DEFAULT};

use crate::function::Function;
use crate::health::{said, Watch};
use crate::metrics::Counts;
use crate::store::{Reported, Spec, Store, Thing};
use crate::subscription::Subscription;
use crate::usage::accepted;

/// The components that are told what to run.
const COMPONENTS: [&str; 2] = ["roundhouse", "pointsman"];
const FUNCTION: &str = "function";
const SUBSCRIPTION: &str = "subscription";
/// The most things, and the most changes, that are given at once.
const THINGS: usize = 1000;
const CHANGES: usize = 100;

/// Some of what was asked for, and from where to go on if there is more.
pub type Page = (Value, Option<String>);

pub struct State {
    pub guard: Guard,
    /// Where roundhouse finds the code of tenants.
    registry: String,
    /// Where pointsman reaches roundhouse.
    roundhouse: String,
    /// What each component should hold.
    feeds: BTreeMap<&'static str, Feed>,
    watch: Watch,
    /// The tenants that stationmaster says were deleted.
    deletions: Deletions,
    /// Between two looks at how the components are.
    every: Duration,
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

/// The component that owns a kind, as in names and permissions, and the word for it in actions.
fn owner(kind: &str) -> (&'static str, &'static str) {
    match kind {
        SUBSCRIPTION => ("pointsman", "Subscription"),
        _ => ("roundhouse", "Function"),
    }
}

/// What a thing is called everywhere. Its component owns it, although it is kept here.
fn thing_name(kind: &str, tenant: &str, own: &str) -> Result<Name, Reply> {
    let name = format!("{}:{tenant}:{kind}/{own}", owner(kind).0);
    name.parse().map_err(|problem: String| wrong(problem))
}

fn function(tenant: &str, own: &str) -> Result<Name, Reply> {
    thing_name(FUNCTION, tenant, own)
}

fn own_name(name: &Name) -> &str {
    name.as_str().rsplit('/').next().unwrap_or_default()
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
        roundhouse: &str,
        times: Times,
    ) -> Result<Self, String> {
        let mut things = store.things()?;
        for (name, thing) in things.iter_mut().filter(|(_, thing)| !thing.draining) {
            // The registry moved. That is a change like any other, or no component would see it.
            let Spec::Function(spec) = &thing.spec else {
                continue;
            };
            let item = spec.item(registry, name.tenant());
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
            let its_own = |(name, thing): &(&Name, &Thing)| {
                name.component() == own && !thing.draining && !thing.item.is_null()
            };
            let items = things.iter().filter(its_own);
            let items = items.map(|(name, thing)| item(name, thing)).collect();
            let key = guard.identity().key.clone();
            feeds.insert(own, Feed::new(component(own)?, key, now, items, times));
            if let Some(last) = store.reported(own)? {
                reported.insert(own, last);
            }
        }
        let state = Self {
            guard,
            registry: registry.into(),
            roundhouse: roundhouse.trim_end_matches('/').into(),
            feeds,
            watch: Watch::new(&[])?,
            deletions: Deletions::default(),
            every: times.heartbeat,
            all: Mutex::new(All {
                store,
                things,
                reported,
            }),
        };
        // What roundhouse has said before may let something go now.
        state.release(&mut state.all())?;
        Ok(state)
    }

    /// Also shows how these are, by asking their `/readyz`: each a component, and where it is.
    pub fn asking(mut self, those: &[(&'static str, &str)]) -> Result<Self, String> {
        self.watch = Watch::new(those)?;
        Ok(self)
    }

    /// Removes what a tenant had, when stationmaster says through these that it was deleted.
    pub fn removing(mut self, deletions: Deletions) -> Self {
        self.deletions = deletions;
        self
    }

    /// Removes what is left of a deleted tenant, and says whether that is nothing. Its functions are
    /// deleted once no subscription is left, so that no event is sent to one that has gone.
    fn remove_tenant(&self, tenant: &str) -> Result<bool, String> {
        let who = "the deletion of the tenant";
        let mut all = self.all();
        for kind in [SUBSCRIPTION, FUNCTION] {
            let its = |name: &Name| name.tenant() == tenant && name.kind() == kind;
            let there = all.things.iter();
            let there = there.filter(|(name, thing)| its(name) && !thing.draining);
            let names: Vec<Name> = there.map(|(name, _)| name.clone()).collect();
            for name in names {
                self.drop_thing(&mut all, who, &name)?;
            }
            if all.things.keys().any(its) {
                return Ok(false);
            }
        }
        all.store.forget_tenant(tenant)?;
        Ok(true)
    }

    /// Where a function of this tenant is called.
    fn url(&self, tenant: &str, function: &str) -> String {
        match tenant {
            DEFAULT => format!("{}/functions/{function}", self.roundhouse),
            _ => format!("{}/tenants/{tenant}/functions/{function}", self.roundhouse),
        }
    }

    /// Whether pointsman may be told this: roundhouse has the function, or pointsman delivers to it
    /// already.
    fn may_go(&self, all: &All, tenant: &str, spec: &Subscription, held: &Value) -> bool {
        if held["url"] == self.url(tenant, &spec.to) {
            return true;
        }
        let Ok(name) = function(tenant, &spec.to) else {
            return false;
        };
        let Some(thing) = all.things.get(&name).filter(|thing| !thing.draining) else {
            return false;
        };
        let id = item_id(&name);
        all.reported.get(name.component()).is_some_and(|last| {
            last.revision >= thing.revision
                && reason(&last.refused, &id).is_none()
                && reason(&last.working, &id).is_none()
        })
    }

    /// Tells pointsman of the subscriptions that were held back and need not be any more.
    fn release(&self, all: &mut All) -> Result<(), String> {
        let waiting = all.things.iter().filter_map(|(name, thing)| {
            let Spec::Subscription(spec) = &thing.spec else {
                return None;
            };
            let item = spec.item(&self.url(name.tenant(), &spec.to));
            let goes = !thing.draining
                && item != thing.item
                && self.may_go(all, name.tenant(), spec, &thing.item);
            goes.then(|| (name.clone(), item))
        });
        for (name, item) in waiting.collect::<Vec<_>>() {
            let before = all.things.get(&name);
            let spec = before.map(|thing| thing.spec.clone());
            let after = spec.map(|spec| (spec, item));
            let thing = all.store.save("signalbox", &name, before, after)?;
            self.feeds[name.component()].set(self::item(&name, &thing))?;
            all.things.insert(name, thing);
        }
        Ok(())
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

    /// Makes or replaces a thing. Says whether it is new, and what is there now. `check` looks at the
    /// revision of what was there.
    pub fn put(
        &self,
        caller: &Name,
        kind: &str,
        tenant: &str,
        own: &str,
        fields: &[u8],
        check: impl FnOnce(Option<u64>) -> Result<(), Reply>,
    ) -> Result<(bool, Value), Reply> {
        let name = thing_name(kind, tenant, own)?;
        let (component, word) = owner(kind);
        self.allowed(caller, &format!("{component}:Put{word}"), &name)?;
        // Both become a part of an address.
        check_name(own).map_err(wrong)?;
        check_name(tenant).map_err(|problem| wrong(format!("tenant: {problem}")))?;
        let spec = match kind {
            SUBSCRIPTION => {
                let spec = Subscription::read(fields).map_err(wrong)?;
                // Or one could have a function called that they may not call.
                let target = function(tenant, &spec.to)?;
                self.allowed(caller, "roundhouse:CallFunction", &target)?;
                Spec::Subscription(spec)
            }
            _ => Spec::Function(Function::read(fields).map_err(wrong)?),
        };
        let mut all = self.all();
        if self.deletions.is_deleted(tenant) {
            let problem = format!("tenant `{tenant}` was deleted");
            return Err(refuse(StatusCode::CONFLICT, problem));
        }
        let before = all.things.get(&name);
        let there = before.filter(|thing| !thing.draining);
        check(there.map(|thing| thing.revision))?;
        let is_new = there.is_none();
        if there.is_none_or(|thing| thing.spec != spec) {
            let held = before.map_or(Value::Null, |thing| thing.item.clone());
            let item = match &spec {
                Spec::Function(spec) => spec.item(&self.registry, tenant),
                Spec::Subscription(spec) => {
                    let target = all.things.get(&function(tenant, &spec.to)?);
                    if target.is_none_or(|thing| thing.draining) {
                        let to = &spec.to;
                        let problem = format!("there is no function `{to}` in tenant `{tenant}`");
                        return Err(wrong(problem));
                    }
                    if self.may_go(&all, tenant, spec, &held) {
                        spec.item(&self.url(tenant, &spec.to))
                    } else {
                        // pointsman keeps what it has until then.
                        held.clone()
                    }
                }
            };
            let before = all.things.get(&name).cloned();
            let after = Some((spec, item));
            let saved = all
                .store
                .save(caller.as_str(), &name, before.as_ref(), after);
            let thing = saved.map_err(failed)?;
            // Also what it had before, when it is to keep that for now: it then knows of this change.
            if !thing.item.is_null() {
                self.feeds[name.component()]
                    .set(self::item(&name, &thing))
                    .map_err(failed)?;
            }
            all.things.insert(name.clone(), thing);
        }
        Ok((is_new, self.show(&all, &name).ok_or_else(missing)?))
    }

    /// Has a thing deleted. It is there until its component has let go of it.
    pub fn delete(
        &self,
        caller: &Name,
        kind: &str,
        tenant: &str,
        own: &str,
        check: impl FnOnce(Option<u64>) -> Result<(), Reply>,
    ) -> Result<Value, Reply> {
        let name = thing_name(kind, tenant, own)?;
        let (component, word) = owner(kind);
        self.allowed(caller, &format!("{component}:Delete{word}"), &name)?;
        let mut all = self.all();
        let thing = all.things.get(&name).cloned().ok_or_else(missing)?;
        check(Some(thing.revision))?;
        if kind == FUNCTION {
            if let Some(by) = self.subscribed(&all, tenant, own) {
                let problem = format!("subscription/{by} delivers to it; delete that first");
                return Err(refuse(StatusCode::CONFLICT, problem));
            }
        }
        if !thing.draining {
            let gone = self.drop_thing(&mut all, caller.as_str(), &name);
            return gone.map_err(failed)?.ok_or_else(missing);
        }
        self.show(&all, &name).ok_or_else(missing)
    }

    /// Deletes a thing that is there, and shows it as it was then.
    fn drop_thing(&self, all: &mut All, who: &str, name: &Name) -> Result<Option<Value>, String> {
        let Some(thing) = all.things.get(name).cloned() else {
            return Ok(None);
        };
        let gone = all.store.save(who, name, Some(&thing), None)?;
        let is_held = !gone.item.is_null();
        if is_held {
            self.feeds[name.component()].remove(&item_id(name), gone.revision)?;
        }
        all.things.insert(name.clone(), gone);
        let shown = self.show(all, name);
        // Its component never heard of it, so there is nothing to wait for.
        if !is_held {
            all.store.forget(name)?;
            all.things.remove(name);
        }
        Ok(shown)
    }

    /// A subscription that names this function, or still delivers to it.
    fn subscribed(&self, all: &All, tenant: &str, function: &str) -> Option<String> {
        let url = self.url(tenant, function);
        let found = all.things.iter().find(|(name, thing)| {
            let Spec::Subscription(spec) = &thing.spec else {
                return false;
            };
            name.tenant() == tenant && (spec.to == function || thing.item["url"] == url)
        });
        found.map(|(name, _)| own_name(name).to_string())
    }

    pub fn get(&self, caller: &Name, kind: &str, tenant: &str, own: &str) -> Result<Value, Reply> {
        let name = thing_name(kind, tenant, own)?;
        let (component, word) = owner(kind);
        self.allowed(caller, &format!("{component}:Read{word}"), &name)?;
        self.show(&self.all(), &name).ok_or_else(missing)
    }

    /// The things of one kind in a tenant that come after the one called `after`.
    pub fn list(
        &self,
        caller: &Name,
        kind: &str,
        tenant: &str,
        after: &str,
    ) -> Result<Page, Reply> {
        let (component, word) = owner(kind);
        let whole = format!("{component}:{tenant}:{kind}");
        let whole: Name = whole.parse().map_err(|problem: String| wrong(problem))?;
        self.allowed(caller, &format!("{component}:Read{word}"), &whole)?;
        let start = match after {
            "" => Bound::Excluded(whole.clone()),
            after => Bound::Excluded(thing_name(kind, tenant, after)?),
        };
        let all = self.all();
        let same = |name: &&Name| {
            name.component() == component && name.tenant() == tenant && name.kind() == kind
        };
        let mut names = all.things.range((start, Bound::Unbounded));
        let mut names = names.by_ref().map(|(name, _)| name).take_while(same);
        let some: Vec<&Name> = names.by_ref().take(THINGS).collect();
        let last = some.last().map(|name| own_name(name));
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

    /// What a tenant used over the last `days`, with today.
    pub fn usage(&self, caller: &Name, tenant: &str, days: u32) -> Result<Value, Reply> {
        let record = format!("signalbox:{tenant}:usage");
        let record: Name = record.parse().map_err(|problem: String| wrong(problem))?;
        self.allowed(caller, "signalbox:ReadUsage", &record)?;
        let used = self.all().store.used(tenant, days, "now").map_err(failed)?;
        let mut resources: BTreeMap<String, serde_json::Map<String, Value>> = BTreeMap::new();
        for (resource, measure, number) in used {
            let used = resources.entry(resource).or_default();
            used.insert(measure, number.into());
        }
        let shown = |(resource, used)| json!({"resource": resource, "used": used});
        Ok(resources.into_iter().map(shown).collect())
    }

    fn may_do(&self, caller: &Name, action: &str, own: &str) -> Result<(), Reply> {
        let name = format!("signalbox::component/{own}");
        let name: Name = name.parse().map_err(|problem: String| wrong(problem))?;
        self.allowed(caller, action, &name)
    }

    pub fn component(&self, caller: &Name, own: &str) -> Result<Value, Reply> {
        self.may_do(caller, "signalbox:ReadComponent", own)?;
        if let Some((own, feed)) = self.feeds.get_key_value(own) {
            return Ok(self.show_component(own, feed));
        }
        let asked = self.watch.asked().find(|asked| *asked == own);
        Ok(self.show_asked(asked.ok_or_else(missing)?))
    }

    pub fn components(&self, caller: &Name) -> Result<Value, Reply> {
        let whole: Result<Name, String> = "signalbox::component".parse();
        self.allowed(caller, "signalbox:ReadComponent", &whole.map_err(failed)?)?;
        let connected = COMPONENTS.iter().filter_map(|own| {
            let feed = self.feeds.get(own)?;
            Some(self.show_component(own, feed))
        });
        let asked = self.watch.asked().map(|own| self.show_asked(own));
        Ok(connected.chain(asked).collect())
    }

    fn show_asked(&self, own: &str) -> Value {
        json!({"name": format!("signalbox::component/{own}"),
               "status": {"health": self.watch.last(own)}})
    }

    fn show_component(&self, own: &'static str, feed: &Feed) -> Value {
        let seen = feed.seen();
        let mut status = json!({"connected": seen.connected,
            // It changes nothing until an operator accepts that this is another database.
            "waits_for_accept": seen.mismatch.is_some(),
            "health": self.watch.note(own, said(own, &seen))});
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
        self.may_do(caller, "signalbox:AcceptComponent", own)?;
        let (own, feed) = self.feeds.get_key_value(own).ok_or_else(missing)?;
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
        if let Spec::Subscription(spec) = &thing.spec {
            let wanted = spec.item(&self.url(name.tenant(), &spec.to));
            if !thing.draining && thing.item != wanted {
                let why = format!("waits for function/{}", spec.to);
                return json!({"state": "pending", "reason": why});
            }
        }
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
        // Also between reports, as silence is told by none.
        let state = self.clone();
        all.spawn(async move {
            loop {
                for (own, feed) in &state.feeds {
                    state.watch.note(own, said(own, &feed.seen()));
                }
                state.watch.ask().await;
                tokio::time::sleep(state.every).await;
            }
        });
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
        let state = self.clone();
        all.spawn(async move {
            loop {
                let removing = state.clone();
                let work = tokio::task::spawn_blocking(move || removing.remove_deleted());
                if let Err(problem) = work.await {
                    eprintln!("error: {problem}");
                }
                // Also without being asked, as what drains takes a while.
                tokio::select! {
                    () = state.deletions.asked() => {}
                    () = tokio::time::sleep(state.every) => {}
                }
            }
        });
        while all.join_next().await.is_some() {}
    }

    fn remove_deleted(&self) {
        for tenant in self.deletions.wanted() {
            match self.remove_tenant(&tenant) {
                Ok(true) => self.deletions.done(&tenant),
                Ok(false) => {}
                Err(problem) => {
                    eprintln!("error: cannot remove tenant {tenant}: {problem}");
                    self.deletions.failed(&tenant, &problem);
                }
            }
        }
    }

    fn heard(&self, own: &'static str) -> Result<(), String> {
        let seen = self.feeds[own].seen();
        self.watch.note(own, said(own, &seen));
        let mut used = accepted(own, self.feeds[own].take_used());
        if !used.is_empty() {
            let mut all = self.all();
            // With the lock held, or it could be counted after it was removed.
            used.retain(|used| !self.deletions.is_deleted(&used.total.tenant));
            // What cannot be written now is in the next total.
            all.store.count(own, &used, "now")?;
        }
        let mut all = self.all();
        let seen = self.feeds[own].seen();
        let Some(revision) = seen.revision else {
            return Ok(());
        };
        let All {
            store, reported, ..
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
        self.release(&mut all)?;
        let All {
            store,
            things,
            reported,
        } = &mut *all;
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
        let count = |kind: &str| {
            let there = all.things.iter();
            let there = there.filter(|(name, thing)| name.kind() == kind && !thing.draining);
            there.count()
        };
        Counts {
            functions: count(FUNCTION),
            subscriptions: count(SUBSCRIPTION),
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
