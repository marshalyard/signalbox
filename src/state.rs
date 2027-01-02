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
use telegraph::error;
use telegraph::guard::{component, item_id, Guard};
use telegraph::identity::Name;
use telegraph::server::{answer, Reply};
use telegraph::tenant::{check_name, DEFAULT};

use crate::function::Function;
use crate::health::{said, Watch};
use crate::metrics::Counts;
use crate::route::{Api, Host, Route};
use crate::store::{Reported, Spec, Store, Thing};
use crate::subscription::Subscription;
use crate::usage::accepted;

/// The components that are told what to run.
const COMPONENTS: [&str; 3] = ["roundhouse", "pointsman", GATEHOUSE];
/// An installation may be without it.
const GATEHOUSE: &str = "gatehouse";
const FUNCTION: &str = "function";
const SUBSCRIPTION: &str = "subscription";
const ROUTE: &str = "route";
const API: &str = "api";
const HOST: &str = "host";
/// In the order in which a tenant loses them, so that nothing leads to what has gone.
const KINDS: [&str; 5] = [ROUTE, API, HOST, SUBSCRIPTION, FUNCTION];
/// The most bytes of what a component is told of one thing, which telegraph has to be able to send.
const LARGEST_ITEM: usize = 1_000_000;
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
    error!("{problem}");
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
        // An API is many routes.
        ROUTE | API => (GATEHOUSE, "Route"),
        HOST => (GATEHOUSE, "Host"),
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

