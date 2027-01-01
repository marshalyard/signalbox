//! The SQLite file: what was declared, what components are told of it, and a record of every change.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;
use telegraph::connection::{Refusal, Used};
use telegraph::identity::Name;
pub use telegraph::store::Change;
use telegraph::store::{self, CHANGES, IDENTITY};

use crate::function::Function;
use crate::route::{self, Api, Host, Route};
use crate::subscription::Subscription;

const TABLES: &str = "
    CREATE TABLE things (
        name TEXT PRIMARY KEY,
        spec TEXT NOT NULL,
        -- What its component is told. In the same row, so that neither is ever without the other.
        item TEXT NOT NULL,
        revision INTEGER NOT NULL,
        -- It was deleted, and its component has not let go of it yet.
        draining INTEGER NOT NULL
    ) STRICT, WITHOUT ROWID;
    -- The last that each component said, for when it is not connected.
    CREATE TABLE reports (
        component TEXT PRIMARY KEY,
        revision INTEGER NOT NULL,
        refused TEXT NOT NULL,
        working TEXT NOT NULL,
        since TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;
";

const USAGE: &str = "
    -- The last total that was seen of each run, to tell what is new in the next.
    CREATE TABLE runs (
        component TEXT NOT NULL,
        run TEXT NOT NULL,
        tenant TEXT NOT NULL,
        resource TEXT NOT NULL,
        measure TEXT NOT NULL,
        total INTEGER NOT NULL,
        seen TEXT NOT NULL,
        PRIMARY KEY (component, run, tenant, resource, measure)
    ) STRICT, WITHOUT ROWID;
    -- What was used on each day, in UTC.
    CREATE TABLE usage (
        tenant TEXT NOT NULL,
        day TEXT NOT NULL,
        resource TEXT NOT NULL,
        measure TEXT NOT NULL,
        number INTEGER NOT NULL,
        PRIMARY KEY (tenant, day, resource, measure)
    ) STRICT, WITHOUT ROWID;
";

/// How many days of usage are kept, with the current one.
pub const DAYS: u32 = 90;

pub struct Store(Connection);

/// What a person wrote. The kind is in the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Spec {
    Function(Function),
    Subscription(Subscription),
    Route(Box<Route>),
    Api(Box<Api>),
    Host(Host),
}

impl Spec {
    /// The functions of its tenant that have to be there first.
    pub fn functions(&self) -> Vec<&str> {
        match self {
            Self::Subscription(spec) => vec![&spec.to],
            Self::Route(spec) => spec.functions(),
            Self::Api(spec) => spec.functions(),
            Self::Function(_) | Self::Host(_) => Vec::new(),
        }
    }

    pub fn is_on(&self, host: &str) -> bool {
        match self {
            Self::Route(spec) => spec.is_on(host),
            Self::Api(spec) => spec.is_on(host),
            _ => false,
        }
    }

    /// As it is shown where there are many.
    pub fn brief(&self) -> Value {
        match self {
            Self::Api(spec) => spec.brief(),
            _ => serde_json::json!(self),
        }
    }
}

/// The functions that a component has called by what it holds of this.
fn uses(spec: &Spec, item: &Value) -> Vec<String> {
    match spec {
        Spec::Subscription(_) => {
            let url = item["url"].as_str();
            let function = url.and_then(|url| url.rsplit('/').next());
            function.map(String::from).into_iter().collect()
        }
        Spec::Route(_) | Spec::Api(_) => route::held(item),
        Spec::Function(_) | Spec::Host(_) => Vec::new(),
    }
}

/// Something that was declared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thing {
    pub spec: Spec,
    /// What its component is told. Null while it is held back.
    pub item: Value,
    /// The functions that are called by that, which are others than it names now while it is held back.
    pub uses: Vec<String>,
    /// Of its last change.
    pub revision: u64,
    pub draining: bool,
}

/// What a component said of its items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reported {
    /// It has dealt with every change up to this one.
    pub revision: u64,
    pub refused: Vec<Refusal>,
    pub working: Vec<Refusal>,
    /// When it first said so.
    pub since: String,
}

impl Store {
    /// Opens the file in `directory`, and makes it if there is none. No other process can use it
    /// until this one ends, as each keeps in memory what is in it.
    pub fn open(directory: &Path) -> Result<Self, String> {
        let path = directory.join("signalbox.db");
        let versions: &[&[&str]] = &[&[IDENTITY, TABLES, CHANGES], &[USAGE]];
        store::open(&path, "signalbox", versions).map(Self)
    }

