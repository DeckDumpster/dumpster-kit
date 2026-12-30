//! What the program promises beyond equality with the source.

mod support;

use dumpster_kit_materializer::{Declaration, source};
use rusqlite::types::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;
use support::*;

#[test]
#[ignore = "run by the slow-disk steps as their writer process"]
fn slow_writer() {
    slow_writer_main();
}

fn small() -> (Site, Program) {
    let site = Site::new(Settings::default(), 30);
    site.install_all();
    site.allow("f1", "ann");
    let mut program = Program::start(&site);
    program.right(&site, "first copy");
    (site, program)
}

/// Whether any file among the friends' copies holds these bytes.
fn copies_contain(site: &Site, needle: &str) -> bool {
    std::fs::read_dir(site.path("friends"))
        .unwrap()
        .filter_map(|f| std::fs::read(f.unwrap().path()).ok())
        .any(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
}

#[test]
fn only_declared_values_reach_a_copy_and_a_removed_row_leaves_no_bytes() {
    let (site, mut program) = small();
    // The site reads its copy throughout, so the write-ahead log outlives each of our writes.
    let reader = read_only(&site.friend_copy("f1")).unwrap();
    rows(&reader, "SELECT count(*) FROM collection", None).unwrap();
    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET printing_id = 'GONE-PRINTING' WHERE id = 3",
    );
    program.right(&site, "a marked row");
    assert!(copies_contain(&site, "GONE-PRINTING"));

    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET status = 'sold' WHERE id = 3",
    );
    program.right(&site, "sold");
    program
        .eventually(5, || match copies_contain(&site, "GONE-PRINTING") {
            false => Ok(()),
            true => Err("a sold card's bytes are still in the copies".into()),
        })
        .unwrap();
    assert!(!copies_contain(&site, "SECRET-PRICE"));
    assert!(!copies_contain(&site, "SECRET-NOTE"));
}

#[test]
fn low_free_disk_makes_no_new_copies_and_keeps_existing_ones() {
    let (mut site, program) = small();
    program.kill();
    site.settings.min_free_bytes = i64::MAX;
    site.write_declaration();
    let mut program = Program::start(&site);
    site.allow("f1", "ben");
    site.allow("f2", "ann");
    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET finish = 'etched' WHERE id = 1",
    );
    let copy = site.friend_copy("f1");
    program
        .eventually(10, || {
            let c = read_only(&copy).map_err(|e| e.to_string())?;
            let finish = rows(&c, "SELECT finish FROM collection WHERE id = 1", None)
                .map_err(|e| e.to_string())?;
            (finish == [[Value::Text("etched".into())]])
                .then_some(())
                .ok_or(format!("{finish:?}"))
        })
        .unwrap();
    let c = read_only(&copy).unwrap();
    let owners = rows(&c, "SELECT DISTINCT owner FROM collection", None).unwrap();
    assert_eq!(owners, [[Value::Text("ann".into())]]);
    assert!(!site.friend_copy("f2").exists());
}

#[test]
fn a_second_instance_refuses_to_start() {
    let (site, mut program) = small();
    let (ok, said) = command(&site, "run", &[]);
    assert!(!ok);
    assert!(said.contains("another materializer is running"), "{said}");
    program.alive();
}

#[test]
fn one_broken_copy_is_built_again_and_the_others_carry_on() {
    let (site, mut program) = small();
    site.allow("f2", "ann");
    program.right(&site, "two copies");
    program.kill();
    std::fs::write(site.friend_copy("f2"), vec![7u8; 8192]).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(site.path(&format!("friends/f2.sqlite{suffix}")));
    }
    let mut program = Program::start(&site);
    program.right(&site, "after one copy was spoiled");
}

