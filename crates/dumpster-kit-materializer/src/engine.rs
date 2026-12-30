//! One pass of the rule over every view: compare who is allowed with who has a copy, then where
//! each log is with where each copy is, and put right the difference.

use crate::copies::{self, Progress};
use crate::source::{self, Change, Place};
use crate::state::{self, Problems, Request};
use crate::{Declaration, Error, Result, View, file_stem_ok};
use dumpster_kit_telemetry::{Counter, Gauge, Telemetry};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(crate) struct Metrics {
    pub waiting: Gauge,
    pub last_error: Gauge,
    pub rebuilds: Counter,
    pub missed: Counter,
    pub free_disk: Gauge,
}

impl Metrics {
    pub fn new(t: &Telemetry) -> Metrics {
        Metrics {
            waiting: t.gauge(
                "materializer_oldest_waiting_seconds",
                "Age of the oldest change waiting to reach a copy",
                "s",
            ),
            last_error: t.gauge(
                "materializer_last_error_timestamp_seconds",
                "When the last error of each kind happened",
                "s",
            ),
            rebuilds: t.counter(
                "materializer_rebuilds_total",
                "Copies built again, by reason",
            ),
            missed: t.counter(
                "materializer_missed_total",
                "Copies the periodic check found behind that the loop had not picked up",
            ),
            free_disk: t.gauge(
                "materializer_free_disk_bytes",
                "Free disk under the copies",
                "By",
            ),
        }
    }
}

