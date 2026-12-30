//! A deckdumpster-shaped site on real files, and the real program run against it. The view is the
//! design's friends' cards, with a one-deck link beside it.
#![allow(dead_code)]

use dumpster_kit_materializer::{Declaration, source};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

pub const BINARY: &str = env!("CARGO_BIN_EXE_dumpster-kit-materializer");
pub const OWNERS: [&str; 3] = ["ann", "ben", "cy"];
pub const FRIENDS: [&str; 3] = ["f1", "f2", "f3"];
pub const LINKS: [&str; 1] = ["l1"];

const SCHEMA: &str = "
CREATE TABLE collection(id INTEGER PRIMARY KEY AUTOINCREMENT, printing_id TEXT, finish TEXT,
    condition TEXT, language TEXT, status TEXT, binder_id INT, box_id INT, purchase_price TEXT, notes TEXT);
CREATE TABLE deck_cards(id INTEGER PRIMARY KEY AUTOINCREMENT, deck_id INT, collection_id INT, printing_id TEXT, zone TEXT);
CREATE TABLE cube_copies(collection_id INTEGER PRIMARY KEY, cube_id INT);
CREATE TRIGGER follow BEFORE DELETE ON collection BEGIN
    DELETE FROM deck_cards WHERE collection_id = old.id;
    DELETE FROM cube_copies WHERE collection_id = old.id;
END;";

#[derive(Clone)]
pub struct Settings {
    pub keep: u64,
    pub batch: u64,
    pub gaps_ms: Vec<u64>,
    pub check_seconds: u64,
    pub min_free_bytes: i64,
    /// Whether friends see the language: a declaration change.
    pub language: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            keep: 150,
            batch: 40,
            gaps_ms: vec![200, 400, 800, 1600],
            check_seconds: 3600,
            min_free_bytes: 0,
            language: true,
        }
    }
}

pub struct Site {
    pub dir: tempfile::TempDir,
    pub settings: Settings,
}

pub fn open(path: &Path) -> Connection {
    let c = Connection::open(path).unwrap();
    c.busy_timeout(Duration::from_secs(30)).unwrap();
    c
}

pub fn read_only(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.busy_timeout(Duration::from_secs(30))?;
    Ok(c)
}

pub fn rows(c: &Connection, sql: &str, param: Option<&str>) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = c.prepare(sql)?;
    let n = stmt.column_count();
    stmt.query_map(rusqlite::params_from_iter(param), |r| {
        (0..n).map(|i| r.get(i)).collect()
    })?
    .collect()
}

