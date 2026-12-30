//! The loop: sleep until a write, gather, work, look again at widening gaps, sleep.
//!
//! A write is only a reason to look; what to do always comes from comparing the two places. The
//! looks after the work are there because the signal can arrive before the change can be read.

use crate::engine::{Engine, Metrics, free_bytes};
use crate::{Declaration, Error, Result, io, state};
use dumpster_kit_telemetry::{Config, Telemetry};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Which files in a watched directory are a reason to look.
enum Interest {
    Owners,
    Permissions(String),
    Requests,
}

impl Interest {
    fn covers(&self, file: &str) -> bool {
        // The shared-memory index is written through mmap and by every reader that starts.
        if file.ends_with("-shm") {
            return false;
        }
        match self {
            Interest::Owners => file.contains(".sqlite"),
            Interest::Permissions(name) => file.starts_with(name.as_str()),
            Interest::Requests => !file.starts_with('.'),
        }
    }
}

struct Watch {
    fd: OwnedFd,
    dirs: BTreeMap<i32, Vec<Interest>>,
}

fn errno(path: &Path) -> impl FnOnce(rustix::io::Errno) -> Error + '_ {
    move |e| Error::Io(path.to_path_buf(), e.into())
}

impl Watch {
    fn new(decl: &Declaration) -> Result<Watch> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
            .map_err(errno(&decl.owners))?;
        let mut watch = Watch {
            fd,
            dirs: BTreeMap::new(),
        };
        watch.add(&decl.owners, Interest::Owners)?;
        watch.add(&state::requests_dir(decl), Interest::Requests)?;
        for view in &decl.views {
            let file = &view.permissions.file;
            let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
                return Err(Error::Declaration(format!(
                    "{} is not a file",
                    file.display()
                )));
            };
            watch.add(
                dir,
                Interest::Permissions(name.to_string_lossy().into_owned()),
            )?;
        }
        Ok(watch)
    }

    fn add(&mut self, dir: &Path, interest: Interest) -> Result<()> {
        // Not CLOSE_WRITE: SQLite opens the write-ahead log for writing even to read it.
        let events =
            WatchFlags::MODIFY | WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::DELETE;
        let wd = inotify::add_watch(&self.fd, dir, events).map_err(errno(dir))?;
        self.dirs.entry(wd).or_default().push(interest);
        Ok(())
    }

    /// Reads every queued event; whether any was a reason to look.
    fn drain(&self) -> bool {
        let mut buf = [MaybeUninit::uninit(); 16 * 1024];
        let mut reader = inotify::Reader::new(&self.fd, &mut buf);
        let mut relevant = false;
        while let Ok(event) = reader.next() {
            if event.events().contains(ReadFlags::QUEUE_OVERFLOW) {
                relevant = true;
            }
            let Some(file) = event.file_name().and_then(|n| n.to_str().ok()) else {
                continue;
            };
            relevant |= self
                .dirs
                .get(&event.wd())
                .is_some_and(|i| i.iter().any(|i| i.covers(file)));
        }
        relevant
    }

    /// Sleeps until a relevant write or the deadline.
    fn wait(&self, deadline: Instant) -> bool {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let timeout = Timespec::try_from(left).ok();
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            if poll(&mut fds, timeout.as_ref()).is_ok_and(|n| n > 0) && self.drain() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }
}

/// Held for the life of the program, so a second one refuses to start.
fn lock(dir: &Path) -> Result<File> {
    let path = dir.join("materializer.lock");
    let file = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(io(&path))?;
    file.try_lock().map_err(|e| {
        Error::Refused(format!(
            "another materializer is running ({}: {e})",
            path.display()
        ))
    })?;
    Ok(file)
}

struct Program<'a> {
    decl: &'a Declaration,
    engine: Engine<'a>,
    watch: Watch,
    telemetry: Telemetry,
    runtime: tokio::runtime::Runtime,
    next_check: Instant,
}

