//! A copy file: one table for each source table, and the place saved for each owner.

use crate::source::{Change, Place};
use crate::{Result, View, file_stem_ok, io};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const OURS: &str = "CREATE TABLE IF NOT EXISTS materializer_schema(print TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS materializer_progress(
    owner TEXT PRIMARY KEY, seq INTEGER NOT NULL, stamp TEXT NOT NULL, structure INTEGER NOT NULL,
    print TEXT NOT NULL, again TEXT, built_at INTEGER NOT NULL, built_reason TEXT NOT NULL
)";

/// What a copy knows about one owner.
#[derive(Debug, Clone)]
pub(crate) struct Progress {
    pub place: Place,
    pub structure: i64,
    /// Empty when the copy must be built again, with the reason in `again`.
    pub print: String,
    pub again: Option<String>,
    pub built_at: i64,
    pub built_reason: String,
}

pub(crate) fn path(view: &View, copy: &str) -> PathBuf {
    view.copies.join(format!("{copy}.sqlite"))
}

/// The copy files a view has.
pub(crate) fn names(view: &View) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&view.copies).map_err(io(&view.copies))? {
        let name = entry.map_err(io(&view.copies))?.file_name();
        if let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".sqlite"))
            && file_stem_ok(stem)
        {
            out.push(stem.to_string());
        }
    }
    Ok(out)
}

pub(crate) fn delete_file(view: &View, copy: &str) -> Result<()> {
    let db = path(view, copy);
    for suffix in ["-wal", "-shm", ""] {
        let mut file = db.clone().into_os_string();
        file.push(suffix);
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(io(Path::new(&file))(e));
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn open(view: &View, copy: &str) -> rusqlite::Result<Connection> {
    let c = Connection::open(path(view, copy))?;
    c.busy_timeout(Duration::from_secs(5))?;
    // secure_delete: a row that leaves a copy leaves its bytes too.
    c.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA secure_delete=ON;",
    )?;
    Ok(c)
}

/// For `explain`: looks without changing anything.
pub(crate) fn open_read_only(view: &View, copy: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path(view, copy), OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn create_table(view: &View) -> String {
    let mut sql = String::new();
    for t in &view.tables {
        let mut columns = vec![
            "owner TEXT NOT NULL".to_string(),
            format!("\"{}\" NOT NULL", t.key),
        ];
        columns.extend(t.values.keys().map(|c| format!("\"{c}\"")));
        sql += &format!(
            "CREATE TABLE \"{}\"({}, PRIMARY KEY(owner, \"{}\")) WITHOUT ROWID;",
            t.name,
            columns.join(", "),
            t.key
        );
        for (n, index) in t.indexes.iter().enumerate() {
            let on: Vec<String> = index.iter().map(|c| format!("\"{c}\"")).collect();
            sql += &format!(
                "CREATE INDEX \"materializer_{}_{n}\" ON \"{}\"({});",
                t.name,
                t.name,
                on.join(", ")
            );
        }
    }
    sql
}

/// The declaration the file's tables were made from, if it has any.
pub(crate) fn made_from(c: &Connection) -> rusqlite::Result<Option<String>> {
    let ours: i64 = c.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name = 'materializer_schema'",
        [],
        |r| r.get(0),
    )?;
    if ours == 0 {
        return Ok(None);
    }
    c.query_row("SELECT print FROM materializer_schema", [], |r| r.get(0))
        .optional()
}

/// Makes the tables for the view as declared now. Old tables go, with everything in them; who the
/// copy held is kept, marked to be built again.
pub(crate) fn lay_out(c: &mut Connection, view: &View) -> rusqlite::Result<()> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(OURS)?;
    let old: Vec<String> = tx
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table'
             AND name NOT IN ('materializer_schema', 'materializer_progress')
             AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for name in old {
        tx.execute_batch(&format!("DROP TABLE \"{}\"", name.replace('"', "\"\"")))?;
    }
    tx.execute_batch(&create_table(view))?;
    tx.execute("DELETE FROM materializer_schema", [])?;
    tx.execute("INSERT INTO materializer_schema VALUES(?)", [view.print()])?;
    tx.execute(
        "UPDATE materializer_progress SET print = '', again = 'declaration'",
        [],
    )?;
    tx.commit()
}