impl Site {
    /// Owner files with `cards` cards each, no log yet, and nobody allowed anything.
    pub fn new(settings: Settings, cards: usize) -> Site {
        let site = Site {
            dir: tempfile::tempdir().unwrap(),
            settings,
        };
        std::fs::create_dir(site.path("owners")).unwrap();
        std::fs::create_dir(site.path("state")).unwrap();
        for owner in OWNERS {
            let mut c = open(&site.owner(owner));
            c.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            c.execute_batch(SCHEMA).unwrap();
            let tx = c.transaction().unwrap();
            for i in 0..cards {
                tx.execute(
                    "INSERT INTO collection(printing_id, finish, condition, language, status, purchase_price, notes)
                     VALUES(?, 'nonfoil', 'Near Mint', 'English', 'owned', 'SECRET-PRICE', 'SECRET-NOTE')",
                    [format!("p{}", i % 40)],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        open(&site.path("sharing.sqlite"))
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE may(viewer TEXT, owner TEXT, PRIMARY KEY(viewer, owner));
                 CREATE TABLE links(link TEXT, owner TEXT, PRIMARY KEY(link, owner));",
            )
            .unwrap();
        site.write_declaration();
        site
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn owner(&self, owner: &str) -> PathBuf {
        self.path(&format!("owners/{owner}.sqlite"))
    }

    pub fn friend_copy(&self, copy: &str) -> PathBuf {
        self.path(&format!("friends/{copy}.sqlite"))
    }

    pub fn declaration_file(&self) -> PathBuf {
        self.path("site.toml")
    }

    pub fn write_declaration(&self) {
        let s = &self.settings;
        let language = if s.language {
            "language = \"r.language\""
        } else {
            ""
        };
        let toml = format!(
            r#"
site = "test"
owners = "owners"
state = "state"

[settings]
keep = {keep}
batch = {batch}
gaps_ms = {gaps:?}
check_seconds = {check}
min_free_bytes = {free}

[[view]]
name = "friends_cards"
copies = "friends"

[view.permissions]
file = "sharing.sqlite"
query = "SELECT viewer, owner FROM may"

[[view.table]]
name = "collection"
key = "id"
where = "r.status IN ('owned', 'listed')"
indexes = [["printing_id", "owner"]]

[view.table.values]
printing_id = "r.printing_id"
finish = "r.finish"
condition = "r.condition"
{language}
listed = "r.status = 'listed'"
stored = "r.binder_id IS NOT NULL OR r.box_id IS NOT NULL"

[[view.table]]
name = "deck_cards"
key = "id"
where = "r.collection_id IS NOT NULL"
values = {{ card = "r.collection_id" }}

[[view.table]]
name = "cube_copies"
key = "collection_id"

[[view]]
name = "deck_link"
copies = "links"

[view.permissions]
file = "sharing.sqlite"
query = "SELECT link, owner FROM links"

[[view.table]]
name = "deck_cards"
key = "id"
where = "r.deck_id = 2"
values = {{ printing_id = "r.printing_id", zone = "r.zone" }}
"#,
            keep = s.keep,
            batch = s.batch,
            gaps = s.gaps_ms,
            check = s.check_seconds,
            free = s.min_free_bytes,
        );
        std::fs::write(self.declaration_file(), toml).unwrap();
    }

    pub fn declaration(&self) -> Declaration {
        Declaration::load(&self.declaration_file()).unwrap()
    }

    /// Adds the log and triggers, as a deploy or migration does.
    pub fn install(&self, owner: &str) {
        source::add(&self.declaration(), &self.owner(owner)).unwrap();
    }

    pub fn install_all(&self) {
        OWNERS.iter().for_each(|o| self.install(o));
    }

    pub fn sql(&self, file: &str, sql: &str) {
        open(&self.path(file)).execute_batch(sql).unwrap();
    }

    pub fn allow(&self, viewer: &str, owner: &str) {
        self.sql(
            "sharing.sqlite",
            &format!("INSERT OR IGNORE INTO may VALUES('{viewer}', '{owner}')"),
        );
    }

    pub fn link(&self, link: &str, owner: &str) {
        self.sql(
            "sharing.sqlite",
            &format!("INSERT OR IGNORE INTO links VALUES('{link}', '{owner}')"),
        );
    }

    /// Every copy against its source, by queries of the test's own.
    pub fn differences(&self) -> Result<(), String> {
        let language = if self.settings.language {
            ", language"
        } else {
            ""
        };
        let friends = [
            (
                "collection",
                format!("id, printing_id, finish, condition{language}, listed, stored"),
                format!(
                    "SELECT id, printing_id, finish, condition{language}, status = 'listed',
                       binder_id IS NOT NULL OR box_id IS NOT NULL
                     FROM collection WHERE status IN ('owned', 'listed') ORDER BY id"
                ),
            ),
            (
                "deck_cards",
                "id, card".to_string(),
                "SELECT id, collection_id FROM deck_cards WHERE collection_id IS NOT NULL ORDER BY id"
                    .to_string(),
            ),
            (
                "cube_copies",
                "collection_id".to_string(),
                "SELECT collection_id FROM cube_copies ORDER BY 1".to_string(),
            ),
        ];
        let links = [(
            "deck_cards",
            "id, printing_id, zone".to_string(),
            "SELECT id, printing_id, zone FROM deck_cards WHERE deck_id = 2 ORDER BY id"
                .to_string(),
        )];
        let sharing = read_only(&self.path("sharing.sqlite")).map_err(|e| e.to_string())?;
        for (dir, table, key, copies, tables) in [
            ("friends", "may", "viewer", &FRIENDS[..], &friends[..]),
            ("links", "links", "link", &LINKS[..], &links[..]),
        ] {
            for copy in copies {
                let allowed = rows(
                    &sharing,
                    &format!("SELECT owner FROM {table} WHERE {key} = ? ORDER BY 1"),
                    Some(copy),
                )
                .map_err(|e| e.to_string())?;
                let file = self.path(&format!("{dir}/{copy}.sqlite"));
                if allowed.is_empty() {
                    if file.exists() {
                        return Err(format!("{dir}/{copy} should be gone"));
                    }
                    continue;
                }
                let held = read_only(&file).map_err(|e| format!("{dir}/{copy}: {e}"))?;
                for (name, columns, query) in tables {
                    let mut want = Vec::new();
                    for owner in &allowed {
                        let Value::Text(owner) = &owner[0] else {
                            panic!("owner")
                        };
                        let src = read_only(&self.owner(owner)).map_err(|e| e.to_string())?;
                        for mut row in rows(&src, query, None).map_err(|e| e.to_string())? {
                            row.insert(0, Value::Text(owner.clone()));
                            want.push(row);
                        }
                    }
                    let got = rows(
                        &held,
                        &format!("SELECT owner, {columns} FROM {name} ORDER BY 1, 2"),
                        None,
                    )
                    .map_err(|e| format!("{dir}/{copy} {name}: {e}"))?;
                    if got != want {
                        return Err(format!(
                            "{dir}/{copy} {name}: {} rows where the source has {}; first difference {:?}",
                            got.len(),
                            want.len(),
                            got.iter().zip(&want).find(|(a, b)| a != b)
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The real program, killed when dropped.
pub struct Program {
    child: Child,
    log: PathBuf,
}

impl Program {
    pub fn start(site: &Site) -> Program {
        Program::start_with(site, &[])
    }

    pub fn start_with(site: &Site, env: &[(&str, &str)]) -> Program {
        let log = site.path("program.log");
        let stderr = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let child = Command::new(BINARY)
            .arg("run")
            .arg(site.declaration_file())
            .env_remove("DUMPSTER_OTLP_METRICS_ENDPOINT")
            .envs(env.iter().copied())
            .stderr(stderr)
            .spawn()
            .unwrap();
        Program { child, log }
    }

    pub fn kill(mut self) {
        self.alive();
        drop(self);
    }

    pub fn alive(&mut self) {
        if let Some(status) = self.child.try_wait().unwrap() {
            panic!(
                "the program ended ({status}): {}",
                std::fs::read_to_string(&self.log).unwrap_or_default()
            );
        }
    }

    /// Waits for `check` to pass.
    pub fn eventually(
        &mut self,
        seconds: u64,
        mut check: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let end = Instant::now() + Duration::from_secs(seconds);
        loop {
            self.alive();
            match check() {
                Ok(()) => return Ok(()),
                Err(e) if Instant::now() > end => {
                    let log = std::fs::read_to_string(&self.log).unwrap_or_default();
                    let from = log.lines().count().saturating_sub(20);
                    let tail: Vec<_> = log.lines().skip(from).collect();
                    return Err(format!("{e}\n{}", tail.join("\n")));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    pub fn right(&mut self, site: &Site, when: &str) {
        self.eventually(20, || site.differences())
            .unwrap_or_else(|e| panic!("{when}: {e}"));
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs one command of the program and returns (succeeded, stdout and stderr).
pub fn command(site: &Site, name: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(BINARY)
        .arg(name)
        .arg(site.declaration_file())
        .args(args)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&text).into())
}

// ---- a writer on a slow disk --------------------------------------------------------------

const SYNC_MS: u64 = 1000;

/// A process that keeps one connection to an owner's file, with every disk sync slowed, so a
/// commit is signalled long before it can be read. Each test binary that uses it holds the
/// `slow_writer` test it runs as.
pub struct SlowWriter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl SlowWriter {
    pub fn start(site: &Site, owner: &str) -> SlowWriter {
        let library = site.path("slow_sync.so");
        if !library.exists() {
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/slow_sync.c");
            let built = Command::new("cc")
                .args(["-shared", "-fPIC", "-o"])
                .arg(&library)
                .arg(source)
                .arg("-ldl")
                .status()
                .unwrap();
            assert!(built.success(), "slow_sync.c did not compile");
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "slow_writer", "--ignored", "--nocapture"])
            .env("SLOW_WRITER_FILE", site.owner(owner))
            .env("LD_PRELOAD", library)
            .env("SYNC_MS", SYNC_MS.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = SlowWriter {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        writer.expect("READY");
        writer
    }

    fn expect(&mut self, word: &str) -> String {
        let mut line = String::new();
        while !line.contains(word) {
            line.clear();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "the slow writer ended"
            );
        }
        line
    }

    /// Commits `sql`, and checks that the commit really was held up.
    pub fn write(&mut self, sql: &str) {
        let began = Instant::now();
        writeln!(self.stdin, "{sql}").unwrap();
        self.expect("DONE");
        assert!(
            began.elapsed() >= Duration::from_millis(SYNC_MS),
            "syncs were not slowed"
        );
    }
}

impl Drop for SlowWriter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The body of the `slow_writer` test.
pub fn slow_writer_main() {
    let Ok(file) = std::env::var("SLOW_WRITER_FILE") else {
        return;
    };
    let c = open(Path::new(&file));
    c.execute_batch("PRAGMA synchronous=FULL; SELECT count(*) FROM collection;")
        .unwrap();
    println!("READY");
    // Never closed by this side: a checkpoint on close would signal again and hide a miss.
    for line in std::io::stdin().lines() {
        c.execute_batch(&line.unwrap()).unwrap();
        println!("DONE");
    }
}
