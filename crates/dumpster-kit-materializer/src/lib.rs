//! Keeps read-only copies of rows right, everywhere they are needed.
//!
//! A [`Declaration`] names views. From it come the triggers that add one entry per changed row to
//! a log in the owner's own file ([`source`]), and the program that applies the log to the copies
//! ([`run`]). The program only reads owners' files and is the only writer of the copies.
//!
//! The rule: a copy goes on from its saved place only if the structure of the owner's file, the
//! view declaration and the entry it stopped at (by its stamp) are all unchanged. Otherwise it is
//! built again from the source.

mod copies;
mod declaration;
mod engine;
mod run;
pub mod source;
mod state;

pub use declaration::{Declaration, Permissions, Settings, Table, View};
pub use engine::{explain, request_rebuild};
pub use run::run;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}: {1}")]
    Io(std::path::PathBuf, std::io::Error),
    #[error("declaration: {0}")]
    Declaration(String),
    #[error("{0}")]
    Refused(String),
}

pub type Result<T> = std::result::Result<T, Error>;

fn io(path: &std::path::Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| Error::Io(path.to_path_buf(), e)
}

/// A name that is safe as a file stem: an owner or a copy.
fn file_stem_ok(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\0'])
}
