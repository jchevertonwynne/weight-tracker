//! The SQLite database: its schema and migrations, and every query.
//!
//! Timestamps are stored as UTC RFC 3339 strings (see [`clock::to_stored`]),
//! weights as whole grams, and a period override as "morning"/"evening" or
//! NULL. Existing databases are in exactly that shape, and must stay
//! readable as they are.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, anyhow};
use homelab::trace::{OpenTelemetrySpanExt as _, Status};
use jiff::Zoned;
use r2d2_sqlite::SqliteConnectionManager;
use r2d2_sqlite::rusqlite::types::{
    FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef,
};
use r2d2_sqlite::rusqlite::{self, Connection, OptionalExtension as _, Row, params};
use rusqlite_migration::{M, Migrations};
use tracing::Instrument as _;

use crate::clock;
use crate::model::{Entry, Goal, Grams, Marker, Period};

/// Version 1 of the schema. `IF NOT EXISTS` because [`adopt_unversioned`]
/// also runs it, over files that already have some of it.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS entries (
	id              INTEGER PRIMARY KEY AUTOINCREMENT,
	recorded_at     TEXT    NOT NULL, -- when the weigh-in happened, RFC3339
	weight_g        INTEGER NOT NULL, -- whole grams
	period_override TEXT,             -- 'morning'/'evening'; NULL means detect from recorded_at
	created_at      TEXT    NOT NULL  -- when the row was inserted, RFC3339
);
CREATE INDEX IF NOT EXISTS idx_entries_recorded_at ON entries (recorded_at);

CREATE TABLE IF NOT EXISTS goals (
	id             INTEGER PRIMARY KEY AUTOINCREMENT,
	weight_g       INTEGER NOT NULL, -- whole grams
	effective_from TEXT    NOT NULL, -- when this goal becomes active, RFC3339
	created_at     TEXT    NOT NULL  -- when the row was inserted, RFC3339
);
CREATE INDEX IF NOT EXISTS idx_goals_effective_from ON goals (effective_from);

CREATE TABLE IF NOT EXISTS markers (
	id         INTEGER PRIMARY KEY AUTOINCREMENT,
	date       TEXT    NOT NULL, -- the marker's date, RFC3339 (midnight local)
	note       TEXT    NOT NULL,
	created_at TEXT    NOT NULL  -- when the row was inserted, RFC3339
);
CREATE INDEX IF NOT EXISTS idx_markers_date ON markers (date);
";

/// Version 2: every row belongs to an account of the accounts service, by its
/// id. NULL is from before there were accounts: nobody's, and seen by nobody,
/// until [`Db::claim`] gives them all to that service's owner.
///
/// The indexes lead with the owner, since every query does.
const OWNERS: &str = "
ALTER TABLE entries ADD COLUMN owner TEXT;
ALTER TABLE goals   ADD COLUMN owner TEXT;
ALTER TABLE markers ADD COLUMN owner TEXT;
DROP INDEX idx_entries_recorded_at;
DROP INDEX idx_goals_effective_from;
DROP INDEX idx_markers_date;
CREATE INDEX idx_entries_owner ON entries (owner, recorded_at);
CREATE INDEX idx_goals_owner   ON goals   (owner, effective_from);
CREATE INDEX idx_markers_owner ON markers (owner, date);
";

/// Version 3: a weigh-in that is deleted is kept here for [`DELETED_KEPT_DAYS`],
/// in case that was a mistake.
const DELETED: &str = "
CREATE TABLE deleted_entries (
	id              INTEGER PRIMARY KEY, -- as it was in entries, and is again if restored
	owner           TEXT    NOT NULL,
	recorded_at     TEXT    NOT NULL,
	weight_g        INTEGER NOT NULL,
	period_override TEXT,
	created_at      TEXT    NOT NULL,
	deleted_at      TEXT    NOT NULL
);
CREATE INDEX idx_deleted_entries_owner ON deleted_entries (owner, deleted_at);
CREATE INDEX idx_deleted_entries_at    ON deleted_entries (deleted_at);
";

pub const DELETED_KEPT_DAYS: i64 = 30;

/// Version 4: the last weigh-in each account had when people were told it had gone
/// quiet, so that they are told once; see src/quiet.rs.
const QUIET: &str = "
CREATE TABLE quiet (
	owner       TEXT PRIMARY KEY,
	recorded_at TEXT NOT NULL
);
";

/// An account, and when it last weighed in.
#[derive(Clone, Debug, PartialEq)]
pub struct Lapsed {
    pub owner: String,
    pub last: Zoned,
}

/// What a weigh-in is created or updated with.
#[derive(Clone, Debug)]
pub struct EntryFields {
    pub recorded_at: Zoned,
    pub weight: Grams,
    pub period_override: Option<Period>,
}

/// The database. One connection: SQLite takes one writer at a time, and
/// queuing this process's queries behind a single connection is simpler than
/// retrying SQLITE_BUSY. Queries run on a blocking thread.
#[derive(Clone)]
pub struct Db {
    pool: r2d2::Pool<SqliteConnectionManager>,
    /// Whether there are rows from before accounts that nobody has claimed.
    unclaimed: Arc<AtomicBool>,
}

/// One account's data, and the only way to any: a query cannot be written
/// here without saying whose rows it is for. An id that belongs to somebody
/// else is treated as one that is not there.
#[derive(Clone)]
pub struct Book {
    db: Db,
    owner: Arc<str>,
}