#[test]
fn permissions_that_cannot_be_read_change_nothing_and_missing_ones_remove_everything() {
    let (site, mut program) = small();
    program.kill();
    let sharing = site.path("sharing.sqlite");
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(site.path(&format!("sharing.sqlite{suffix}")));
    }
    std::fs::write(&sharing, vec![7u8; 8192]).unwrap();
    let mut program = Program::start(&site);
    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET finish = 'etched' WHERE id = 1",
    );
    program
        .eventually(10, || {
            let c = read_only(&site.friend_copy("f1")).map_err(|e| e.to_string())?;
            let n = rows(
                &c,
                "SELECT count(*) FROM collection WHERE finish = 'etched'",
                None,
            )
            .map_err(|e| e.to_string())?;
            (n == [[Value::Integer(1)]])
                .then_some(())
                .ok_or("the existing copy did not follow".into())
        })
        .unwrap();
    let (_, said) = command(&site, "explain", &["friends_cards", "f1"]);
    assert!(said.contains("view error (permissions)"), "{said}");

    std::fs::remove_file(&sharing).unwrap();
    program
        .eventually(10, || match site.friend_copy("f1").exists() {
            false => Ok(()),
            true => Err("the copy outlived its permission".into()),
        })
        .unwrap();
}

#[test]
fn rebuild_and_explain() {
    let (site, mut program) = small();
    // Damage the program cannot see: the places still agree.
    open(&site.friend_copy("f1"))
        .execute("DELETE FROM collection", [])
        .unwrap();
    let (ok, said) = command(&site, "rebuild", &["friends_cards", "f1", "ann"]);
    assert!(ok, "{said}");
    program.right(&site, "built again");

    let (ok, said) = command(&site, "explain", &["friends_cards", "f1"]);
    assert!(ok, "{said}");
    for part in [
        "owner ann:",
        "allowed: yes",
        "(requested)",
        "entries waiting: 0",
        "rows in collection: 30",
    ] {
        assert!(said.contains(part), "no `{part}` in:\n{said}");
    }

    // Asked while the program is stopped, done when it starts.
    program.kill();
    open(&site.friend_copy("f1"))
        .execute("DELETE FROM collection", [])
        .unwrap();
    assert!(command(&site, "rebuild", &["friends_cards", "f1"]).0);
    Program::start(&site).right(&site, "a request that waited");
}

#[test]
fn the_log_and_triggers_go_in_and_out_while_the_site_is_writing() {
    let site = Site::new(Settings::default(), 30);
    let (ok, said) = command(&site, "add", &[]);
    assert!(ok, "{said}");
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (stop, path) = (stop.clone(), site.owner("ann"));
        std::thread::spawn(move || {
            let c = open(&path);
            let mut written = 0;
            while !stop.load(Ordering::Relaxed) {
                c.execute("UPDATE collection SET finish = 'foil' WHERE id = 1", [])
                    .expect("the site's save failed");
                written += 1;
            }
            written
        })
    };
    let ours = |site: &Site| {
        let c = read_only(&site.owner("ann")).unwrap();
        rows(
            &c,
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'materializer%'",
            None,
        )
        .unwrap()[0][0]
            .clone()
    };
    for _ in 0..3 {
        sleep(Duration::from_millis(100));
        let (ok, said) = command(&site, "remove", &["ann"]);
        assert!(ok, "{said}");
        assert_eq!(ours(&site), Value::Integer(0));
        sleep(Duration::from_millis(100));
        let (ok, said) = command(&site, "add", &["ann"]);
        assert!(ok, "{said}");
        assert_eq!(ours(&site), Value::Integer(10)); // the log and nine triggers
    }
    stop.store(true, Ordering::Relaxed);
    assert!(writer.join().unwrap() > 0);
    let (_, said) = command(&site, "add", &["ann"]);
    assert!(said.contains("already there"), "{said}");
}

#[test]
fn values_travel_exactly_and_a_changed_key_moves_its_row() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("owners")).unwrap();
    std::fs::create_dir(dir.path().join("state")).unwrap();
    let owner = dir.path().join("owners/ann.sqlite");
    open(&owner)
        .execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE thing(name TEXT PRIMARY KEY, v, w);
             CREATE TABLE loose(n INT, v);",
        )
        .unwrap();
    open(&dir.path().join("sharing.sqlite"))
        .execute_batch("CREATE TABLE may(c, o); INSERT INTO may VALUES(1, 'ann')")
        .unwrap();
    let toml = r#"