/// The tenant that a thing is for. A host is the installation's, and given to one.
fn tenant_of<'a>(name: &'a Name, thing: &'a Thing) -> &'a str {
    match &thing.spec {
        Spec::Host(host) => &host.tenant,
        _ => name.tenant(),
    }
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
    /// deleted once no route and no subscription is left, so that nothing is sent to one that has gone.
    fn remove_tenant(&self, tenant: &str) -> Result<bool, String> {
        let who = "the deletion of the tenant";
        let mut all = self.all();
        for kind in KINDS {
            let its = |(name, thing): &(&Name, &Thing)| {
                tenant_of(name, thing) == tenant && name.kind() == kind
            };
            let there = all.things.iter().filter(its);
            let there = there.filter(|(_, thing)| !thing.draining);
            let names: Vec<Name> = there.map(|(name, _)| name.clone()).collect();
            for name in names {
                self.drop_thing(&mut all, who, &name)?;
            }
            if all.things.iter().any(|one| its(&one)) {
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

    /// What the component of a thing is to be told of it.
    fn wanted(&self, tenant: &str, spec: &Spec) -> Value {
        match spec {
            Spec::Function(spec) => spec.item(&self.registry, tenant),
            Spec::Subscription(spec) => spec.item(&self.url(tenant, &spec.to)),
            Spec::Api(spec) => spec.item(),
            Spec::Route(_) | Spec::Host(_) => json!(spec),
        }
    }

    /// A function that is needed for this, and that roundhouse does not have yet. Those that the
    /// component uses already are there.
    fn lacks<'a>(
        &self,
        all: &All,
        tenant: &str,
        spec: &'a Spec,
        used: &[String],
    ) -> Option<&'a str> {
        let is_there = |own: &str| {
            let Ok(name) = function(tenant, own) else {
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
        };
        let mut needs = spec.functions().into_iter();
        needs.find(|own| !used.iter().any(|used| used == own) && !is_there(own))
    }

    /// Tells components of the things that were held back and need not be any more.
    fn release(&self, all: &mut All) -> Result<(), String> {
        let waiting = all.things.iter().filter_map(|(name, thing)| {
            if thing.draining || thing.spec.functions().is_empty() {
                return None;
            }
            let item = self.wanted(name.tenant(), &thing.spec);
            let goes = item != thing.item
                && self
                    .lacks(all, name.tenant(), &thing.spec, &thing.uses)
                    .is_none();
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
        self.allowed_with(caller, action, resource, &[])
    }

    /// The same, with what conditions of a policy can look at.
    fn allowed_with(
        &self,
        caller: &Name,
        action: &str,
        resource: &Name,
        facts: &[(&str, &str)],
    ) -> Result<(), Reply> {
        let ask = Ask {
            caller,
            action,
            resource,
            facts,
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
        if kind != HOST {
            check_name(own).map_err(wrong)?;
            check_name(tenant).map_err(|problem| wrong(format!("tenant: {problem}")))?;
        }
        let spec = match kind {
            SUBSCRIPTION => Spec::Subscription(Subscription::read(fields).map_err(wrong)?),
            ROUTE => {
                let spec = Route::read(fields).map_err(wrong)?;
                if spec.is_open() {
                    self.allowed(caller, "gatehouse:OpenRoute", &name)?;
                }
                if let Some(kind) = spec.sends() {
                    // Or one could have an event sent that they may not send. pointsman is asked with the
                    // same source, which gatehouse writes.
                    let source = format!("/gatehouse/{tenant}/{own}");
                    let facts = [("event.type", kind), ("event.source", source.as_str())];
                    let events = format!("pointsman:{tenant}:events").parse::<Name>();
                    let events = events.map_err(wrong)?;
                    self.allowed_with(caller, "pointsman:SendEvent", &events, &facts)?;
                }
                Spec::Route(Box::new(spec))
            }
            API => {
                let spec = Api::read(fields).map_err(wrong)?;
                if spec.is_open() {
                    self.allowed(caller, "gatehouse:OpenRoute", &name)?;
                }
                Spec::Api(Box::new(spec))
            }
            HOST => Spec::Host(Host::read(own, fields).map_err(wrong)?),
            _ => Spec::Function(Function::read(fields).map_err(wrong)?),
        };
        for target in spec.functions() {
            // Or one could have a function called that they may not call.
            self.allowed(
                caller,
                "roundhouse:CallFunction",
                &function(tenant, target)?,
            )?;
        }
        let tenant = match &spec {
            Spec::Host(host) => host.tenant.clone(),
            _ => tenant.to_string(),
        };
        let tenant = tenant.as_str();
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
            let used = before.map_or(Vec::new(), |thing| thing.uses.clone());
            for to in spec.functions() {
                let target = all.things.get(&function(tenant, to)?);
                if target.is_none_or(|thing| thing.draining) {
                    let problem = format!("there is no function `{to}` in tenant `{tenant}`");
                    return Err(wrong(problem));
                }
            }
            if let Some(before) = before.filter(|before| tenant_of(&name, before) != tenant) {
                self.unused(&all, &name, before)?;
            }
            let wanted = self.wanted(tenant, &spec);
            if wanted.to_string().len() > LARGEST_ITEM {
                return Err(wrong("it is too large to be sent on"));
            }
            let item = match self.lacks(&all, tenant, &spec, &used) {
                None => wanted,
                // Its component keeps what it has until then.
                Some(_) => held,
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
        self.unused(&all, &name, &thing)?;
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

    /// Refuses to take away a function or a host that something else needs, or is still used for it.
    fn unused(&self, all: &All, name: &Name, thing: &Thing) -> Result<(), Reply> {
        let (own, tenant) = (own_name(name), tenant_of(name, thing));
        let uses = |(other, by): &(&Name, &Thing)| {
            if other.tenant() != tenant {
                return false;
            }
            match (&thing.spec, &by.spec) {
                (Spec::Function(_), spec) => {
                    spec.functions().contains(&own) || by.uses.iter().any(|used| used == own)
                }
                (Spec::Host(_), spec) => {
                    let held = by.item["host"].as_str();
                    spec.is_on(own) || held.is_some_and(|held| held.eq_ignore_ascii_case(own))
                }
                _ => false,
            }
        };
        let Some((by, _)) = all.things.iter().find(uses) else {
            return Ok(());
        };
        let (kind, by) = (by.kind(), own_name(by));
        let problem = match kind {
            SUBSCRIPTION => format!("subscription/{by} delivers to it; delete that first"),
            _ => format!("{kind}/{by} of tenant `{tenant}` needs it; delete that first"),
        };
        Err(refuse(StatusCode::CONFLICT, problem))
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
        let shown = some.iter().filter_map(|name| {
            let mut shown = self.show(&all, name)?;
            shown["spec"] = all.things.get(name)?.spec.brief();
            Some(shown)
        });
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

    /// Whether it is, or should be, a part of this installation.
    fn is_part(&self, all: &All, own: &str) -> bool {
        own != GATEHOUSE
            || self.feeds[own].seen().connected
            || all.reported.contains_key(own)
            || all.things.keys().any(|name| name.component() == own)
    }

    pub fn components(&self, caller: &Name) -> Result<Value, Reply> {
        let whole: Result<Name, String> = "signalbox::component".parse();
        self.allowed(caller, "signalbox:ReadComponent", &whole.map_err(failed)?)?;
        let mut parts = COMPONENTS.to_vec();
        {
            let all = self.all();
            parts.retain(|own| self.is_part(&all, own));
        }
        let connected = parts.into_iter().filter_map(|own| {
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
        if !thing.draining && !thing.spec.functions().is_empty() {
            let tenant = name.tenant();
            if thing.item != self.wanted(tenant, &thing.spec) {
                let lacks = self.lacks(all, tenant, &thing.spec, &thing.uses);
                let why = lacks.map(|function| format!("waits for function/{function}"));
                let why = why.unwrap_or_else(|| "is about to be sent".into());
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
                        error!("{problem}");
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
                    error!("{problem}");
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
                    error!("cannot remove tenant {tenant}: {problem}");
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
        let components = self.feeds.iter().filter(|(own, _)| self.is_part(&all, own));
        let count = |kind: &str| {
            let there = all.things.iter();
            let there = there.filter(|(name, thing)| name.kind() == kind && !thing.draining);
            there.count()
        };
        Counts {
            things: KINDS.iter().map(|kind| (*kind, count(kind))).collect(),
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
