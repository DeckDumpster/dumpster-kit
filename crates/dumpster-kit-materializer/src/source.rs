//! The owner's side: the change log, the triggers that write it, and reading both.
//!
//! [`add`] and [`remove`] are the only writes ever made to an owner's file; they belong to the
//! site's deploy and migrations. Everything the running program does here is read-only.

use crate::{Declaration, Result, Table, View, file_stem_ok, io};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LOG: &str = "materializer_log";
const BUSY: Duration = Duration::from_secs(30);

const LOG_SQL: &str = "CREATE TABLE IF NOT EXISTS materializer_log(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    stamp TEXT NOT NULL DEFAULT (hex(randomblob(8))),
    at INTEGER NOT NULL DEFAULT (CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)),
    source TEXT,
    key,
    now TEXT
)";

/// One value as it travels in JSON. Reals keep every digit and blobs survive; a blob handed to
/// `json_object` as it is would fail the owner's own save.
fn encoded(expr: &str) -> String {
    format!(
        "CASE typeof(({expr})) WHEN 'real' THEN json_object('r', printf('%!.17g', ({expr}))) \
         WHEN 'blob' THEN json_object('b', hex(({expr}))) ELSE ({expr}) END"
    )
}

/// The row `r` as this view sees it: its declared values, or NULL if it fails the condition.
fn document(t: &Table) -> String {
    let values: Vec<String> = t
        .values
        .iter()
        .map(|(name, expr)| format!("'{name}', {}", encoded(expr)))
        .collect();
    format!(
        "CASE WHEN ({}) THEN json_object({}) END",
        t.condition,
        values.join(", ")
    )
}

/// Trigger name to SQL, for every table any view names.
pub fn triggers(decl: &Declaration) -> BTreeMap<String, String> {
    let keep = decl.settings.keep;
    let trim = format!("DELETE FROM {LOG} WHERE seq <= last_insert_rowid() - {keep};");
    let mut out = BTreeMap::new();
    for (table, key) in decl.source_tables() {
        let views: Vec<String> = decl
            .views
            .iter()
            .filter_map(|v| v.table(table).map(|t| (v, t)))
            .map(|(v, t)| format!("'{}', {}", v.name, document(t)))
            .collect();
        // The row is read back rather than taken from `new.*`, so `r.` means the same here and
        // in a build from the source.
        let entry = format!(
            "INSERT INTO {LOG}(source, key, now) VALUES('{table}', new.\"{key}\", \
             (SELECT json_object({}) FROM \"{table}\" AS r WHERE r.\"{key}\" = new.\"{key}\"));",
            views.join(", ")
        );
        let gone = format!("INSERT INTO {LOG}(source, key) VALUES('{table}', old.\"{key}\");");
        let moved = format!(
            "INSERT INTO {LOG}(source, key) SELECT '{table}', old.\"{key}\" WHERE old.\"{key}\" IS NOT new.\"{key}\";"
        );
        for (suffix, event, body) in [
            ("i", "INSERT", entry.clone()),
            ("u", "UPDATE", format!("{moved} {entry}")),
            ("d", "DELETE", gone),
        ] {
            let name = format!("materializer_{table}_{suffix}");
            let sql = format!(
                "CREATE TRIGGER {name} AFTER {event} ON \"{table}\" BEGIN {body} {trim} END"
            );
            out.insert(name, sql);
        }
    }
    out
}

fn installed(c: &Connection) -> rusqlite::Result<BTreeMap<String, String>> {
    c.prepare(
        "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'materializer\\_%' ESCAPE '\\'",
    )?
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

fn has_log(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        [LOG],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n == 1)
}

/// Whether the file carries exactly the declared log and triggers.
pub(crate) fn ready(c: &Connection, want: &BTreeMap<String, String>) -> rusqlite::Result<bool> {
    Ok(has_log(c)? && installed(c)? == *want)
}