site = "test"
owners = "owners"
state = "state"
[settings]
min_free_bytes = 0
[[view]]
name = "things"
copies = "copies"
[view.permissions]
file = "sharing.sqlite"
query = "SELECT c, o FROM may"
[[view.table]]
name = "thing"
key = "name"
values = { v = "r.v", w = "r.w" }
"#;
    let file = dir.path().join("site.toml");
    std::fs::write(&file, toml).unwrap();
    let decl = Declaration::load(&file).unwrap();

    let not_unique = dir.path().join("loose.toml");
    std::fs::write(
        &not_unique,
        toml.replace(
            "name = \"thing\"\nkey = \"name\"",
            "name = \"loose\"\nkey = \"n\"",
        ),
    )
    .unwrap();
    let refused = source::add(&Declaration::load(&not_unique).unwrap(), &owner);
    assert!(refused.is_err(), "a key that names two rows was accepted");

    let insert = "INSERT INTO thing VALUES('built', 0.1 + 0.2, x'00ff'), ('n', NULL, 'é \"q\"')";
    open(&owner).execute_batch(insert).unwrap();
    source::add(&decl, &owner).unwrap();
    let child = std::process::Command::new(BINARY)
        .arg("run")
        .arg(&file)
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _child = Kill(child);
    let equal = || {
        let query = "SELECT name, v, w, typeof(v), typeof(w) FROM thing ORDER BY name";
        let want = rows(&read_only(&owner).unwrap(), query, None).unwrap();
        for _ in 0..500 {
            let got =
                read_only(&dir.path().join("copies/1.sqlite")).and_then(|c| rows(&c, query, None));
            if got.as_ref().is_ok_and(|g| *g == want) {
                return;
            }
            sleep(Duration::from_millis(20));
        }
        panic!("the copy never equalled {want:?}");
    };
    equal();
    open(&owner)
        .execute_batch(
            "INSERT INTO thing VALUES('logged', 1e300 * 10, 9007199254740993), ('r', 2.0, x'');
             UPDATE thing SET name = 'renamed' WHERE name = 'built';",
        )
        .unwrap();
    equal();
}

// ---- what it reports ----------------------------------------------------------------------

/// Metric name and labels to the last value pushed.
type Seen = Arc<Mutex<BTreeMap<String, f64>>>;

fn varint(b: &mut &[u8]) -> u64 {
    let (mut v, mut shift) = (0, 0);
    loop {
        let (x, rest) = b.split_first().unwrap();
        *b = rest;
        v |= u64::from(x & 0x7f) << shift;
        shift += 7;
        if x & 0x80 == 0 {
            return v;
        }
    }
}

/// The fields of one protobuf message: (number, bytes) and (number, fixed64).
fn fields(mut b: &[u8]) -> (Vec<(u64, &[u8])>, Vec<(u64, u64)>) {
    let (mut long, mut fixed) = (Vec::new(), Vec::new());
    while !b.is_empty() {
        let tag = varint(&mut b);
        match tag & 7 {
            0 => {
                varint(&mut b);
            }
            1 => {
                fixed.push((tag >> 3, u64::from_le_bytes(b[..8].try_into().unwrap())));
                b = &b[8..];
            }
            _ => {
                let n = varint(&mut b) as usize;
                long.push((tag >> 3, &b[..n]));
                b = &b[n..];
            }
        }
    }
    (long, fixed)
}

fn sub(b: &[u8], n: u64) -> Vec<&[u8]> {
    fields(b)
        .0
        .into_iter()
        .filter(|f| f.0 == n)
        .map(|f| f.1)
        .collect()
}

fn text(b: &[u8], n: u64) -> String {
    String::from_utf8_lossy(sub(b, n).first().copied().unwrap_or_default()).into_owned()
}

