//! What the program keeps for itself, in the state directory: the last error of each copy (read
//! by `explain`) and the requests to build a copy again (written by `rebuild`).

use crate::{Declaration, Result, io};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    pub view: String,
    pub copy: String,
    pub owner: Option<String>,
}

pub(crate) fn requests_dir(decl: &Declaration) -> PathBuf {
    decl.state.join("requests")
}

fn database(decl: &Declaration) -> PathBuf {
    decl.state.join("state.sqlite")
}

pub(crate) fn write_request(decl: &Declaration, request: &Request) -> Result<()> {
    let dir = requests_dir(decl);
    std::fs::create_dir_all(&dir).map_err(io(&dir))?;
    let name = format!(
        "{}-{}.json",
        std::process::id(),
        std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
            .as_nanos()
    );
    let partial = dir.join(format!(".{name}"));
    let body = serde_json::to_vec(request).expect("a request serialises");
    std::fs::write(&partial, body).map_err(io(&partial))?;
    std::fs::rename(&partial, dir.join(name)).map_err(io(&partial))
}

/// Takes every waiting request. One that cannot be read is dropped.
pub(crate) fn take_requests(decl: &Declaration) -> Result<Vec<Request>> {
    let dir = requests_dir(decl);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(io(&dir))? {
        let path = entry.map_err(io(&dir))?.path();
        if path.extension().is_none_or(|e| e != "json")
            || path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        let body = std::fs::read(&path).map_err(io(&path))?;
        std::fs::remove_file(&path).map_err(io(&path))?;
        out.extend(serde_json::from_slice(&body).ok());
    }
    Ok(out)
}

pub(crate) struct Problems(Connection);

impl Problems {
    pub fn open(decl: &Declaration) -> Result<Problems> {
        let c = Connection::open(database(decl))?;
        c.busy_timeout(Duration::from_secs(5))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS problem(
                view TEXT, copy TEXT, owner TEXT, at INTEGER, kind TEXT, text TEXT,
                PRIMARY KEY(view, copy, owner))",
        )?;
        Ok(Problems(c))
    }

    /// `copy` and `owner` are empty for a problem of the whole view.
    pub fn record(
        &self,
        (view, copy, owner): (&str, &str, &str),
        at: i64,
        kind: &str,
        text: &str,
    ) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO problem VALUES(?,?,?,?,?,?)",
            (view, copy, owner, at, kind, text),
        )?;
        Ok(())
    }

    pub fn clear(&self, (view, copy, owner): (&str, &str, &str)) -> rusqlite::Result<()> {
        self.0.execute(
            "DELETE FROM problem WHERE view = ? AND copy = ? AND owner = ?",
            (view, copy, owner),
        )?;
        Ok(())
    }

    pub fn keys(&self) -> rusqlite::Result<Vec<(String, String, String)>> {
        self.0
            .prepare("SELECT view, copy, owner FROM problem")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }
}

/// The recorded error for one place, without creating anything.
pub(crate) fn last_error(
    decl: &Declaration,
    (view, copy, owner): (&str, &str, &str),
) -> Result<Option<(i64, String, String)>> {
    if !database(decl).exists() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(database(decl), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(c.query_row(
        "SELECT at, kind, text FROM problem WHERE view = ? AND copy = ? AND owner = ?",
        (view, copy, owner),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?)
}