impl Program<'_> {
    /// Compares every log with every copy, applies all of it, and reports. With `asleep`,
    /// whatever was found is something the loop missed.
    fn check(&mut self, asleep: bool) {
        let mut ages = BTreeMap::<usize, f64>::new();
        let mut applied = BTreeSet::new();
        loop {
            let pass = self.engine.pass();
            for (v, age) in pass.ages {
                let oldest = ages.entry(v).or_default();
                *oldest = oldest.max(age);
            }
            applied.extend(pass.applied);
            if !pass.remaining {
                break;
            }
        }
        let metrics = &self.engine.metrics;
        for (v, view) in self.decl.views.iter().enumerate() {
            let label = [("view", view.name.as_str())];
            if asleep {
                let n = applied.iter().filter(|a| a.0 == v).count();
                metrics.missed.add(n as u64, &label);
            }
            metrics
                .waiting
                .set(ages.get(&v).copied().unwrap_or(0.0), &label);
            if let Some(free) = free_bytes(view) {
                metrics.free_disk.set(free as f64, &label);
            }
        }
        // Pushed from here and not on a timer: a loop that hangs must go quiet.
        let telemetry = self.telemetry.clone();
        self.runtime.spawn(async move { telemetry.flush().await });
        self.next_check = Instant::now() + Duration::from_secs(self.decl.settings.check_seconds);
    }

    fn check_if_due(&mut self) {
        if Instant::now() >= self.next_check {
            self.check(false);
        }
    }

    /// Runs from a wake until there is nothing left to look for.
    fn work(&mut self) {
        let settings = &self.decl.settings;
        'gather: loop {
            sleep(Duration::from_millis(settings.gather_ms));
            self.watch.drain();
            loop {
                let pass = self.engine.pass();
                self.check_if_due();
                if !pass.remaining {
                    break;
                }
            }
            for gap in &settings.gaps_ms {
                sleep(Duration::from_millis(*gap));
                let came = self.watch.drain();
                let pass = self.engine.pass();
                self.check_if_due();
                if came || pass.changed {
                    continue 'gather;
                }
            }
            return;
        }
    }
}

/// The program: runs until killed.
pub fn run(decl: &Declaration) -> Result<()> {
    let requests = state::requests_dir(decl);
    for dir in std::iter::once(&requests).chain(decl.views.iter().map(|v| &v.copies)) {
        std::fs::create_dir_all(dir).map_err(io(dir))?;
    }
    let _state = lock(&decl.state)?;
    // The declaration compared names; a link could still make two of them one directory.
    let mut seen = BTreeSet::new();
    for dir in [&decl.owners, &decl.state]
        .into_iter()
        .chain(decl.views.iter().map(|v| &v.copies))
    {
        if !seen.insert(dir.canonicalize().map_err(io(dir))?) {
            return Err(Error::Declaration(format!(
                "{} is used twice; copies need a directory of their own",
                dir.display()
            )));
        }
    }
    let _copies = decl
        .views
        .iter()
        .map(|v| lock(&v.copies))
        .collect::<Result<Vec<_>>>()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(io(&decl.state))?;
    let telemetry = {
        let _inside = runtime.enter();
        let mut config = Config::from_env("materializer", &decl.site, env!("CARGO_PKG_VERSION"));
        // Never on the timer; see `check`.
        config.interval = Duration::from_secs(365 * 24 * 60 * 60);
        Telemetry::init(config)
    };
    // Watching before the first look, so no write falls between them.
    let watch = Watch::new(decl)?;
    let mut program = Program {
        engine: Engine::new(decl, Metrics::new(&telemetry))?,
        decl,
        watch,
        telemetry,
        runtime,
        next_check: Instant::now(),
    };
    program.check(false);
    loop {
        if program.watch.wait(program.next_check) {
            program.work();
        } else {
            program.check(true);
        }
    }
}