/// A key that does not name one row would make two source rows one copied row.
fn key_is_unique(c: &Connection, table: &str, key: &str) -> rusqlite::Result<bool> {
    let primary: Vec<String> = c
        .prepare("SELECT name FROM pragma_table_info(?) WHERE pk > 0")?
        .query_map([table], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if primary == [key] {
        return Ok(true);
    }
    c.query_row(
        "SELECT count(*) FROM pragma_index_list(?1) l WHERE l.\"unique\" AND NOT l.partial
           AND (SELECT group_concat(i.name) FROM pragma_index_info(l.name) i) = ?2",
        [table, key],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

fn writer(path: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    c.busy_timeout(BUSY)?;
    Ok(c)
}

/// Adds the log and triggers to one owner's file, in one transaction. A file that already has
/// exactly these is left alone, so its copies are not built again. Returns whether it wrote.
pub fn add(decl: &Declaration, path: &Path) -> Result<bool> {
    let want = triggers(decl);
    let mut c = writer(path)?;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (table, key) in decl.source_tables() {
        if !key_is_unique(&tx, table, key)? {
            return Err(crate::Error::Refused(format!(
                "{}: `{key}` is not the primary key or a unique column of `{table}`",
                path.display()
            )));
        }
    }
    // Prepared against the file now, so a mistyped expression fails here and not in a save.
    for view in &decl.views {
        for t in &view.tables {
            tx.prepare(&select_rows(t))?;
        }
    }
    if ready(&tx, &want)? {
        return Ok(false);
    }
    for name in installed(&tx)?.keys() {
        tx.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
    }
    tx.execute_batch(LOG_SQL)?;
    for sql in want.values() {
        tx.execute_batch(sql)?;
    }
    // A first entry with a stamp of its own: a copy always has an entry to stop at.
    tx.execute_batch(&format!(
        "INSERT INTO {LOG}(source) VALUES(NULL);
         DELETE FROM {LOG} WHERE seq <= last_insert_rowid() - {};",
        decl.settings.keep
    ))?;
    tx.commit()?;
    Ok(true)
}

/// Removes the log and every trigger of ours, in one transaction: the site can keep writing.
pub fn remove(path: &Path) -> Result<()> {
    let mut c = writer(path)?;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for name in installed(&tx)?.keys() {
        tx.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
    }
    tx.execute_batch(&format!("DROP TABLE IF EXISTS {LOG}"))?;
    tx.commit()?;
    Ok(())
}

/// `<owners>/<owner>.sqlite`.
pub fn owner_file(decl: &Declaration, owner: &str) -> PathBuf {
    decl.owners.join(format!("{owner}.sqlite"))
}

/// Every owner that has a file.
pub fn owners(decl: &Declaration) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&decl.owners).map_err(io(&decl.owners))? {
        let name = entry.map_err(io(&decl.owners))?.file_name();
        if let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".sqlite"))
            && file_stem_ok(stem)
        {
            out.push(stem.to_string());
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) fn reader(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.busy_timeout(Duration::from_secs(5))?;
    Ok(c)
}

/// A place in a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub seq: i64,
    pub stamp: String,
}

pub(crate) fn head(c: &Connection) -> rusqlite::Result<Place> {
    Ok(c.query_row(
        &format!("SELECT seq, stamp FROM {LOG} ORDER BY seq DESC LIMIT 1"),
        [],
        |r| {
            Ok(Place {
                seq: r.get(0)?,
                stamp: r.get(1)?,
            })
        },
    )
    .optional()?
    .unwrap_or(Place {
        seq: 0,
        stamp: String::new(),
    }))
}

pub(crate) fn holds(c: &Connection, place: &Place) -> rusqlite::Result<bool> {
    c.query_row(
        &format!("SELECT count(*) FROM {LOG} WHERE seq = ? AND stamp = ?"),
        (place.seq, &place.stamp),
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n == 1)
}

pub(crate) fn oldest_seq(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row(
        &format!("SELECT coalesce(min(seq), 0) FROM {LOG}"),
        [],
        |r| r.get(0),
    )
}

/// When the oldest entry after `seq` was written, in milliseconds.
pub(crate) fn waiting_since(c: &Connection, seq: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        &format!("SELECT at FROM {LOG} WHERE seq > ? ORDER BY seq LIMIT 1"),
        [seq],
        |r| r.get(0),
    )
    .optional()
}

pub(crate) fn waiting(c: &Connection, seq: i64) -> rusqlite::Result<i64> {
    c.query_row(
        &format!("SELECT count(*) FROM {LOG} WHERE seq > ?"),
        [seq],
        |r| r.get(0),
    )
}

/// One row to put into a copy, or with no values to take out of it.
pub(crate) struct Change {
    pub table: String,
    pub key: Value,
    pub values: Option<serde_json::Map<String, serde_json::Value>>,
}

fn parse(column: usize, text: &str) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn object(v: serde_json::Value) -> Option<serde_json::Map<String, serde_json::Value>> {
    match v {
        serde_json::Value::Object(m) => Some(m),
        _ => None,
    }
}

/// Up to `limit` of the view's changes after `after`, and the place they bring a copy to.
pub(crate) fn entries(
    c: &Connection,
    view: &View,
    after: &Place,
    limit: u64,
) -> rusqlite::Result<(Vec<Change>, Place)> {
    let mut stmt = c.prepare(&format!(
        "SELECT seq, stamp, source, key, now FROM {LOG} WHERE seq > ? ORDER BY seq LIMIT ?"
    ))?;
    let mut rows = stmt.query((after.seq, limit.min(i64::MAX as u64) as i64))?;
    let mut place = after.clone();
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        place = Place {
            seq: r.get(0)?,
            stamp: r.get(1)?,
        };
        let Some(table) = r.get::<_, Option<String>>(2)? else {
            continue;
        };
        if view.table(&table).is_none() {
            continue;
        }
        let values = match r.get::<_, Option<String>>(4)? {
            Some(text) => object(parse(4, &text)?)
                .and_then(|mut m| m.remove(&view.name))
                .and_then(object),
            None => None,
        };
        out.push(Change {
            table,
            key: r.get(3)?,
            values,
        });
    }
    Ok((out, place))
}

fn select_rows(t: &Table) -> String {
    format!(
        "SELECT r.\"{}\", {} FROM \"{}\" AS r",
        t.key,
        document(t),
        t.name
    )
}

/// Every row of the source that belongs in the view.
pub(crate) fn all_rows(c: &Connection, view: &View) -> rusqlite::Result<Vec<Change>> {
    let mut out = Vec::new();
    for t in &view.tables {
        let mut stmt = c.prepare(&select_rows(t))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            if let Some(text) = r.get::<_, Option<String>>(1)? {
                out.push(Change {
                    table: t.name.clone(),
                    key: r.get(0)?,
                    values: object(parse(1, &text)?),
                });
            }
        }
    }
    Ok(out)
}