    pub fn things(&self) -> Result<BTreeMap<Name, Thing>, String> {
        let all = "SELECT name, spec, item, revision, draining FROM things";
        let mut all = self.0.prepare(all).map_err(text)?;
        let read = |row: &Row<'_>| {
            let (name, spec): (String, Value) = (row.get(0)?, row.get(1)?);
            Ok((name, spec, row.get(2)?, row.get(3)?, row.get(4)?))
        };
        let mut things = BTreeMap::new();
        for row in all.query_map([], read).map_err(text)? {
            let (name, spec, item, revision, draining) = row.map_err(text)?;
            let wrong = |problem: String| format!("a stored name is wrong: {problem}");
            let name: Name = name.parse().map_err(wrong)?;
            let spec = match name.kind() {
                "subscription" => serde_json::from_value(spec).map(Spec::Subscription),
                "route" => serde_json::from_value(spec).map(Spec::Route),
                "api" => Api::stored(spec).map(|api| Spec::Api(Box::new(api))),
                "host" => serde_json::from_value(spec).map(Spec::Host),
                _ => serde_json::from_value(spec).map(Spec::Function),
            };
            let spec = spec.map_err(|p| format!("the stored {name} is wrong: {p}"))?;
            let thing = Thing {
                uses: uses(&spec, &item),
                spec,
                item,
                revision,
                draining,
            };
            things.insert(name, thing);
        }
        Ok(things)
    }

    /// Saves a change of `name` with its line in the record, or neither. `before` is what is there now.
    /// Without `after` it begins to drain. Gives it as it is then.
    pub fn save(
        &mut self,
        who: &str,
        name: &Name,
        before: Option<&Thing>,
        after: Option<(Spec, Value)>,
    ) -> Result<Thing, String> {
        // One that drains was deleted for whoever asks.
        let was = before.filter(|b| !b.draining).map(|b| b.spec.brief());
        let is = after.as_ref().map(|(spec, _)| spec.brief());
        let change = self.0.transaction().map_err(text)?;
        let revision =
            store::record(&change, who, name, was.as_ref(), is.as_ref()).map_err(text)?;
        let draining = after.is_none();
        let kept = || before.map(|b| (b.spec.clone(), b.item.clone()));
        let (spec, item) = after.or_else(kept).ok_or("there is nothing to delete")?;
        // As text, or SQLite would take a `null` for no value at all.
        let text_of = item.to_string();
        let columns = params![
            name.as_str(),
            serde_json::json!(spec),
            text_of,
            revision,
            draining
        ];
        let put = "INSERT OR REPLACE INTO things VALUES (?1, ?2, ?3, ?4, ?5)";
        change.execute(put, columns).map_err(text)?;
        change.commit().map_err(text)?;
        let same = before.filter(|before| before.item == item);
        Ok(Thing {
            uses: same.map_or_else(|| uses(&spec, &item), |before| before.uses.clone()),
            spec,
            item,
            revision,
            draining,
        })
    }

    /// Lets go of what has drained.
    pub fn forget(&self, name: &Name) -> Result<(), String> {
        let gone = "DELETE FROM things WHERE name = ?1 AND draining";
        let gone = self.0.execute(gone, [name.as_str()]);
        gone.map(|_| ()).map_err(text)
    }

    /// Drops what was counted of a tenant. The record of changes stays.
    pub fn forget_tenant(&mut self, tenant: &str) -> Result<(), String> {
        let change = self.0.transaction().map_err(text)?;
        for table in ["usage", "runs"] {
            let gone = format!("DELETE FROM {table} WHERE tenant = ?1");
            change.execute(&gone, [tenant]).map_err(text)?;
        }
        change.commit().map_err(text)
    }

    /// The changes in a tenant after a revision, oldest first.
    pub fn changes(&self, tenant: &str, after: u64, most: usize) -> Result<Vec<Change>, String> {
        store::changes(&self.0, tenant, after, most).map_err(text)
    }

    /// Keeps what a component said last.
    pub fn report(
        &self,
        component: &str,
        revision: u64,
        refused: Vec<Refusal>,
        working: Vec<Refusal>,
    ) -> Result<Reported, String> {
        let list = |all: &[Refusal]| serde_json::json!(all);
        let columns = params![component, revision, list(&refused), list(&working)];
        let put = "INSERT OR REPLACE INTO reports
                   VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now')) RETURNING since";
        let since = self.0.query_row(put, columns, |row| row.get(0));
        Ok(Reported {
            revision,
            refused,
            working,
            since: since.map_err(text)?,
        })
    }

    pub fn reported(&self, component: &str) -> Result<Option<Reported>, String> {
        let last = "SELECT revision, refused, working, since FROM reports WHERE component = ?1";
        let read = |row: &Row<'_>| {
            let list = |at| -> rusqlite::Result<Vec<Refusal>> {
                let all: Value = row.get(at)?;
                // From a later version it could be something else, and the next report comes soon.
                Ok(serde_json::from_value(all).unwrap_or_default())
            };
            Ok(Reported {
                revision: row.get(0)?,
                refused: list(1)?,
                working: list(2)?,
                since: row.get(3)?,
            })
        };
        let last = self.0.query_row(last, [component], read).optional();
        last.map_err(text)
    }

    /// Adds to the sums of `today`, such as `now` or `2026-03-10`, what the totals of `component` have
    /// grown by since they were last seen. So a total that comes again adds nothing.
    pub fn count(&mut self, component: &str, used: &[Used], today: &str) -> Result<(), String> {
        let change = self.0.transaction().map_err(text)?;
        for Used { run, total } in used {
            let of = params![component, run, total.tenant, total.resource, total.measure];
            let last = "SELECT total FROM runs WHERE component = ?1 AND run = ?2 AND tenant = ?3
                        AND resource = ?4 AND measure = ?5";
            let last = change.query_row(last, of, |row| row.get::<_, u64>(0));
            let last = last.optional().map_err(text)?.unwrap_or(0);
            let Some(more @ 1..) = total.number.checked_sub(last) else {
                continue;
            };
            let columns = params![
                component,
                run,
                total.tenant,
                total.resource,
                total.measure,
                total.number,
                today
            ];
            let put = "INSERT OR REPLACE INTO runs VALUES (?1, ?2, ?3, ?4, ?5, ?6, date(?7))";
            change.execute(put, columns).map_err(text)?;
            let columns = params![total.tenant, today, total.resource, total.measure, more];
            let add = "INSERT INTO usage VALUES (?1, date(?2), ?3, ?4, ?5)
                       ON CONFLICT DO UPDATE SET number = number + excluded.number";
            change.execute(add, columns).map_err(text)?;
            // A component has one run at a time, so one that has been quiet for a day has ended.
            let ended = "DELETE FROM runs WHERE component = ?1 AND run != ?2
                         AND seen < date(?3, '-1 day')";
            let columns = params![component, run, today];
            change.execute(ended, columns).map_err(text)?;
        }
        let old = "DELETE FROM usage WHERE day <= date(?1, ?2)";
        let columns = params![today, format!("-{DAYS} days")];
        change.execute(old, columns).map_err(text)?;
        change.commit().map_err(text)
    }

    /// What a tenant used over the `days` that end with `today`, as resource, measure and number.
    pub fn used(
        &self,
        tenant: &str,
        days: u32,
        today: &str,
    ) -> Result<Vec<(String, String, u64)>, String> {
        let sums = "SELECT resource, measure, sum(number) FROM usage
                    WHERE tenant = ?1 AND day > date(?2, ?3) AND day <= date(?2)
                    GROUP BY resource, measure ORDER BY resource, measure";
        let mut sums = self.0.prepare(sums).map_err(text)?;
        let columns = params![tenant, today, format!("-{days} days")];
        let read = |row: &Row<'_>| Ok((row.get(0)?, row.get(1)?, row.get(2)?));
        let rows = sums.query_map(columns, read).map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    pub fn identity(&self) -> Result<String, String> {
        store::identity(&self.0).map_err(text)
    }

    /// Makes this another database, as after restoring a backup: it will use the same numbers again
    /// for other changes. So what components said of them means nothing any more.
    pub fn renew(&mut self) -> Result<(), String> {
        let change = self.0.transaction().map_err(text)?;
        store::renew(&change).map_err(text)?;
        change.execute("DELETE FROM reports", []).map_err(text)?;
        change.commit().map_err(text)
    }

    /// The number of the last change.
    pub fn revision(&self) -> Result<u64, String> {
        store::revision(&self.0).map_err(text)
    }
}

fn text(problem: rusqlite::Error) -> String {
    format!("the database: {problem}")
}
