//! `scripts/import-arcathlon.sh`: what a marathon import leaves the attempt
//! numbers as. Marathons are imported out of date order (a VOD retried or
//! replayed after a newer one landed), and the first version numbered a new
//! row "rows before it + 1" without moving the rows after it, so one game
//! held two rows of the same number until they were renumbered by hand on
//! 2026-12-03. The test drives the real script with bash and sqlite3 in a
//! scratch tree; it skips, saying so, where either is missing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn have(tool: &str) -> bool {
    let ok = Command::new(tool)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("{tool} not installed; skipping");
    }
    ok
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn sql(db: &Path, statements: &str) -> String {
    let out = Command::new("sqlite3")
        .arg(db)
        .arg(statements)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The columns the import reads and writes, as `src/db.rs` creates them.
const SCHEMA: &str = "
CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT, game TEXT NOT NULL,
  category TEXT NOT NULL, attempt_number INTEGER NOT NULL, started_at_ms INTEGER NOT NULL,
  ended_at_ms INTEGER NOT NULL, outcome TEXT NOT NULL, reset_reason TEXT,
  final_time_ms INTEGER, last_timer_ms INTEGER, session_id INTEGER, ls_attempt INTEGER);
CREATE TABLE splits (id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER NOT NULL,
  act_index INTEGER NOT NULL, act_name TEXT NOT NULL, cumulative_ms INTEGER NOT NULL,
  segment_ms INTEGER);
CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT, started_at_ms INTEGER NOT NULL,
  ended_at_ms INTEGER, source TEXT NOT NULL, label TEXT NOT NULL, tag TEXT, frames INTEGER,
  parsed INTEGER, probing INTEGER, relocks INTEGER, counter_reads INTEGER, events TEXT,
  vod_id TEXT, vod_created_at_ms INTEGER);";

/// A replay's per-VOD database for VOD `id`: one closed session and a
/// finished run per (game, start).
fn pass(d: &Path, id: &str, rows: &[(&str, i64)]) {
    let db = d.join(format!("arcathlon-db/vod-{id}.db"));
    let _ = fs::remove_file(&db);
    let runs: Vec<String> = rows
        .iter()
        .map(|(g, t)| {
            format!(
                "('{g}', 'Arcathlon', 1, {t}, {}, 'finished', 600000, 600000, 1, NULL)",
                t + 600_000
            )
        })
        .collect();
    sql(
        &db,
        &format!(
            "{SCHEMA}
INSERT INTO sessions (id, started_at_ms, ended_at_ms, source, label, tag, vod_id)
  VALUES (1, 1000, 99000000, 'vod', 'vod-{id}', 'Arcathlon #1', '{id}');
INSERT INTO runs (game, category, attempt_number, started_at_ms, ended_at_ms, outcome,
                  final_time_ms, last_timer_ms, session_id, ls_attempt)
  VALUES {};",
            runs.join(",\n         ")
        ),
    );
}

fn import(d: &Path, id: &str) -> String {
    let out = Command::new("bash")
        .arg(d.join("scripts/import-arcathlon.sh"))
        .arg(id)
        .env("LIVE", d.join("live.db"))
        .env("ARCA_OUT", d.join("arcathlon-db"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

/// Every row of the live database as `game category start #number ls`.
fn rows(d: &Path) -> Vec<String> {
    sql(
        &d.join("live.db"),
        "SELECT game || ' ' || category || ' ' || started_at_ms || ' #' || attempt_number
                || ' ' || COALESCE(ls_attempt, '-')
           FROM runs ORDER BY category, game, started_at_ms",
    )
    .lines()
    .map(str::to_string)
    .collect()
}

#[test]
fn a_marathon_imported_after_a_newer_one_numbers_every_game_in_time_order() {
    if !have("bash") || !have("sqlite3") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    for sub in ["scripts", "arcathlon-db"] {
        fs::create_dir_all(d.join(sub)).unwrap();
    }
    fs::copy(
        repo().join("scripts/import-arcathlon.sh"),
        d.join("scripts/import-arcathlon.sh"),
    )
    .unwrap();

    // Live: the tracked game, numbered and counted by LiveSplit, with a
    // number out of order that is not this import's to put right; a newer
    // marathon (VOD 200) already imported; and an older marathon's game
    // (Metroid) that the import below does not name, numbered wrongly on
    // purpose so that touching it would show.
    sql(
        &d.join("live.db"),
        &format!(
            "{SCHEMA}
INSERT INTO sessions (id, started_at_ms, ended_at_ms, source, label, tag, vod_id) VALUES
  (1, 100, 99000000, 'hls', 'someone', NULL, '100'),
  (2, 4000000, 9000000, 'vod', 'vod-200', 'Arcathlon #2', '200'),
  (3, 10, 20, 'vod', 'vod-50', 'Arcathlon #0', '50');
INSERT INTO runs (game, category, attempt_number, started_at_ms, ended_at_ms, outcome,
                  session_id, ls_attempt) VALUES
  ('Ninja Gaiden (NES)', 'Any%', 7, 500000, 510000, 'reset', 1, 40),
  ('Ninja Gaiden (NES)', 'Any%', 3, 600000, 610000, 'reset', 1, 41),
  ('Batman', 'Arcathlon', 1, 5000000, 5600000, 'finished', 2, NULL),
  ('Zelda', 'Arcathlon', 1, 5500000, 6100000, 'finished', 2, 9),
  ('Metroid', 'Arcathlon', 5, 15, 18, 'finished', 3, NULL);"
        ),
    );

    // The older marathon (VOD 100), imported second.
    pass(
        d,
        "100",
        &[
            ("Batman", 1_000_000),
            ("Contra", 1_200_000),
            ("Zelda", 1_500_000),
        ],
    );
    let log = import(d, "100");
    let want = [
        "Ninja Gaiden (NES) Any% 500000 #7 40",
        "Ninja Gaiden (NES) Any% 600000 #3 41",
        "Batman Arcathlon 1000000 #1 -",
        "Batman Arcathlon 5000000 #2 -",
        "Contra Arcathlon 1200000 #1 -",
        "Metroid Arcathlon 15 #5 -",
        "Zelda Arcathlon 1500000 #1 -",
        "Zelda Arcathlon 5500000 #2 9",
    ];
    assert_eq!(rows(d), want);
    assert!(log.contains("0 out of start order"), "{log}");

    // Again: idempotent, the same numbers.
    import(d, "100");
    assert_eq!(rows(d), want);

    // A new pass of the same VOD that reads Zelda as "Zelda II": the old
    // name loses its earlier row, and its later one is attempt 1 again
    // rather than a #2 with nothing before it.
    pass(
        d,
        "100",
        &[
            ("Batman", 1_000_000),
            ("Contra", 1_200_000),
            ("Zelda II", 1_500_000),
        ],
    );
    import(d, "100");
    let all = rows(d);
    assert!(
        all.contains(&"Zelda Arcathlon 5500000 #1 9".to_string()),
        "{all:#?}"
    );
    assert!(
        all.contains(&"Zelda II Arcathlon 1500000 #1 -".to_string()),
        "{all:#?}"
    );
    assert!(
        all.contains(&"Metroid Arcathlon 15 #5 -".to_string()),
        "{all:#?}"
    );
    assert!(
        all.contains(&"Ninja Gaiden (NES) Any% 600000 #3 41".to_string()),
        "{all:#?}"
    );
}