pub(crate) fn progress(c: &Connection) -> rusqlite::Result<BTreeMap<String, Progress>> {
    c.prepare(
        "SELECT owner, seq, stamp, structure, print, again, built_at, built_reason FROM materializer_progress",
    )?
    .query_map([], |r| {
        Ok((
            r.get(0)?,
            Progress {
                place: Place {
                    seq: r.get(1)?,
                    stamp: r.get(2)?,
                },
                structure: r.get(3)?,
                print: r.get(4)?,
                again: r.get(5)?,
                built_at: r.get(6)?,
                built_reason: r.get(7)?,
            },
        ))
    })?
    .collect()
}

/// Marks one owner, or all, to be built again.
pub(crate) fn build_again(
    c: &Connection,
    owner: Option<&str>,
    reason: &str,
) -> rusqlite::Result<usize> {
    c.execute(
        "UPDATE materializer_progress SET print = '', again = ?1 WHERE ?2 IS NULL OR owner = ?2",
        (reason, owner),
    )
}

fn decoded(v: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Integer((*b).into()),
        J::Number(n) => match n.as_i64() {
            Some(i) => Value::Integer(i),
            None => Value::Real(n.as_f64().unwrap_or_default()),
        },
        J::String(s) => Value::Text(s.clone()),
        J::Array(_) => Value::Text(v.to_string()),
        J::Object(m) => {
            if let Some(r) = m.get("r").and_then(J::as_str).and_then(|s| s.parse().ok()) {
                Value::Real(r)
            } else if let Some(hex) = m.get("b").and_then(J::as_str) {
                Value::Blob(
                    hex.as_bytes()
                        .chunks(2)
                        .filter_map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
                        .collect(),
                )
            } else {
                Value::Text(v.to_string())
            }
        }
    }
}

fn delete_owner(tx: &Transaction, view: &View, owner: &str) -> rusqlite::Result<usize> {
    let mut n = 0;
    for t in &view.tables {
        n += tx.execute(
            &format!("DELETE FROM \"{}\" WHERE owner = ?", t.name),
            [owner],
        )?;
    }
    Ok(n)
}

/// Takes one owner out of a copy.
pub(crate) fn forget(c: &mut Connection, view: &View, owner: &str) -> rusqlite::Result<()> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    delete_owner(&tx, view, owner)?;
    tx.execute("DELETE FROM materializer_progress WHERE owner = ?", [owner])?;
    tx.commit()
}

/// Applies the changes and saves the place, in one transaction. With `rebuilt` the changes are
/// the whole source and replace whatever the copy held. Returns whether any row was removed.
pub(crate) fn apply(
    c: &mut Connection,
    view: &View,
    owner: &str,
    changes: &[Change],
    saved: &Progress,
    rebuilt: bool,
) -> rusqlite::Result<bool> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut removed = 0;
    if rebuilt {
        removed += delete_owner(&tx, view, owner)?;
    }
    for change in changes {
        let Some(t) = view.table(&change.table) else {
            continue;
        };
        match &change.values {
            None => {
                removed += tx
                    .prepare_cached(&format!(
                        "DELETE FROM \"{}\" WHERE owner = ? AND \"{}\" = ?",
                        t.name, t.key
                    ))?
                    .execute((owner, &change.key))?;
            }
            Some(values) => {
                let marks = vec!["?"; t.values.len() + 2].join(", ");
                let mut names = vec!["owner".to_string(), format!("\"{}\"", t.key)];
                names.extend(t.values.keys().map(|c| format!("\"{c}\"")));
                let mut row = vec![Value::Text(owner.into()), change.key.clone()];
                // Only the declared columns, whatever the entry carries.
                row.extend(
                    t.values
                        .keys()
                        .map(|c| values.get(c).map_or(Value::Null, decoded)),
                );
                tx.prepare_cached(&format!(
                    "INSERT OR REPLACE INTO \"{}\"({}) VALUES({marks})",
                    t.name,
                    names.join(", ")
                ))?
                .execute(rusqlite::params_from_iter(row))?;
            }
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO materializer_progress VALUES(?,?,?,?,?,NULL,?,?)",
        (
            owner,
            saved.place.seq,
            &saved.place.stamp,
            saved.structure,
            &saved.print,
            saved.built_at,
            &saved.built_reason,
        ),
    )?;
    tx.commit()?;
    Ok(removed > 0)
}

/// Empties the write-ahead log, so removed rows do not linger in it. False while a reader is in
/// the way.
pub(crate) fn scrub(c: &Connection) -> rusqlite::Result<bool> {
    c.busy_timeout(Duration::ZERO)?;
    let busy: i64 = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    c.busy_timeout(Duration::from_secs(5))?;
    Ok(busy == 0)
}
