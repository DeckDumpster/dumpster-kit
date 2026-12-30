//! The view declaration: a TOML file, so a site in any language can use the program.
//!
//! ```toml
//! site = "example.com"        # labels the pushed metrics
//! owners = "owners"           # <owner>.sqlite, one file per owner
//! state = "materializer"      # the program's lock, errors and rebuild requests
//!
//! [settings]                  # all optional, see [`Settings`]
//!
//! [[view]]
//! name = "friends_cards"
//! copies = "friends"          # <copy>.sqlite, written only by the program
//!
//! [view.permissions]
//! file = "sharing.sqlite"     # no file: nobody is allowed
//! query = "SELECT viewer, owner FROM may"   # (copy, owner) rows
//!
//! [[view.table]]
//! name = "collection"
//! key = "id"                  # the table's primary key or a unique column
//! where = "r.status = 'owned'"             # `r` is the row; default all
//! values = { printing = "r.printing_id" }  # only these travel
//! indexes = [["printing"]]
//! ```
//!
//! Relative paths are taken from the declaration file's directory.

use crate::{Error, Result, io};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    pub site: String,
    pub owners: PathBuf,
    pub state: PathBuf,
    #[serde(default)]
    pub settings: Settings,
    #[serde(rename = "view")]
    pub views: Vec<View>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Entries each log keeps. A copy further behind is built again.
    pub keep: u64,
    /// Most log entries applied to one copy before the others get a turn.
    pub batch: u64,
    /// How long a burst of writes is gathered into one batch.
    pub gather_ms: u64,
    /// The widening gaps after which the loop looks again before it sleeps.
    pub gaps_ms: Vec<u64>,
    /// How often every log is compared with every copy.
    pub check_seconds: u64,
    /// Below this much free disk, no new copy is made.
    pub min_free_bytes: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            keep: 20_000,
            batch: 1_000,
            gather_ms: 100,
            gaps_ms: vec![200, 400, 800, 1600],
            check_seconds: 60,
            min_free_bytes: 10_000_000_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub name: String,
    pub copies: PathBuf,
    pub permissions: Permissions,
    #[serde(rename = "table")]
    pub tables: Vec<Table>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub file: PathBuf,
    pub query: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub name: String,
    pub key: String,
    /// A row that fails this counts as deleted.
    #[serde(rename = "where", default = "every_row")]
    pub condition: String,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
    #[serde(default)]
    pub indexes: Vec<Vec<String>>,
}

fn every_row() -> String {
    "1".into()
}

/// The copy layout this program writes; a change builds every copy again.
const FORMAT: u32 = 1;

impl View {
    /// Changes when anything that decides a copy's contents or layout changes.
    pub(crate) fn print(&self) -> String {
        let text = serde_json::to_string(&(FORMAT, &self.tables)).expect("tables serialise");
        Sha256::digest(text)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub(crate) fn table(&self, name: &str) -> Option<&Table> {
        self.tables.iter().find(|t| t.name == name)
    }
}

fn identifier(what: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && !s.to_ascii_lowercase().starts_with("materializer_")
        && !s.to_ascii_lowercase().starts_with("sqlite_");
    if ok {
        Ok(())
    } else {
        Err(Error::Declaration(format!(
            "{what} `{s}` must be letters, digits and _, not starting with a digit, `sqlite_` or `materializer_`"
        )))
    }
}

fn check(ok: bool, message: impl FnOnce() -> String) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::Declaration(message()))
    }
}

impl Declaration {
    pub fn load(path: &Path) -> Result<Declaration> {
        let text = std::fs::read_to_string(path).map_err(io(path))?;
        let mut d: Declaration =
            toml::from_str(&text).map_err(|e| Error::Declaration(e.to_string()))?;
        let base = std::path::absolute(path).map_err(io(path))?;
        let base = base.parent().unwrap_or(Path::new("/"));
        d.owners = base.join(&d.owners);
        d.state = base.join(&d.state);
        for v in &mut d.views {
            v.copies = base.join(&v.copies);
            v.permissions.file = base.join(&v.permissions.file);
        }
        d.validate()?;
        Ok(d)
    }

    fn validate(&self) -> Result<()> {
        check(!self.views.is_empty(), || "no view".into())?;
        check(self.settings.keep > 0 && self.settings.batch > 0, || {
            "keep and batch must be at least 1".into()
        })?;
        check(self.settings.check_seconds > 0, || {
            "check_seconds must be at least 1".into()
        })?;
        let mut names = BTreeSet::new();
        // The program deletes copy files nobody may have, so a copies directory holds nothing else.
        let mut dirs: BTreeSet<&Path> = [self.owners.as_path(), self.state.as_path()].into();
        let mut keys: BTreeMap<&str, &str> = BTreeMap::new();
        for v in &self.views {
            identifier("view", &v.name)?;
            check(names.insert(&v.name), || {
                format!("view `{}` is declared twice", v.name)
            })?;
            check(dirs.insert(&v.copies), || {
                format!("view `{}`: copies needs a directory of its own", v.name)
            })?;
            check(v.permissions.file.parent() != Some(&v.copies), || {
                format!(
                    "view `{}`: the permissions file cannot be among the copies",
                    v.name
                )
            })?;
            let mut tables = BTreeSet::new();
            for t in &v.tables {
                identifier("table", &t.name)?;
                identifier("key", &t.key)?;
                check(tables.insert(&t.name), || {
                    format!("view `{}` names `{}` twice", v.name, t.name)
                })?;
                check(*keys.entry(&t.name).or_insert(&t.key) == t.key, || {
                    format!(
                        "table `{}` has two different keys; one log entry carries one",
                        t.name
                    )
                })?;
                for column in t.values.keys() {
                    identifier("value", column)?;
                    check(column != "owner" && *column != t.key, || {
                        format!("`{}`: a value cannot be called `{column}`", t.name)
                    })?;
                }
                for index in &t.indexes {
                    check(
                        !index.is_empty()
                            && index
                                .iter()
                                .all(|c| c == "owner" || *c == t.key || t.values.contains_key(c)),
                        || {
                            format!(
                                "`{}`: an index names a column the copy does not have",
                                t.name
                            )
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Every source table any view names, with its key.
    pub(crate) fn source_tables(&self) -> BTreeMap<&str, &str> {
        self.views
            .iter()
            .flat_map(|v| &v.tables)
            .map(|t| (t.name.as_str(), t.key.as_str()))
            .collect()
    }
}
