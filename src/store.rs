//! The SQLite file: what was declared, what components are told of it, and a record of every change.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;
use telegraph::connection::Refusal;
use telegraph::identity::Name;
pub use telegraph::store::Change;
use telegraph::store::{self, CHANGES, IDENTITY};

use crate::function::Function;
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

pub struct Store(Connection);

/// What a person wrote. The kind is in the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Spec {
    Function(Function),
    Subscription(Subscription),
}

/// Something that was declared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thing {
    pub spec: Spec,
    /// What its component is told. Null while it is held back.
    pub item: Value,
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
        let versions: &[&[&str]] = &[&[IDENTITY, TABLES, CHANGES]];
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
                _ => serde_json::from_value(spec).map(Spec::Function),
            };
            let spec = spec.map_err(|p| format!("the stored {name} is wrong: {p}"))?;
            let thing = Thing {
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
        let shown = |spec: &Spec| serde_json::json!(spec);
        // One that drains was deleted for whoever asks.
        let was = before.filter(|b| !b.draining).map(|b| shown(&b.spec));
        let is = after.as_ref().map(|(spec, _)| shown(spec));
        let change = self.0.transaction().map_err(text)?;
        let revision =
            store::record(&change, who, name, was.as_ref(), is.as_ref()).map_err(text)?;
        let draining = after.is_none();
        let kept = || before.map(|b| (b.spec.clone(), b.item.clone()));
        let (spec, item) = after.or_else(kept).ok_or("there is nothing to delete")?;
        // As text, or SQLite would take a `null` for no value at all.
        let text_of = item.to_string();
        let columns = params![name.as_str(), shown(&spec), text_of, revision, draining];
        let put = "INSERT OR REPLACE INTO things VALUES (?1, ?2, ?3, ?4, ?5)";
        change.execute(put, columns).map_err(text)?;
        change.commit().map_err(text)?;
        Ok(Thing {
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