pub(crate) fn free_bytes(view: &View) -> Option<u64> {
    let s = rustix::fs::statvfs(&view.copies).ok()?;
    Some(s.f_bavail.saturating_mul(s.f_frsize))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Copy name to the owners it may hold.
type Allowed = BTreeMap<String, BTreeSet<String>>;

fn name(v: Value) -> Option<String> {
    let s = match v {
        Value::Text(s) => s,
        Value::Integer(i) => i.to_string(),
        _ => return None,
    };
    file_stem_ok(&s).then_some(s)
}

/// No permissions file means nobody. One that cannot be read says nothing.
fn allowed(view: &View) -> std::result::Result<Allowed, String> {
    let file = &view.permissions.file;
    match file.try_exists() {
        Ok(false) => return Ok(Allowed::new()),
        Ok(true) => {}
        Err(e) => return Err(format!("{}: {e}", file.display())),
    }
    let read = || -> rusqlite::Result<Option<Allowed>> {
        let c = source::reader(file)?;
        let mut stmt = c.prepare(&view.permissions.query)?;
        if !stmt.readonly() {
            return Ok(None);
        }
        let mut rows = stmt.query([])?;
        let mut out = Allowed::new();
        while let Some(r) = rows.next()? {
            if let (Some(copy), Some(owner)) = (name(r.get(0)?), name(r.get(1)?)) {
                out.entry(copy).or_default().insert(owner);
            }
        }
        Ok(Some(out))
    };
    match read() {
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err("the permissions query is not read-only".into()),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

fn structure(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("PRAGMA schema_version", [], |r| r.get(0))
}

/// The rule: why this copy cannot go on from its saved place, or `None` if it can.
fn cannot_continue(
    saved: Option<&Progress>,
    print: &str,
    src: &Connection,
) -> rusqlite::Result<Option<String>> {
    let Some(p) = saved else {
        return Ok(Some("new".into()));
    };
    let why = if p.print.is_empty() {
        p.again.as_deref().unwrap_or("requested")
    } else if p.print != print {
        "declaration"
    } else if p.structure != structure(src)? {
        "structure"
    } else if p.place == source::head(src)? || source::holds(src, &p.place)? {
        return Ok(None);
    } else if p.place.seq < source::oldest_seq(src)? {
        "behind_log"
    } else {
        "log_differs"
    };
    Ok(Some(why.into()))
}

/// What one pass did.
#[derive(Default)]
pub(crate) struct Pass {
    /// Something was written to a copy.
    pub changed: bool,
    /// A batch limit was reached and there is more to apply now.
    pub remaining: bool,
    /// The (view, copy, owner) that were behind and were put right.
    pub applied: BTreeSet<(usize, String, String)>,
    /// Per view, how old the oldest change found waiting was, in seconds.
    pub ages: BTreeMap<usize, f64>,
}

enum Failure {
    Source(String),
    NotReady,
    Copy(rusqlite::Error),
}

type Pair = (usize, String, String);

pub(crate) struct Engine<'a> {
    decl: &'a Declaration,
    triggers: BTreeMap<String, String>,
    pub metrics: Metrics,
    problems: Problems,
    failing: HashSet<(String, String, String)>,
    /// When each copy was first found behind, while it stays behind.
    behind: HashMap<Pair, Instant>,
    /// Copies whose write-ahead log may still hold removed rows.
    unscrubbed: HashSet<(usize, String)>,
    /// Copies whose file was unreadable and was deleted.
    lost: HashSet<(usize, String)>,
}

impl<'a> Engine<'a> {
    pub fn new(decl: &'a Declaration, metrics: Metrics) -> Result<Engine<'a>> {
        let problems = Problems::open(decl)?;
        let failing = problems.keys()?.into_iter().collect();
        let mut unscrubbed = HashSet::new();
        for (v, view) in decl.views.iter().enumerate() {
            unscrubbed.extend(copies::names(view)?.into_iter().map(|c| (v, c)));
            metrics.missed.add(0, &[("view", &view.name)]);
        }
        Ok(Engine {
            triggers: source::triggers(decl),
            decl,
            metrics,
            problems,
            failing,
            behind: HashMap::new(),
            unscrubbed,
            lost: HashSet::new(),
        })
    }

    fn fail(&mut self, view: &str, copy: &str, owner: &str, kind: &str, text: &str) {
        // Said once while it lasts; `explain` has the latest.
        if !self
            .failing
            .contains(&(view.into(), copy.into(), owner.into()))
        {
            eprintln!("materializer: view={view} copy={copy} owner={owner} {kind}: {text}");
        }
        let at = now_ms();
        self.metrics
            .last_error
            .set(at as f64 / 1000.0, &[("view", view), ("kind", kind)]);
        match self.problems.record((view, copy, owner), at, kind, text) {
            Ok(()) => {
                self.failing
                    .insert((view.into(), copy.into(), owner.into()));
            }
            Err(e) => eprintln!("materializer: cannot record the error: {e}"),
        }
    }

    fn succeed(&mut self, view: &str, copy: &str, owner: &str) {
        let key = (view.to_string(), copy.to_string(), owner.to_string());
        if self.failing.contains(&key) && self.problems.clear((view, copy, owner)).is_ok() {
            self.failing.remove(&key);
        }
    }

    pub fn pass(&mut self) -> Pass {
        let mut pass = Pass::default();
        self.requests(&mut pass);
        for v in 0..self.decl.views.len() {
            self.view(v, &mut pass);
        }
        pass
    }

    fn requests(&mut self, pass: &mut Pass) {
        let requests = match state::take_requests(self.decl) {
            Ok(r) => r,
            Err(e) => return self.fail("", "", "", "request", &e.to_string()),
        };
        for r in requests {
            let Some(view) = self.decl.views.iter().find(|v| v.name == r.view) else {
                continue;
            };
            if !file_stem_ok(&r.copy) || !copies::path(view, &r.copy).exists() {
                continue;
            }
            let marked = copies::open(view, &r.copy)
                .and_then(|c| copies::build_again(&c, r.owner.as_deref(), "requested"));
            match marked {
                Ok(n) => pass.changed |= n > 0,
                Err(e) => self.fail(&r.view, &r.copy, "", "request", &e.to_string()),
            }
        }
    }

    fn view(&mut self, v: usize, pass: &mut Pass) {
        let view = &self.decl.views[v];
        let existing = match copies::names(view) {
            Ok(n) => n,
            Err(e) => return self.fail(&view.name, "", "", "copy", &e.to_string()),
        };
        let allowed = match allowed(view) {
            Ok(a) => {
                self.succeed(&view.name, "", "");
                Some(a)
            }
            Err(e) => {
                self.fail(&view.name, "", "", "permissions", &e);
                None
            }
        };
        // With permissions unreadable, nothing is built or deleted: only existing copies follow.
        let Some(allowed) = allowed else {
            for copy in existing {
                self.copy(v, &copy, None, pass);
            }
            return;
        };
        for copy in &existing {
            if allowed.contains_key(copy) {
                continue;
            }
            match copies::delete_file(view, copy) {
                Ok(()) => {
                    pass.changed = true;
                    pass.applied.insert((v, copy.clone(), String::new()));
                    self.behind.retain(|p, _| !(p.0 == v && p.1 == *copy));
                    let gone: Vec<_> = self
                        .failing
                        .iter()
                        .filter(|k| k.0 == view.name && k.1 == *copy)
                        .cloned()
                        .collect();
                    for (view, copy, owner) in gone {
                        self.succeed(&view, &copy, &owner);
                    }
                }
                Err(e) => self.fail(&view.name, copy, "", "copy", &e.to_string()),
            }
        }
        for (copy, owners) in &allowed {
            self.copy(v, copy, Some(owners), pass);
        }
    }

    /// A file SQLite cannot read is thrown away; it is built again on the next look.
    fn broken(&mut self, v: usize, copy: &str, e: &rusqlite::Error, pass: &mut Pass) {
        let view = &self.decl.views[v];
        self.fail(&view.name, copy, "", "copy", &e.to_string());
        let unreadable = matches!(
            e.sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        );
        if unreadable && copies::delete_file(view, copy).is_ok() {
            self.lost.insert((v, copy.into()));
            pass.changed = true;
            pass.remaining = true;
        }
    }

    fn copy(&mut self, v: usize, copy: &str, owners: Option<&BTreeSet<String>>, pass: &mut Pass) {
        let view = &self.decl.views[v];
        let low_disk = free_bytes(view).is_some_and(|b| b < self.decl.settings.min_free_bytes);
        if !copies::path(view, copy).exists() && (low_disk || owners.is_none()) {
            return;
        }
        let (mut c, progress) = match self.open(v, copy, owners.is_some()) {
            Ok(Some(o)) => o,
            Ok(None) => return,
            Err(e) => return self.broken(v, copy, &e, pass),
        };
        self.succeed(&view.name, copy, "");

        if let Some(owners) = owners {
            for owner in progress.keys().filter(|o| !owners.contains(*o)) {
                self.forget(v, copy, owner, &mut c, pass);
            }
        }
        let owners: Vec<&String> = match owners {
            Some(o) => o.iter().collect(),
            None => progress.keys().collect(),
        };
        for owner in owners {
            let saved = progress.get(owner);
            if saved.is_none() && low_disk {
                continue;
            }
            let pair = (v, copy.to_string(), owner.clone());
            match self.sync(&pair, &mut c, saved, pass) {
                Ok(()) => {
                    self.behind.remove(&pair);
                    self.succeed(&view.name, copy, owner);
                }
                Err(failure) => {
                    if let Some(e) = self.failed(pair, failure, &c, pass) {
                        return self.broken(v, copy, &e, pass);
                    }
                }
            }
        }
        let key = (v, copy.to_string());
        if self.unscrubbed.contains(&key) && copies::scrub(&c).unwrap_or(false) {
            self.unscrubbed.remove(&key);
        }
    }

    /// The copy file with tables as declared now, and what it holds. `None` if the tables are
    /// out of date and may not be replaced.
    fn open(
        &mut self,
        v: usize,
        copy: &str,
        may_build: bool,
    ) -> rusqlite::Result<Option<(Connection, BTreeMap<String, Progress>)>> {
        let view = &self.decl.views[v];
        let mut c = copies::open(view, copy)?;
        if copies::made_from(&c)?.as_deref() != Some(view.print().as_str()) {
            if !may_build {
                return Ok(None);
            }
            copies::lay_out(&mut c, view)?;
            self.unscrubbed.insert((v, copy.into()));
        }
        let progress = copies::progress(&c)?;
        Ok(Some((c, progress)))
    }

    /// Takes out of a copy an owner it may no longer hold.
    fn forget(&mut self, v: usize, copy: &str, owner: &str, c: &mut Connection, pass: &mut Pass) {
        let view = &self.decl.views[v];
        match copies::forget(c, view, owner) {
            Ok(()) => {
                pass.changed = true;
                pass.applied.insert((v, copy.into(), owner.into()));
                self.unscrubbed.insert((v, copy.into()));
                self.behind.remove(&(v, copy.into(), owner.into()));
                self.succeed(&view.name, copy, owner);
            }
            Err(e) => self.fail(&view.name, copy, owner, "copy", &e.to_string()),
        }
    }

    /// Records why one owner stayed behind. Returns the error of a copy that cannot even be
    /// marked to be built again.
    fn failed(
        &mut self,
        pair: Pair,
        failure: Failure,
        c: &Connection,
        pass: &mut Pass,
    ) -> Option<rusqlite::Error> {
        let (v, copy, owner) = pair.clone();
        let view = &self.decl.views[v];
        let since = *self.behind.entry(pair).or_insert_with(Instant::now);
        let age = pass.ages.entry(v).or_default();
        *age = age.max(since.elapsed().as_secs_f64());
        let (kind, text) = match failure {
            Failure::Source(e) => ("source", e),
            Failure::NotReady => (
                "not_ready",
                "the owner's file does not have the declared log and triggers".into(),
            ),
            Failure::Copy(e) => {
                // Built again on the next look.
                if copies::build_again(c, Some(&owner), "copy_failed").is_err() {
                    return Some(e);
                }
                ("copy", e.to_string())
            }
        };
        self.fail(&view.name, &copy, &owner, kind, &text);
        None
    }

    /// Brings one owner in one copy up to the end of the owner's log, or one batch nearer.
    fn sync(
        &mut self,
        pair: &Pair,
        dst: &mut Connection,
        saved: Option<&Progress>,
        pass: &mut Pass,
    ) -> std::result::Result<(), Failure> {
        let (v, copy, owner) = pair;
        let view = &self.decl.views[*v];
        let print = view.print();
        let file = source::owner_file(self.decl, owner);
        let read = |e: rusqlite::Error| Failure::Source(format!("{}: {e}", file.display()));

        // One read transaction, over before the copy is written.
        let mut src = source::reader(&file).map_err(read)?;
        let tx = src.transaction().map_err(read)?;
        if !source::ready(&tx, &self.triggers).map_err(read)? {
            return Err(Failure::NotReady);
        }
        let head = source::head(&tx).map_err(read)?;
        let why = cannot_continue(saved, &print, &tx).map_err(read)?;
        if why.is_none() && saved.is_some_and(|p| p.place == head) {
            return Ok(());
        }

        let first_seen = self.behind.entry(pair.clone()).or_insert_with(Instant::now);
        let mut age = first_seen.elapsed().as_secs_f64();
        let (changes, place, built): (Vec<Change>, Place, _) = match (&why, saved) {
            (None, Some(p)) => {
                if let Some(at) = source::waiting_since(&tx, p.place.seq).map_err(read)? {
                    age = age.max((now_ms() - at) as f64 / 1000.0);
                }
                let (changes, place) =
                    source::entries(&tx, view, &p.place, self.decl.settings.batch).map_err(read)?;
                (changes, place, (p.built_at, p.built_reason.clone()))
            }
            _ => (
                source::all_rows(&tx, view).map_err(read)?,
                head.clone(),
                (now_ms(), why.clone().unwrap_or_default()),
            ),
        };
        let structure = structure(&tx).map_err(read)?;
        drop(tx);
        drop(src);
        let oldest = pass.ages.entry(*v).or_default();
        *oldest = oldest.max(age);

        let next = Progress {
            place,
            structure,
            print,
            again: None,
            built_at: built.0,
            built_reason: built.1,
        };
        let removed = copies::apply(dst, view, owner, &changes, &next, why.is_some())
            .map_err(Failure::Copy)?;
        if removed {
            self.unscrubbed.insert((*v, copy.clone()));
        }
        pass.changed = true;
        pass.remaining |= next.place != head;
        pass.applied.insert(pair.clone());
        if let Some(mut why) = why {
            if why == "new" && self.lost.remove(&(*v, copy.clone())) {
                why = "copy_failed".into();
            }
            if why != "new" {
                self.metrics
                    .rebuilds
                    .add(1, &[("view", &view.name), ("reason", &why)]);
            }
        }
        Ok(())
    }
}

fn view_named<'a>(decl: &'a Declaration, name: &str) -> Result<&'a View> {
    decl.views
        .iter()
        .find(|v| v.name == name)
        .ok_or_else(|| Error::Refused(format!("no view is called `{name}`")))
}

fn stem(what: &str, s: &str) -> Result<()> {
    if file_stem_ok(s) {
        Ok(())
    } else {
        Err(Error::Refused(format!("`{s}` is not a {what}")))
    }
}

/// Asks the running program to build one copy again, for one owner or all it holds. The program
/// stays the only writer of copies; a request made while it is stopped waits for it.
pub fn request_rebuild(
    decl: &Declaration,
    view: &str,
    copy: &str,
    owner: Option<&str>,
) -> Result<()> {
    view_named(decl, view)?;
    stem("copy", copy)?;
    state::write_request(
        decl,
        &Request {
            view: view.into(),
            copy: copy.into(),
            owner: owner.map(Into::into),
        },
    )
}

/// Everything known about one copy, for a person.
pub fn explain(
    decl: &Declaration,
    view_name: &str,
    copy: &str,
    only: Option<&str>,
) -> Result<String> {
    let view = view_named(decl, view_name)?;
    stem("copy", copy)?;
    let path = copies::path(view, copy);
    let dst = path
        .exists()
        .then(|| copies::open_read_only(view, copy))
        .transpose()?;
    let made_from = match &dst {
        Some(c) => copies::made_from(c)?,
        None => None,
    };
    let progress = match (&dst, &made_from) {
        (Some(c), Some(_)) => copies::progress(c)?,
        _ => BTreeMap::new(),
    };
    let mut out = String::new();
    let there = if dst.is_some() { "" } else { " (no file)" };
    let _ = writeln!(
        out,
        "view {view_name}, copy {copy}: {}{there}",
        path.display()
    );
    let _ = writeln!(
        out,
        "declaration {}; the file was made from {}",
        view.print(),
        made_from.as_deref().unwrap_or("nothing")
    );
    let allowed = match allowed(view) {
        Ok(mut a) => Some(a.remove(copy).unwrap_or_default()),
        Err(e) => {
            let _ = writeln!(out, "permissions cannot be read: {e}");
            None
        }
    };
    for (scope, at_copy) in [("view", ""), ("copy", copy)] {
        if let Some((_, kind, text)) = state::last_error(decl, (view_name, at_copy, ""))? {
            let _ = writeln!(out, "{scope} error ({kind}): {text}");
        }
    }
    let mut owners: BTreeSet<String> = progress.keys().cloned().collect();
    owners.extend(allowed.iter().flatten().cloned());
    if let Some(only) = only {
        owners = [only.to_string()].into();
    }
    for owner in owners {
        let may = match &allowed {
            Some(a) if a.contains(&owner) => "yes",
            Some(_) => "no",
            None => "unknown",
        };
        let _ = writeln!(out, "owner {owner}:\n  allowed: {may}");
        let saved = progress.get(&owner);
        explain_saved(&mut out, saved);
        explain_source(&mut out, decl, view, &owner, saved);
        if let (Some(c), Some(_)) = (&dst, saved) {
            explain_rows(&mut out, c, view, &owner)?;
        }
        if let Some((at, kind, text)) = state::last_error(decl, (view_name, copy, &owner))? {
            let _ = writeln!(out, "  last error ({kind}, {at} ms since 1970): {text}");
        }
    }
    Ok(out)
}

fn explain_saved(out: &mut String, saved: Option<&Progress>) {
    let _ = match saved {
        Some(p) => writeln!(
            out,
            "  saved place: entry {} stamp {}, structure {}; built {} ms since 1970 ({})",
            p.place.seq, p.place.stamp, p.structure, p.built_at, p.built_reason
        ),
        None => writeln!(out, "  saved place: none"),
    };
}

fn explain_source(
    out: &mut String,
    decl: &Declaration,
    view: &View,
    owner: &str,
    saved: Option<&Progress>,
) {
    let file = source::owner_file(decl, owner);
    let mut read = || -> rusqlite::Result<()> {
        let src = source::reader(&file)?;
        if !source::ready(&src, &source::triggers(decl))? {
            let _ = writeln!(out, "  source: waiting for the declared log and triggers");
            return Ok(());
        }
        let head = source::head(&src)?;
        let _ = writeln!(
            out,
            "  source: entry {}, structure {}",
            head.seq,
            structure(&src)?
        );
        if let Some(why) = cannot_continue(saved, &view.print(), &src)? {
            let _ = writeln!(out, "  to be built: {why}");
            return Ok(());
        }
        let from = saved.map_or(0, |p| p.place.seq);
        let age =
            source::waiting_since(&src, from)?.map_or(0.0, |at| (now_ms() - at) as f64 / 1000.0);
        let _ = writeln!(
            out,
            "  entries waiting: {}, oldest {age:.1} s",
            source::waiting(&src, from)?
        );
        Ok(())
    };
    if let Err(e) = read() {
        let _ = writeln!(out, "  source cannot be read: {}: {e}", file.display());
    }
}

fn explain_rows(out: &mut String, c: &Connection, view: &View, owner: &str) -> Result<()> {
    for t in &view.tables {
        let n: i64 = c.query_row(
            &format!("SELECT count(*) FROM \"{}\" WHERE owner = ?", t.name),
            [owner],
            |r| r.get(0),
        )?;
        let _ = writeln!(out, "  rows in {}: {n}", t.name);
    }
    Ok(())
}