fn record(body: &[u8], seen: &Seen) {
    let mut seen = seen.lock().unwrap();
    for metric in sub(body, 1)
        .into_iter()
        .flat_map(|r| sub(r, 2))
        .flat_map(|s| sub(s, 2))
    {
        let name = text(metric, 1);
        // A gauge holds its points in field 5 as doubles; a sum in field 7 as integers.
        for (field, gauge) in [(5, true), (7, false)] {
            for point in sub(metric, field).into_iter().flat_map(|d| sub(d, 1)) {
                let labels: Vec<String> = sub(point, 7)
                    .into_iter()
                    .map(|kv| format!("{}={}", text(kv, 1), text(sub(kv, 2)[0], 1)))
                    .collect();
                let number = |n| fields(point).1.iter().find(|f| f.0 == n).map(|f| f.1);
                let value = if gauge {
                    number(4).map(f64::from_bits)
                } else {
                    number(6).map(|v| v as f64)
                };
                seen.insert(format!("{name}{{{}}}", labels.join(",")), value.unwrap());
            }
        }
    }
}

fn collector() -> (String, Seen) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let seen = Seen::default();
    let into = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let into = into.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.unwrap());
                loop {
                    let mut length = 0;
                    let mut line = String::new();
                    while line != "\r\n" {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    record(&body, &into);
                    reader
                        .get_mut()
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .unwrap();
                }
            });
        }
    });
    (url, seen)
}

fn reported(program: &mut Program, seen: &Seen, series: &str, want: impl Fn(f64) -> bool) {
    program
        .eventually(20, || {
            let seen = seen.lock().unwrap();
            match seen.get(series) {
                Some(v) if want(*v) => Ok(()),
                got => Err(format!("{series} is {got:?} in {seen:#?}")),
            }
        })
        .unwrap();
}

#[test]
fn the_periodic_check_applies_and_counts_a_change_the_loop_missed_and_reports_go_out() {
    // A loop with no second looks, on a slow disk, misses; only the check is left to find it.
    let site = Site::new(
        Settings {
            gaps_ms: vec![],
            check_seconds: 4,
            ..Settings::default()
        },
        30,
    );
    site.install_all();
    site.allow("f1", "ann");
    let (url, seen) = collector();
    let mut program = Program::start_with(&site, &[("DUMPSTER_OTLP_METRICS_ENDPOINT", &url)]);
    program.right(&site, "first copy");
    let view = "{view=friends_cards}";
    let missed = format!("materializer_missed_total{view}");
    let waiting = format!("materializer_oldest_waiting_seconds{view}");
    reported(&mut program, &seen, &missed, |v| v == 0.0);
    reported(&mut program, &seen, &waiting, |v| v == 0.0);
    reported(
        &mut program,
        &seen,
        &format!("materializer_free_disk_bytes{view}"),
        |v| v > 0.0,
    );

    let mut writer = SlowWriter::start(&site, "ann");
    sleep(Duration::from_millis(500));
    writer.write("UPDATE collection SET finish = 'slow' WHERE id = 1");
    program.right(&site, "found by the check");
    reported(&mut program, &seen, &missed, |v| v == 1.0);
    drop(writer);

    assert!(command(&site, "rebuild", &["friends_cards", "f1"]).0);
    reported(
        &mut program,
        &seen,
        "materializer_rebuilds_total{reason=requested,view=friends_cards}",
        |v| v == 1.0,
    );

    // Triggers gone, as halfway through a migration: the copy waits, and grows old.
    source::remove(&site.owner("ann")).unwrap();
    reported(&mut program, &seen, &waiting, |v| v > 1.0);
    reported(
        &mut program,
        &seen,
        "materializer_last_error_timestamp_seconds{kind=not_ready,view=friends_cards}",
        |v| v > 0.0,
    );
    site.install("ann");
    reported(&mut program, &seen, &waiting, |v| v == 0.0);
}
