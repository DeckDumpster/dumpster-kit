//! The real program, the loop and the rule together, on real files, killed mid-work, with every
//! copy compared with its source.

mod support;

use std::thread::sleep;
use std::time::Duration;
use support::*;

#[test]
#[ignore = "run by the slow-disk steps as their writer process"]
fn slow_writer() {
    slow_writer_main();
}

#[test]
fn every_copy_stays_equal_to_its_source() {
    scenario(Settings::default()).unwrap();
}

/// The control: the same run with a loop that works once per wake misses a change.
#[test]
fn the_same_run_fails_when_the_loop_works_once_per_wake() {
    let failed = scenario(Settings {
        gaps_ms: vec![],
        ..Settings::default()
    })
    .expect_err("a loop that does not look again passed");
    assert!(failed.starts_with("slow disk"), "{failed}");
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// The site at work: every kind of change, among them rows that stop matching and rolled-back ones.
fn changes(site: &Site, random: &mut Random, n: usize) {
    for _ in 0..n {
        let owner = OWNERS[random.below(3) as usize];
        let id = random.below(500) + 1;
        let deck = random.below(3) + 1;
        let sql = match random.below(12) {
            0 | 1 => format!(
                "INSERT INTO collection(printing_id, finish, condition, language, status, purchase_price)
                 VALUES('p{id}', 'foil', 'Damaged', 'German', 'owned', 'SECRET-PRICE')"
            ),
            2 => format!("DELETE FROM collection WHERE id = {id}"),
            3 => {
                let status = ["owned", "listed", "sold"][random.below(3) as usize];
                format!("UPDATE collection SET status = '{status}' WHERE id = {id}")
            }
            4 => format!(
                "UPDATE collection SET binder_id = CASE WHEN binder_id IS NULL THEN 3 END WHERE id = {id}"
            ),
            5 => format!(
                "INSERT INTO deck_cards(deck_id, collection_id, printing_id, zone)
                 SELECT {deck}, id, printing_id, 'mainboard' FROM collection WHERE id = {id}"
            ),
            6 => format!("INSERT INTO deck_cards(deck_id, printing_id, zone) VALUES({deck}, 'unowned', 'sideboard')"),
            7 => format!("UPDATE deck_cards SET deck_id = {deck} WHERE id = {}", id % 60),
            8 => format!("UPDATE deck_cards SET collection_id = NULL WHERE id = {}", id % 60),
            9 => format!("INSERT OR IGNORE INTO cube_copies SELECT id, 1 FROM collection WHERE id = {id}"),
            10 => format!("DELETE FROM cube_copies WHERE collection_id = {id}"),
            _ => format!("BEGIN; DELETE FROM collection WHERE id = {id}; ROLLBACK"),
        };
        site.sql(&format!("owners/{owner}.sqlite"), &sql);
    }
}

/// A migration that rebuilds a table: its triggers go with the old one.
fn rebuild_table(site: &Site, owner: &str) {
    site.sql(
        &format!("owners/{owner}.sqlite"),
        "BEGIN IMMEDIATE;
         DROP TRIGGER follow;
         CREATE TABLE new_cube_copies(collection_id INTEGER PRIMARY KEY, cube_id INT);
         INSERT INTO new_cube_copies SELECT * FROM cube_copies;
         DROP TABLE cube_copies;
         ALTER TABLE new_cube_copies RENAME TO cube_copies;
         CREATE TRIGGER follow BEFORE DELETE ON collection BEGIN
             DELETE FROM deck_cards WHERE collection_id = old.id;
             DELETE FROM cube_copies WHERE collection_id = old.id;
         END;
         COMMIT;
         INSERT OR IGNORE INTO cube_copies VALUES(7, 1), (8, 1);",
    );
}

/// A commit that can be read long after it was signalled, with nothing after it to wake the loop.
fn slow_disk(site: &Site, program: &mut Program) -> Result<(), String> {
    for round in 0..2 {
        let mut writer = SlowWriter::start(site, "ann");
        // Long enough for the loop to have gone to sleep.
        sleep(Duration::from_millis(3500));
        writer.write(&format!(
            "UPDATE collection SET finish = 'slow{round}' WHERE id = 1"
        ));
        program
            .eventually(6, || site.differences())
            .map_err(|e| format!("slow disk: {e}"))?;
    }
    Ok(())
}

fn scenario(settings: Settings) -> Result<(), String> {
    let mut site = Site::new(settings, 300);
    let mut random = Random(0x9e3779b97f4a7c15);
    // Owners that already have rows when the log arrives; one of them with an empty log.
    site.install_all();
    site.sql("owners/cy.sqlite", "DELETE FROM materializer_log");
    for owner in OWNERS {
        site.allow("f1", owner);
    }
    site.allow("f2", "ann");
    site.link("l1", "ann");
    changes(&site, &mut random, 0);

    let mut program = Program::start(&site);
    program.right(&site, "first copies");
    slow_disk(&site, &mut program)?;

    changes(&site, &mut random, 200);
    program.right(&site, "changes while running");

    // Killed in the middle of work, twice, with changes made while it is away.
    for _ in 0..3 {
        changes(&site, &mut random, 100);
        sleep(Duration::from_millis(random.below(200)));
        program.kill();
        changes(&site, &mut random, 30);
        program = Program::start(&site);
        sleep(Duration::from_millis(random.below(30)));
        program.kill();
        program = Program::start(&site);
        program.right(&site, "after being killed");
    }

    rebuild_table(&site, "ben");
    changes(&site, &mut random, 40);
    sleep(Duration::from_millis(300));
    site.install("ben");
    changes(&site, &mut random, 40);
    program.right(&site, "a table rebuilt while running");

    // More than the log keeps: one huge import while running, and many changes while stopped.
    site.sql(
        "owners/ann.sqlite",
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 600)
         INSERT INTO collection(printing_id, finish, condition, language, status)
         SELECT 'import' || i, 'nonfoil', 'Near Mint', 'English', 'owned' FROM n",
    );
    program.right(&site, "a huge import");
    program.kill();
    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET condition = 'Damaged' WHERE id <= 400",
    );
    program = Program::start(&site);
    program.right(&site, "a trimmed log");

    // A restored backup: same structure, and a log that comes to reach past the saved place
    // with other entries. A restore stops the program first.
    let backup = site.path("ann.backup");
    site.sql("owners/ann.sqlite", "PRAGMA wal_checkpoint(TRUNCATE)");
    std::fs::copy(site.owner("ann"), &backup).unwrap();
    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET finish = 'gone' WHERE id BETWEEN 10 AND 20",
    );
    program.right(&site, "before the restore");
    program.kill();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(site.path(&format!("owners/ann.sqlite{suffix}")));
    }
    std::fs::copy(&backup, site.owner("ann")).unwrap();
    site.sql(
        "owners/ann.sqlite",
        "UPDATE collection SET finish = 'after' WHERE id BETWEEN 30 AND 50",
    );
    program = Program::start(&site);
    program.right(&site, "a restored backup");

    // A changed declaration, and back.
    for language in [false, true] {
        program.kill();
        site.settings.language = language;
        site.write_declaration();
        site.install_all();
        changes(&site, &mut random, 20);
        program = Program::start(&site);
        program.right(&site, "a changed declaration");
    }

    // Permissions taken and given while running; a copy with no owners left goes.
    site.sql(
        "sharing.sqlite",
        "DELETE FROM may WHERE viewer = 'f1' AND owner = 'ben';
         DELETE FROM may WHERE viewer = 'f2';
         DELETE FROM links",
    );
    program.right(&site, "permissions taken");
    site.allow("f1", "ben");
    site.allow("f3", "cy");
    site.link("l1", "ben");
    program.right(&site, "permissions given");

    // Rows that stop matching leave; rows that match again return.
    for status in ["sold", "owned"] {
        site.sql(
            "owners/ann.sqlite",
            &format!("UPDATE collection SET status = '{status}' WHERE id BETWEEN 100 AND 200"),
        );
        program.right(&site, "rows that stop matching");
    }

    for _ in 0..6 {
        changes(&site, &mut random, 80);
        if random.below(2) == 0 {
            program.kill();
            program = Program::start(&site);
        }
        program.right(&site, "mixed changes and kills");
    }
    Ok(())
}