impl Db {
    /// Opens the file at `path`, creating it if need be, and brings its
    /// schema up to date. A migration that fails leaves the app refusing to
    /// start rather than serving a half-converted database.
    pub fn open(path: impl AsRef<Path>) -> Result<Db> {
        let manager = SqliteConnectionManager::file(path.as_ref()).with_init(configure);
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(manager)
            .context("open sqlite")?;
        let mut conn = pool.get().context("open sqlite")?;
        migrate(&mut conn)?;
        let unclaimed: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM entries WHERE owner IS NULL)
                 OR EXISTS (SELECT 1 FROM goals   WHERE owner IS NULL)
                 OR EXISTS (SELECT 1 FROM markers WHERE owner IS NULL)",
            [],
            |r| r.get(0),
        )?;
        drop(conn);
        Ok(Db {
            pool,
            unclaimed: Arc::new(AtomicBool::new(unclaimed)),
        })
    }

    /// The data of the account `owner`.
    pub fn book(&self, owner: &str) -> Book {
        Book {
            db: self.clone(),
            owner: owner.into(),
        }
    }

    /// Gives `owner` everything from before there were accounts. Free to call
    /// on every request: once it is done there is nothing to look for.
    pub async fn claim(&self, owner: &str) -> Result<()> {
        if !self.unclaimed.load(Ordering::Acquire) {
            return Ok(());
        }
        let owner = owner.to_string();
        let rows = self
            .run("db.Claim", move |c| {
                let tx = c.transaction()?;
                let mut rows = 0;
                for table in ["entries", "goals", "markers"] {
                    rows += tx.execute(
                        &format!("UPDATE {table} SET owner = ? WHERE owner IS NULL"),
                        [&owner],
                    )?;
                }
                tx.commit()?;
                Ok(rows)
            })
            .await?;
        self.unclaimed.store(false, Ordering::Release);
        tracing::info!(rows, "the owner has claimed the data from before accounts");
        Ok(())
    }

    /// The journal mode in effect, so startup can say whether WAL took.
    pub fn journal_mode(&self) -> Result<String> {
        let conn = self.pool.get()?;
        Ok(conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?)
    }

    /// Runs `f` with the connection on a blocking thread, in an `op` span
    /// of its own, so a slow query shows in a trace as itself rather than as
    /// time in the handler that asked for it.
    ///
    /// The name is set as the span is made: a span that has started ignores
    /// a later otel.name. A failure marks the span rather than logging — the
    /// handler logs it, with its whole chain, as it turns it into a 500.
    async fn run<T: Send + 'static>(
        &self,
        op: &'static str,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let span = tracing::info_span!("db", otel.name = op, db.system = "sqlite",);
        let pool = self.pool.clone();
        let result = tokio::task::spawn_blocking(move || f(&mut *pool.get()?))
            .instrument(span.clone())
            .await
            .map_err(|e| anyhow!("database task: {e}"))
            .and_then(|r| r);
        if let Err(err) = &result {
            span.set_status(Status::error(format!("{err:#}")));
        }
        result
    }

    /// Deletes everything of these accounts, which have been deleted.
    pub async fn forget(&self, accounts: Vec<String>) -> Result<()> {
        let mut rows = 0;
        for account in accounts {
            rows += self.book(&account).delete_everything().await?;
        }
        if rows > 0 {
            tracing::info!(rows, "deleted the data of a deleted account");
        }
        Ok(())
    }

    /// When everyone last weighed in, but for those [`Db::told_quiet`] knows
    /// not to have since.
    pub async fn last_weigh_ins(&self, now: &Zoned) -> Result<Vec<Lapsed>> {
        let now = clock::to_stored(now);
        self.run("db.ListLastWeighIns", move |c| {
            Ok(c.prepare(
                "SELECT e.owner, max(e.recorded_at) AS last FROM entries e
                 WHERE e.owner IS NOT NULL AND e.recorded_at <= ?
                 GROUP BY e.owner
                 HAVING last IS NOT (SELECT recorded_at FROM quiet q WHERE q.owner = e.owner)
                 ORDER BY e.owner",
            )?
            .query_map([now], |r| {
                Ok(Lapsed {
                    owner: r.get(0)?,
                    last: r.get::<_, Stamp>(1)?.0,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    /// Notes that people know this one has gone quiet.
    pub async fn told_quiet(&self, who: Lapsed) -> Result<()> {
        self.run("db.ToldQuiet", move |c| {
            c.execute(
                "INSERT OR REPLACE INTO quiet (owner, recorded_at) VALUES (?, ?)",
                params![who.owner, Stamp(who.last)],
            )?;
            Ok(())
        })
        .await
    }

    /// Writes a consistent snapshot of the database to `path`, which must not
    /// exist yet. VACUUM INTO reads through a snapshot like any other query,
    /// so it neither stops nor blocks writers, and it includes what is still
    /// in the write-ahead log — which copying the file would miss. The result
    /// is compacted and self-contained, with no -wal or -shm beside it.
    pub async fn backup_to(&self, path: &Path) -> Result<()> {
        let path = path.to_string_lossy().into_owned();
        self.run("db.BackupTo", move |c| {
            c.execute("VACUUM INTO ?", [&path])
                .with_context(|| format!("vacuum into {path}"))?;
            Ok(())
        })
        .await
    }
}

impl Book {
    /// [`Db::run`], with whose rows to keep to.
    async fn run<T: Send + 'static>(
        &self,
        op: &'static str,
        f: impl FnOnce(&mut Connection, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let owner = Arc::clone(&self.owner);
        self.db.run(op, move |c| f(c, &owner)).await
    }

    /// Every weigh-in, newest first.
    pub async fn entries(&self) -> Result<Vec<Entry>> {
        self.run("db.ListEntries", move |c, owner| {
            let mut stmt = c.prepare(&format!(
                "{SELECT_ENTRY} WHERE owner = ? ORDER BY recorded_at DESC"
            ))?;
            Ok(stmt
                .query_map([owner], entry)?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn add_entry(&self, fields: EntryFields, now: &Zoned) -> Result<i64> {
        let now = Stamp(now.clone());
        self.run("db.CreateEntry", move |c, owner| {
            c.execute(
                "INSERT INTO entries (owner, recorded_at, weight_g, period_override, created_at) VALUES (?, ?, ?, ?, ?)",
                params![owner, Stamp(fields.recorded_at), fields.weight, fields.period_override, now],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    /// Whether there was an entry `id` to update.
    pub async fn update_entry(&self, id: i64, fields: EntryFields) -> Result<bool> {
        self.run("db.UpdateEntry", move |c, owner| {
            let changed = c.execute(
                "UPDATE entries SET recorded_at = ?, weight_g = ?, period_override = ? WHERE id = ? AND owner = ?",
                params![Stamp(fields.recorded_at), fields.weight, fields.period_override, id, owner],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Whether there was an entry `id` to delete. It can be had back from
    /// [`Book::restore_entry`], for a while.
    pub async fn delete_entry(&self, id: i64, now: &Zoned) -> Result<bool> {
        let (now, cutoff) = (clock::to_stored(now), kept_since(now)?);
        self.run("db.DeleteEntry", move |c, owner| {
            let tx = c.transaction()?;
            // Everybody's, so that none outstays its time because its owner
            // never deleted another.
            tx.execute("DELETE FROM deleted_entries WHERE deleted_at < ?", [cutoff])?;
            let kept = tx.execute(
                "INSERT INTO deleted_entries
                     (id, owner, recorded_at, weight_g, period_override, created_at, deleted_at)
                 SELECT id, owner, recorded_at, weight_g, period_override, created_at, ?
                 FROM entries WHERE id = ? AND owner = ?",
                params![now, id, owner],
            )?;
            tx.execute(
                "DELETE FROM entries WHERE id = ? AND owner = ?",
                params![id, owner],
            )?;
            tx.commit()?;
            Ok(kept > 0)
        })
        .await
    }

    /// The weigh-ins that can still be restored, last deleted first.
    pub async fn deleted_entries(&self, now: &Zoned) -> Result<Vec<Entry>> {
        let cutoff = kept_since(now)?;
        self.run("db.ListDeletedEntries", move |c, owner| {
            Ok(c.prepare(
                "SELECT id, recorded_at, weight_g, period_override FROM deleted_entries
                 WHERE owner = ? AND deleted_at >= ? ORDER BY deleted_at DESC, id DESC",
            )?
            .query_map(params![owner, cutoff], entry)?
            .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    /// Puts a deleted weigh-in back as it was. False if it is not there to
    /// restore. One that has been imported again since is not doubled.
    pub async fn restore_entry(&self, id: i64) -> Result<bool> {
        self.run("db.RestoreEntry", move |c, owner| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO entries
                     (id, owner, recorded_at, weight_g, period_override, created_at)
                 SELECT id, owner, recorded_at, weight_g, period_override, created_at
                 FROM deleted_entries d WHERE id = ?1 AND owner = ?2 AND NOT EXISTS (
                     SELECT 1 FROM entries e WHERE e.owner = d.owner
                       AND e.recorded_at = d.recorded_at AND e.weight_g = d.weight_g)",
                params![id, owner],
            )?;
            let there = tx.execute(
                "DELETE FROM deleted_entries WHERE id = ? AND owner = ?",
                params![id, owner],
            )?;
            tx.commit()?;
            Ok(there > 0)
        })
        .await
    }

    /// Adds every reading not already recorded at the same second, in one
    /// transaction, and returns how many that was. A reading repeated within
    /// `readings` is added once.
    pub async fn import(&self, readings: Vec<(Zoned, Grams)>, now: &Zoned) -> Result<usize> {
        let now = clock::to_stored(now);
        self.run("db.ImportEntries", move |c, owner| {
            let tx = c.transaction()?;
            let mut seen: HashSet<String> = tx
                .prepare("SELECT recorded_at FROM entries WHERE owner = ?")?
                .query_map([owner], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut added = 0;
            {
                let mut insert = tx.prepare(
                    "INSERT INTO entries (owner, recorded_at, weight_g, created_at) VALUES (?, ?, ?, ?)",
                )?;
                for (at, weight) in readings {
                    let at = clock::to_stored(&at);
                    if seen.insert(at.clone()) {
                        insert.execute(params![owner, at, weight, now])?;
                        added += 1;
                    }
                }
            }
            tx.commit()?;
            Ok(added)
        })
        .await
    }

    /// Every goal, newest first.
    pub async fn goals(&self) -> Result<Vec<Goal>> {
        self.run("db.ListGoals", move |c, owner| {
            let mut stmt = c.prepare(&format!(
                "{SELECT_GOAL} WHERE owner = ? ORDER BY effective_from DESC"
            ))?;
            Ok(stmt
                .query_map([owner], goal)?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn add_goal(&self, weight: Grams, from: Zoned, now: &Zoned) -> Result<i64> {
        let now = Stamp(now.clone());
        self.run("db.CreateGoal", move |c, owner| {
            c.execute(
                "INSERT INTO goals (owner, weight_g, effective_from, created_at) VALUES (?, ?, ?, ?)",
                params![owner, weight, Stamp(from), now],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    pub async fn update_goal(&self, id: i64, weight: Grams, from: Zoned) -> Result<bool> {
        self.run("db.UpdateGoal", move |c, owner| {
            let changed = c.execute(
                "UPDATE goals SET weight_g = ?, effective_from = ? WHERE id = ? AND owner = ?",
                params![weight, Stamp(from), id, owner],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn delete_goal(&self, id: i64) -> Result<bool> {
        self.delete("db.DeleteGoal", "goals", id).await
    }

    /// Every marker, newest first.
    pub async fn markers(&self) -> Result<Vec<Marker>> {
        self.run("db.ListMarkers", move |c, owner| {
            let mut stmt = c.prepare(&format!(
                "{SELECT_MARKER} WHERE owner = ? ORDER BY date DESC"
            ))?;
            Ok(stmt
                .query_map([owner], marker)?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn marker(&self, id: i64) -> Result<Option<Marker>> {
        self.run("db.GetMarker", move |c, owner| {
            Ok(c.query_row(
                &format!("{SELECT_MARKER} WHERE id = ? AND owner = ?"),
                params![id, owner],
                marker,
            )
            .optional()?)
        })
        .await
    }

    pub async fn add_marker(&self, date: Zoned, note: String, now: &Zoned) -> Result<i64> {
        let now = Stamp(now.clone());
        self.run("db.CreateMarker", move |c, owner| {
            c.execute(
                "INSERT INTO markers (owner, date, note, created_at) VALUES (?, ?, ?, ?)",
                params![owner, Stamp(date), note, now],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    pub async fn update_marker(&self, id: i64, date: Zoned, note: String) -> Result<bool> {
        self.run("db.UpdateMarker", move |c, owner| {
            let changed = c.execute(
                "UPDATE markers SET date = ?, note = ? WHERE id = ? AND owner = ?",
                params![Stamp(date), note, id, owner],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn delete_marker(&self, id: i64) -> Result<bool> {
        self.delete("db.DeleteMarker", "markers", id).await
    }

    /// Removes every entry, goal and marker of the account, together or not at
    /// all, and says how many that was.
    pub async fn delete_everything(&self) -> Result<usize> {
        self.run("db.DeleteAllData", move |c, owner| {
            let tx = c.transaction()?;
            let mut rows = 0;
            for table in ["entries", "deleted_entries", "goals", "markers", "quiet"] {
                rows += tx.execute(&format!("DELETE FROM {table} WHERE owner = ?"), [owner])?;
            }
            tx.commit()?;
            Ok(rows)
        })
        .await
    }

    async fn delete(&self, op: &'static str, table: &'static str, id: i64) -> Result<bool> {
        self.run(op, move |c, owner| {
            Ok(c.execute(
                &format!("DELETE FROM {table} WHERE id = ? AND owner = ?"),
                params![id, owner],
            )? > 0)
        })
        .await
    }
}

/// When the oldest deleted weigh-in still kept at `now` was deleted.
fn kept_since(now: &Zoned) -> Result<String> {
    let cutoff = now.checked_sub(jiff::Span::new().days(DELETED_KEPT_DAYS))?;
    Ok(clock::to_stored(&cutoff))
}

/// Every connection, before anything else runs on it:
///
/// - busy_timeout: a write contended by another process — a sqlite3 shell,
///   an overlapping restart — waits rather than failing with SQLITE_BUSY;
/// - journal_mode=WAL: a reader never blocks the writer, so a backup reads a
///   consistent snapshot while a weigh-in is logged, and a crash mid-write
///   replays the log rather than tearing the file. It persists in the file,
///   and a filesystem that refuses it is not an error — startup logs what
///   took;
/// - secure_delete: what is deleted is overwritten, not just unlinked.
fn configure(c: &mut Connection) -> rusqlite::Result<()> {
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))?;
    c.query_row("PRAGMA secure_delete = ON", [], |r| r.get::<_, i64>(0))?;
    Ok(())
}

/// The schema, one step per user_version: a file at version n has had the
/// first n applied. Never edit a step that has shipped; add a new one.
fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(SCHEMA),
        M::up(OWNERS),
        M::up(DELETED),
        M::up(QUIET),
    ])
}

/// Brings any database up to the current schema. A file that is ahead of
/// this build — an image rolled back past a schema change — is refused
/// rather than served by code that does not know its shape.
fn migrate(c: &mut Connection) -> Result<()> {
    let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 0 && has_table(c, "entries")? {
        adopt_unversioned(c).context("adopt unversioned database")?;
    }
    migrations().to_latest(c).context("migrate")
}

/// Files from before the schema was versioned are all at user_version 0,
/// in one of three shapes: weights in kilograms with or without
/// period_override, or the version 1 schema itself. Each step here checks
/// before it acts, so whichever shape it finds ends up as version 1, and a
/// run interrupted partway is finished by the next.
fn adopt_unversioned(c: &mut Connection) -> Result<()> {
    c.execute_batch(SCHEMA).context("apply schema")?;
    // Before the grams rebuild, which copies the column across.
    if !has_column(c, "entries", "period_override")? {
        c.execute("ALTER TABLE entries ADD COLUMN period_override TEXT", [])
            .context("add entries.period_override")?;
    }
    for table in &KILOGRAM_TABLES {
        if !has_column(c, table.name, "weight_g")? {
            rebuild_in_grams(c, table)
                .with_context(|| format!("convert {} to grams", table.name))?;
        }
    }
    c.execute_batch("PRAGMA user_version = 1")
        .context("set schema version")
}

/// A table that once stored weight as REAL kilograms, and the shape it is
/// rebuilt into: SQLite cannot change a column's type in place.
struct KilogramTable {
    name: &'static str,
    create: &'static str,
    copy: &'static str,
    index: &'static str,
}

const KILOGRAM_TABLES: [KilogramTable; 2] = [
    KilogramTable {
        name: "entries",
        create: "CREATE TABLE entries_in_grams (
			id              INTEGER PRIMARY KEY AUTOINCREMENT,
			recorded_at     TEXT    NOT NULL,
			weight_g        INTEGER NOT NULL,
			period_override TEXT,
			created_at      TEXT    NOT NULL
		)",
        copy: "INSERT INTO entries_in_grams (id, recorded_at, weight_g, period_override, created_at)
			SELECT id, recorded_at, CAST(ROUND(weight_kg * 1000) AS INTEGER), period_override, created_at FROM entries",
        index: "CREATE INDEX idx_entries_recorded_at ON entries (recorded_at)",
    },
    KilogramTable {
        name: "goals",
        create: "CREATE TABLE goals_in_grams (
			id             INTEGER PRIMARY KEY AUTOINCREMENT,
			weight_g       INTEGER NOT NULL,
			effective_from TEXT    NOT NULL,
			created_at     TEXT    NOT NULL
		)",
        copy: "INSERT INTO goals_in_grams (id, weight_g, effective_from, created_at)
			SELECT id, CAST(ROUND(weight_kg * 1000) AS INTEGER), effective_from, created_at FROM goals",
        index: "CREATE INDEX idx_goals_effective_from ON goals (effective_from)",
    },
];

/// Rebuilds `table` with whole grams, keeping every id, in one transaction:
/// interrupted, the original is untouched. Dropping the old table drops its
/// index, so the index is made again on the new one.
fn rebuild_in_grams(c: &mut Connection, table: &KilogramTable) -> Result<()> {
    let tx = c.transaction()?;
    tx.execute(table.create, [])?;
    tx.execute(table.copy, [])?;
    tx.execute(&format!("DROP TABLE {}", table.name), [])?;
    tx.execute(
        &format!("ALTER TABLE {0}_in_grams RENAME TO {0}", table.name),
        [],
    )?;
    tx.execute(table.index, [])?;
    tx.commit()?;
    Ok(())
}

fn has_table(c: &Connection, table: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
        [table],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

fn has_column(c: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = c.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>("name"))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names.iter().any(|n| n == column))
}

const SELECT_ENTRY: &str = "SELECT id, recorded_at, weight_g, period_override FROM entries";
const SELECT_GOAL: &str = "SELECT id, weight_g, effective_from FROM goals";
const SELECT_MARKER: &str = "SELECT id, date, note FROM markers";

fn entry(r: &Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get("id")?,
        recorded_at: r.get::<_, Stamp>("recorded_at")?.0,
        weight: r.get("weight_g")?,
        period_override: r.get("period_override")?,
    })
}

fn goal(r: &Row) -> rusqlite::Result<Goal> {
    Ok(Goal {
        id: r.get("id")?,
        weight: r.get("weight_g")?,
        effective_from: r.get::<_, Stamp>("effective_from")?.0,
    })
}

fn marker(r: &Row) -> rusqlite::Result<Marker> {
    Ok(Marker {
        id: r.get("id")?,
        date: r.get::<_, Stamp>("date")?.0,
        note: r.get("note")?,
    })
}

/// A timestamp column, in the stored format.
struct Stamp(Zoned);

impl ToSql for Stamp {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(clock::to_stored(&self.0).into())
    }
}

impl FromSql for Stamp {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        clock::from_stored(value.as_str()?)
            .map(Stamp)
            .map_err(|e| FromSqlError::Other(Box::new(e)))
    }
}

impl ToSql for Grams {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.0.into())
    }
}

impl FromSql for Grams {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value.as_i64().map(Grams)
    }
}

impl ToSql for Period {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for Period {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|_| FromSqlError::InvalidType)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::at;

    struct Fixture {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        Fixture { _dir: dir, path }
    }

    /// The one account most tests need.
    fn open_at(path: &Path) -> Book {
        Db::open(path).unwrap().book("me")
    }

    fn open() -> (Fixture, Book) {
        let f = fixture();
        let book = open_at(&f.path);
        (f, book)
    }

    fn fields(t: &str, g: i64, period: Option<Period>) -> EntryFields {
        EntryFields {
            recorded_at: at(t),
            weight: Grams(g),
            period_override: period,
        }
    }

    fn now() -> Zoned {
        Zoned::now()
    }

    impl Book {
        async fn entry(&self, id: i64) -> Result<Option<Entry>> {
            Ok(self.entries().await?.into_iter().find(|e| e.id == id))
        }

        async fn goal(&self, id: i64) -> Result<Option<Goal>> {
            Ok(self.goals().await?.into_iter().find(|g| g.id == id))
        }
    }

    #[tokio::test]
    async fn reopening_keeps_the_data() {
        let f = fixture();
        let db = open_at(&f.path);
        db.add_entry(fields("2026-08-16 07:30", 82400, None), &now())
            .await
            .unwrap();
        drop(db);
        assert_eq!(open_at(&f.path).entries().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn entries_round_trip() {
        let (_f, db) = open();
        let t = at("2026-08-16 07:30");
        let id = db
            .add_entry(fields("2026-08-16 07:30", 82400, None), &now())
            .await
            .unwrap();
        let got = db.entry(id).await.unwrap().unwrap();
        assert_eq!((got.weight, got.period_override), (Grams(82400), None));
        assert_eq!(got.recorded_at, t);

        assert!(
            db.update_entry(id, fields("2026-08-16 08:30", 81900, Some(Period::Evening)))
                .await
                .unwrap()
        );
        let got = db.entry(id).await.unwrap().unwrap();
        assert_eq!(
            (got.weight, got.period_override),
            (Grams(81900), Some(Period::Evening))
        );

        assert!(db.delete_entry(id, &at("2026-08-16 12:00")).await.unwrap());
        assert!(db.entry(id).await.unwrap().is_none());
        // Gone is gone: a second delete, or an update, finds nothing.
        assert!(!db.delete_entry(id, &at("2026-08-16 12:00")).await.unwrap());
        assert!(
            !db.update_entry(id, fields("2026-08-16 08:30", 1, None))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn entries_are_newest_first() {
        let (_f, db) = open();
        for t in ["2026-08-14 07:00", "2026-08-16 07:00", "2026-08-15 07:00"] {
            db.add_entry(fields(t, 82000, None), &now()).await.unwrap();
        }
        let times: Vec<_> = db
            .entries()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.recorded_at)
            .collect();
        assert!(times.is_sorted_by(|a, b| a >= b), "{times:?}");
        assert!(open().1.entries().await.unwrap().is_empty());
    }

    // Near midnight, where a mishandled conversion would shift the date and
    // the period.
    #[tokio::test]
    async fn timestamps_keep_their_local_wall_clock() {
        let (_f, db) = open();
        let id = db
            .add_entry(fields("2026-08-16 00:30", 82400, None), &now())
            .await
            .unwrap();
        let got = db.entry(id).await.unwrap().unwrap();
        assert_eq!((got.recorded_at.hour(), got.recorded_at.minute()), (0, 30));
        assert_eq!(got.period(), Period::Evening);
    }

    #[tokio::test]
    async fn goals_and_markers_round_trip() {
        let (_f, db) = open();
        let id = db
            .add_goal(Grams(78000), at("2026-08-01 00:00"), &now())
            .await
            .unwrap();
        assert_eq!(
            db.goal(id).await.unwrap().unwrap().effective_from,
            at("2026-08-01 00:00")
        );
        assert!(
            db.update_goal(id, Grams(76000), at("2026-08-01 00:00"))
                .await
                .unwrap()
        );
        assert_eq!(db.goal(id).await.unwrap().unwrap().weight, Grams(76000));
        assert!(db.delete_goal(id).await.unwrap());
        assert!(!db.delete_goal(id).await.unwrap());

        let id = db
            .add_marker(at("2026-08-10 00:00"), "started".into(), &now())
            .await
            .unwrap();
        assert_eq!(db.marker(id).await.unwrap().unwrap().note, "started");
        assert!(
            db.update_marker(id, at("2026-08-10 00:00"), "ended".into())
                .await
                .unwrap()
        );
        assert_eq!(db.markers().await.unwrap()[0].note, "ended");
        assert!(db.delete_marker(id).await.unwrap());
        assert!(!db.delete_marker(999).await.unwrap());
    }

    #[tokio::test]
    async fn import_skips_what_is_already_there() {
        let (_f, db) = open();
        db.add_entry(fields("2026-08-14 07:00", 84000, None), &now())
            .await
            .unwrap();
        let readings = vec![
            (at("2026-08-14 07:00"), Grams(84000)), // already recorded
            (at("2026-08-15 07:00"), Grams(83000)),
            (at("2026-08-15 07:00"), Grams(83500)), // twice in the file
        ];
        assert_eq!(db.import(readings, &now()).await.unwrap(), 1);
        assert_eq!(db.entries().await.unwrap().len(), 2);
        assert_eq!(db.import(vec![], &now()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn delete_everything_leaves_usable_tables() {
        let (_f, db) = open();
        db.add_entry(fields("2026-08-16 07:30", 82400, None), &now())
            .await
            .unwrap();
        db.add_goal(Grams(78000), at("2026-08-01 00:00"), &now())
            .await
            .unwrap();
        db.add_marker(at("2026-08-10 00:00"), "note".into(), &now())
            .await
            .unwrap();
        db.delete_everything().await.unwrap();
        assert!(db.entries().await.unwrap().is_empty());
        assert!(db.goals().await.unwrap().is_empty());
        assert!(db.markers().await.unwrap().is_empty());
        db.add_entry(fields("2026-08-17 07:30", 82000, None), &now())
            .await
            .unwrap();
    }

    async fn fill(book: &Book) {
        book.add_entry(fields("2026-08-16 07:30", 82400, None), &now())
            .await
            .unwrap();
        book.add_goal(Grams(78000), at("2026-08-01 00:00"), &now())
            .await
            .unwrap();
        book.add_marker(at("2026-08-10 00:00"), "note".into(), &now())
            .await
            .unwrap();
    }

    /// How many entries, goals and markers.
    async fn count(book: &Book) -> (usize, usize, usize) {
        (
            book.entries().await.unwrap().len(),
            book.goals().await.unwrap().len(),
            book.markers().await.unwrap().len(),
        )
    }

    // Every query there is, tried on somebody else's rows by their real ids.
    #[tokio::test]
    async fn accounts_never_touch_each_others_rows() {
        let (_f, sam) = open();
        let alex = sam.db.book("alex");
        fill(&sam).await;
        assert_eq!(count(&alex).await, (0, 0, 0));

        let entry = sam.entries().await.unwrap()[0].id;
        let goal = sam.goals().await.unwrap()[0].id;
        let marker = sam.markers().await.unwrap()[0].id;
        let day = || at("2026-01-01 00:00");
        let changed = fields("2026-01-01 07:00", 1, None);
        assert!(!alex.update_entry(entry, changed).await.unwrap());
        assert!(!alex.update_goal(goal, Grams(1), day()).await.unwrap());
        assert!(!alex.update_marker(marker, day(), "x".into()).await.unwrap());
        assert!(alex.marker(marker).await.unwrap().is_none());
        assert!(
            !alex
                .delete_entry(entry, &at("2026-08-16 12:00"))
                .await
                .unwrap()
        );
        assert!(!alex.delete_goal(goal).await.unwrap());
        assert!(!alex.delete_marker(marker).await.unwrap());
        // The same moment is a duplicate only within one account.
        let reading = vec![(at("2026-08-16 07:30"), Grams(90000))];
        assert_eq!(alex.import(reading, &now()).await.unwrap(), 1);
        alex.delete_everything().await.unwrap();

        assert_eq!(count(&alex).await, (0, 0, 0));
        assert_eq!(count(&sam).await, (1, 1, 1));
        assert_eq!(sam.entries().await.unwrap()[0].weight, Grams(82400));
        assert_eq!(sam.goals().await.unwrap()[0].weight, Grams(78000));
        assert_eq!(sam.markers().await.unwrap()[0].note, "note");
    }

    #[tokio::test]
    async fn a_deleted_account_takes_its_data_with_it() {
        let (_f, sam) = open();
        let alex = sam.db.book("alex");
        fill(&sam).await;
        fill(&alex).await;
        for _ in 0..2 {
            let gone = vec!["alex".to_string(), "never here".to_string()];
            sam.db.forget(gone).await.unwrap();
            assert_eq!(count(&alex).await, (0, 0, 0));
            assert_eq!(count(&sam).await, (1, 1, 1));
        }
    }

    // The file as the build before accounts left it.
    #[tokio::test]
    async fn data_from_before_accounts_waits_for_the_owner() {
        let f = fixture();
        seed(&f.path, SCHEMA);
        seed(
            &f.path,
            "PRAGMA user_version = 1;
             INSERT INTO entries VALUES (7, '2026-08-14T06:00:00Z', 81647, 'evening', 'x');
             INSERT INTO goals VALUES (3, 78000, '2026-07-31T23:00:00Z', 'x');
             INSERT INTO markers VALUES (5, '2026-07-31T23:00:00Z', 'started', 'x');",
        );
        let me = open_at(&f.path);
        assert_eq!(count(&me).await, (0, 0, 0), "nobody's until claimed");
        // Still waiting after a restart nobody signed in before.
        let db = Db::open(&f.path).unwrap();
        db.claim("me").await.unwrap();
        db.claim("somebody else").await.unwrap();
        assert_eq!(count(&db.book("me")).await, (1, 1, 1));
        assert_eq!(count(&db.book("somebody else")).await, (0, 0, 0));
        let e = db.book("me").entry(7).await.unwrap().unwrap();
        assert_eq!(
            (e.weight, e.period_override),
            (Grams(81647), Some(Period::Evening))
        );
        // And claimed for good.
        let again = Db::open(&f.path).unwrap();
        again.claim("somebody else").await.unwrap();
        assert_eq!(count(&again.book("me")).await, (1, 1, 1));
    }

    /// What existing rows look like on disk, written by the previous build.
    #[tokio::test]
    async fn reads_rows_in_the_stored_format() {
        let f = fixture();
        drop(Db::open(&f.path).unwrap());
        Connection::open(&f.path)
            .unwrap()
            .execute_batch(
                "INSERT INTO entries (owner, id, recorded_at, weight_g, period_override, created_at) VALUES
                    ('me', 7, '2026-08-14T06:00:00Z', 81647, 'evening', '2026-08-14T06:00:00Z');
                 INSERT INTO goals (owner, id, weight_g, effective_from, created_at) VALUES
                    ('me', 3, 78000, '2026-07-31T23:00:00Z', '2026-07-31T23:00:00Z');",
            )
            .unwrap();
        let db = open_at(&f.path);
        let e = db.entry(7).await.unwrap().unwrap();
        assert_eq!(
            e.recorded_at.timestamp(),
            "2026-08-14T06:00:00Z".parse().unwrap()
        );
        assert_eq!(
            (e.weight, e.period_override),
            (Grams(81647), Some(Period::Evening))
        );
        assert_eq!(db.goal(3).await.unwrap().unwrap().weight, Grams(78000));

        // And what this build writes is in the same shape.
        db.add_entry(
            fields("2026-08-16 07:30", 82400, None),
            &at("2026-08-16 07:31"),
        )
        .await
        .unwrap();
        let (recorded, created, period): (String, String, Option<String>) = Connection::open(
            &f.path,
        )
        .unwrap()
        .query_row(
            "SELECT recorded_at, created_at, period_override FROM entries ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
        assert_eq!(recorded, clock::to_stored(&at("2026-08-16 07:30")));
        assert!(
            recorded.ends_with(":00Z") && created.ends_with('Z'),
            "{recorded} {created}"
        );
        assert_eq!(period, None, "no override is NULL, not an empty string");
    }

    fn seed(path: &Path, sql: &str) {
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    }

    const OLDEST_SCHEMA: &str = "
        CREATE TABLE entries (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            recorded_at TEXT    NOT NULL,
            weight_kg   REAL    NOT NULL,
            created_at  TEXT    NOT NULL
        );
        INSERT INTO entries (recorded_at, weight_kg, created_at)
        VALUES ('2026-08-16T06:30:00Z', 82.4, '2026-08-16T06:30:00Z');";

    const KILOGRAM_SCHEMA: &str = "
        CREATE TABLE entries (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            recorded_at     TEXT    NOT NULL,
            weight_kg       REAL    NOT NULL,
            period_override TEXT,
            created_at      TEXT    NOT NULL
        );
        CREATE INDEX idx_entries_recorded_at ON entries (recorded_at);
        INSERT INTO entries (id, recorded_at, weight_kg, period_override, created_at) VALUES
            (1, '2026-08-14T06:00:00Z', 82.4,              NULL,      '2026-08-14T06:00:00Z'),
            (2, '2026-08-14T20:00:00Z', 83.1,              'evening', '2026-08-14T20:00:00Z'),
            (3, '2026-08-15T06:00:00Z', 81.64662660000001, NULL,      '2026-08-15T06:00:00Z');

        CREATE TABLE goals (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            weight_kg      REAL    NOT NULL,
            effective_from TEXT    NOT NULL,
            created_at     TEXT    NOT NULL
        );
        CREATE INDEX idx_goals_effective_from ON goals (effective_from);
        INSERT INTO goals (id, weight_kg, effective_from, created_at) VALUES
            (1, 78.0, '2026-08-01T00:00:00Z', '2026-08-01T00:00:00Z'),
            (2, 76.5, '2026-09-01T00:00:00Z', '2026-09-01T00:00:00Z');";

    // A database from before period_override and grams passes through both
    // steps, in order.
    #[tokio::test]
    async fn migrates_the_oldest_schema() {
        let f = fixture();
        seed(&f.path, OLDEST_SCHEMA);
        Db::open(&f.path).unwrap().claim("me").await.unwrap();
        let db = open_at(&f.path);
        let e = &db.entries().await.unwrap()[0];
        assert_eq!((e.weight, e.period_override), (Grams(82400), None));
        assert!(
            db.update_entry(
                e.id,
                fields("2026-08-16 07:30", 81500, Some(Period::Evening))
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn migrates_kilograms_to_grams() {
        let f = fixture();
        seed(&f.path, KILOGRAM_SCHEMA);
        Db::open(&f.path).unwrap().claim("me").await.unwrap();
        let db = open_at(&f.path);
        let mut entries = db.entries().await.unwrap();
        entries.sort_by_key(|e| e.id);
        let got: Vec<_> = entries
            .iter()
            .map(|e| (e.id, e.weight.0, e.period_override))
            .collect();
        // What a REAL column printed as 81.64662660000001 becomes an exact
        // 81647 g.
        assert_eq!(
            got,
            [
                (1, 82400, None),
                (2, 83100, Some(Period::Evening)),
                (3, 81647, None)
            ]
        );
        assert_eq!(
            entries[0].recorded_at.timestamp(),
            "2026-08-14T06:00:00Z".parse().unwrap()
        );
        let mut goals: Vec<_> = db
            .goals()
            .await
            .unwrap()
            .into_iter()
            .map(|g| (g.id, g.weight.0))
            .collect();
        goals.sort();
        assert_eq!(goals, [(1, 78000), (2, 76500)]);

        // Ids were kept, so new rows do not collide with them.
        let id = db
            .add_entry(fields("2026-08-16 07:00", 81000, None), &now())
            .await
            .unwrap();
        assert!(id > 3);

        // The indexes are the ones every query uses.
        let c = Connection::open(&f.path).unwrap();
        for index in ["idx_entries_owner", "idx_goals_owner"] {
            let found: Option<String> = c
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?",
                    [index],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert!(found.is_some(), "{index}");
        }
    }

    fn user_version(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn deleted_entries_are_kept_for_a_while() {
        let (_f, sam) = open();
        let add = async |t: &str, kg| {
            let fields = EntryFields {
                recorded_at: at(t),
                weight: Grams::from_kg(kg),
                period_override: Some(Period::Morning),
            };
            sam.add_entry(fields, &at(t)).await.unwrap()
        };
        let old = add("2026-08-01 07:00", 82.0).await;
        let new = add("2026-08-02 07:00", 81.0).await;
        assert!(
            sam.delete_entry(old, &at("2026-08-10 12:00"))
                .await
                .unwrap()
        );
        assert!(
            sam.delete_entry(new, &at("2026-08-20 12:00"))
                .await
                .unwrap()
        );
        let kept = async |now: &str| {
            let kept = sam.deleted_entries(&at(now)).await.unwrap();
            kept.iter().map(|e| e.id).collect::<Vec<_>>()
        };
        assert_eq!(kept("2026-09-09 11:00").await, [new, old]);
        assert_eq!(kept("2026-09-10 12:00").await, [new]);
        // Whoever deletes next clears out what is past keeping.
        let alex = sam.db.book("alex");
        alex.delete_entry(99, &at("2026-09-10 12:00"))
            .await
            .unwrap();
        assert!(!sam.restore_entry(old).await.unwrap());
        assert!(!alex.restore_entry(new).await.unwrap());
        // Imported again meanwhile: put back once, not twice.
        let again = add("2026-08-02 07:00", 81.0).await;
        assert!(sam.restore_entry(new).await.unwrap());
        assert_eq!(sam.entries().await.unwrap().len(), 1);
        // With the period it was given.
        assert!(
            sam.delete_entry(again, &at("2026-09-10 12:00"))
                .await
                .unwrap()
        );
        assert!(sam.restore_entry(again).await.unwrap());
        let back = sam.entries().await.unwrap().remove(0);
        assert_eq!(back.period_override, Some(Period::Morning));
    }

    #[test]
    fn migrations_are_valid() {
        migrations().validate().unwrap();
    }

    #[test]
    fn a_new_file_is_at_the_latest_version() {
        let (f, _db) = open();
        assert_eq!(user_version(&f.path), 4);
    }

    // Every file from before versioning is adopted, whatever shape it was in.
    #[test]
    fn unversioned_files_are_adopted() {
        for schema in [OLDEST_SCHEMA, KILOGRAM_SCHEMA] {
            let f = fixture();
            seed(&f.path, schema);
            drop(Db::open(&f.path).unwrap());
            assert_eq!(user_version(&f.path), 4);
        }
        // Already in grams.
        let f = fixture();
        seed(&f.path, SCHEMA);
        drop(Db::open(&f.path).unwrap());
        assert_eq!(user_version(&f.path), 4);
    }

    #[test]
    fn a_file_ahead_of_this_build_is_refused() {
        let (f, db) = open();
        drop(db);
        seed(&f.path, "PRAGMA user_version = 5");
        assert!(Db::open(&f.path).is_err());
    }

    #[tokio::test]
    async fn migrating_again_changes_nothing() {
        let f = fixture();
        seed(&f.path, KILOGRAM_SCHEMA);
        Db::open(&f.path).unwrap().claim("me").await.unwrap();
        for _ in 0..3 {
            let db = open_at(&f.path);
            let entries = db.entries().await.unwrap();
            assert_eq!(entries.len(), 3);
            assert!(
                entries.iter().all(|e| e.weight.0 > 1000),
                "grams converted twice"
            );
        }
    }

    #[test]
    fn connections_are_configured() {
        let (f, db) = open();
        assert_eq!(db.db.journal_mode().unwrap(), "wal");
        drop(db);
        // Stored in the file, so it holds across a reopen.
        let db = open_at(&f.path);
        assert_eq!(db.db.journal_mode().unwrap(), "wal");
        let timeout: i64 = db
            .db
            .pool
            .get()
            .unwrap()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }

    #[tokio::test]
    async fn backups_are_complete_and_self_contained() {
        let (_f, db) = open();
        for day in 0..5 {
            let t = format!("2026-08-1{day} 07:30");
            db.add_entry(fields(&t, 82000, Some(Period::Evening)), &now())
                .await
                .unwrap();
        }
        db.add_goal(Grams(78000), at("2026-08-01 00:00"), &now())
            .await
            .unwrap();
        db.add_marker(at("2026-08-10 00:00"), "started".into(), &now())
            .await
            .unwrap();

        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("backup.db");
        db.db.backup_to(&path).await.unwrap();
        assert!(!out.path().join("backup.db-wal").exists());

        // Writes still in the log are in the copy, and so is everything the
        // CSV cannot carry.
        let restored = open_at(&path);
        let entries = restored.entries().await.unwrap();
        assert_eq!(entries.len(), 5);
        assert!(
            entries
                .iter()
                .all(|e| e.period_override == Some(Period::Evening))
        );
        assert_eq!(restored.goals().await.unwrap().len(), 1);
        assert_eq!(restored.markers().await.unwrap()[0].note, "started");

        // The source carries on.
        db.add_entry(fields("2026-08-20 07:30", 82000, None), &now())
            .await
            .unwrap();
        assert_eq!(db.entries().await.unwrap().len(), 6);

        // An existing file is refused, and left alone.
        std::fs::write(out.path().join("taken.db"), "not a database").unwrap();
        assert!(db.db.backup_to(&out.path().join("taken.db")).await.is_err());
        assert_eq!(
            std::fs::read_to_string(out.path().join("taken.db")).unwrap(),
            "not a database"
        );
    }
}
