//! The nightly self-audit's comparison step (`scripts/self-audit.sh` with
//! `SELF_AUDIT_PASS`, which compares an existing pass instead of replaying):
//! which rows of the live database it holds the replay against. The test
//! drives the real script with bash and sqlite3 in a scratch tree, with a
//! stand-in `list-vods.sh` so nothing asks Twitch. It skips, saying so,
//! where sqlite3 is missing.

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

fn sql(db: &Path, statements: &str) {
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
}

const SCHEMA: &str = "
CREATE TABLE sessions (id INTEGER PRIMARY KEY, started_at_ms INTEGER, ended_at_ms INTEGER,
                       source TEXT, vod_id TEXT);
CREATE TABLE runs (id INTEGER PRIMARY KEY, game TEXT, category TEXT, outcome TEXT,
                   final_time_ms INTEGER, started_at_ms INTEGER, ended_at_ms INTEGER,
                   ls_attempt INTEGER, session_id INTEGER);";

/// The block the script logs for VOD 777 against the scratch tree's
/// databases.
fn audit(d: &Path) -> String {
    let log = d.join("log.txt");
    let _ = fs::remove_file(&log);
    let out = Command::new("bash")
        .arg(d.join("scripts/self-audit.sh"))
        .arg("777")
        .env("LIVE", d.join("live.db"))
        .env("SELF_AUDIT_PASS", d.join("pass"))
        .env("SELF_AUDIT_OUT", d.join("out"))
        .env("SELF_AUDIT_LOG", &log)
        .env_remove("SELF_AUDIT_ALERT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::read_to_string(&log).unwrap()
}

/// A day with a marathon in the afternoon and the tracked game after it
/// (2026-11-30, VOD 2945411961): the ten rows import-arcathlon.sh landed
/// read LIVE-ONLY, all of them, because the replay runs live.toml and
/// records nothing on a marathon board, and the nine live rows the replay
/// really had missed were the back half of a list of nineteen. The
/// marathon's rows are counted on their own line; every other row, an
/// import-big20.sh session's included, is held against the replay as it was.
#[test]
fn the_marathon_imports_rows_are_set_aside_not_called_live_only() {
    if !have("bash") || !have("sqlite3") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    for sub in ["scripts", "assets", "pass", "out"] {
        fs::create_dir_all(d.join(sub)).unwrap();
    }
    fs::copy(
        repo().join("scripts/self-audit.sh"),
        d.join("scripts/self-audit.sh"),
    )
    .unwrap();
    // Nothing on air; and no alert leaves the test whatever the count.
    for stub in ["list-vods.sh", "notify.sh"] {
        let p = d.join("scripts").join(stub);
        fs::write(&p, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        Command::new("chmod").arg("+x").arg(&p).status().unwrap();
    }
    fs::write(d.join("scripts/self-audit-names.txt"), "Contra\n").unwrap();
    fs::write(
        d.join("live.toml"),
        "channel = \"someone\"\nname = \"Ninja Gaiden (NES)\"\n",
    )
    .unwrap();
    fs::write(
        d.join("assets/arcathlon-rosters.toml"),
        "games = [\n  \"Batman\",\n  \"Zelda\",\n]\n",
    )
    .unwrap();

    // The replay's pass: attempt 5, which live has, and 7, which it lacks.
    sql(
        &d.join("pass/vod-777.db"),
        &format!(
            "{SCHEMA}
INSERT INTO sessions VALUES (1, 1000000, 9000000, 'vod', '777');
INSERT INTO runs VALUES
  (1, 'Ninja Gaiden (NES)', 'Any%', 'reset', NULL, 6000000, 6010000, 5, 1),
  (2, 'Ninja Gaiden (NES)', 'Any%', 'reset', NULL, 6200000, 6210000, 7, 1);"
        ),
    );
    // Live: the bot's own session (attempts 5 and 6), the marathon import
    // (nothing but Arcathlon) and a practice import of the same VOD.
    sql(
        &d.join("live.db"),
        &format!(
            "{SCHEMA}
INSERT INTO sessions VALUES (1, 1000500, 9000500, 'hls', '777'),
                            (2, 1000000, 9000000, 'vod', '777'),
                            (3, 1000000, 9000000, 'vod', '777');
INSERT INTO runs VALUES
  (10, 'Ninja Gaiden (NES)', 'Any%', 'reset', NULL, 6000400, 6010400, 5, 1),
  (11, 'Ninja Gaiden (NES)', 'Any%', 'reset', NULL, 6100000, 6110000, 6, 1),
  (20, 'Batman', 'Arcathlon', 'finished', 838000, 2000000, 2838000, NULL, 2),
  (21, 'Zelda', 'Arcathlon', 'finished', 2360000, 3000000, 5360000, NULL, 2),
  (30, 'Contra', 'Any%', 'finished', 703000, 7000000, 7703000, NULL, 3);"
        ),
    );

    let block = audit(d);
    let lines: Vec<&str> = block.lines().collect();
    assert!(
        lines[0].ends_with("2 replay row(s), 3 row(s) from live and the import (session 3)"),
        "{block}"
    );
    assert_eq!(
        lines[1..],
        [
            "MARATHON    2 row(s) of the marathon import (session 2) set aside: this replay does not track a marathon board",
            "REPLAY-ONLY Ninja Gaiden (NES) [Any%] reset 0s 01:43:20  (live missed it)",
            "LIVE-ONLY   id 11 Ninja Gaiden (NES) [Any%] reset 0s 01:41:40",
            "LIVE-ONLY   id 30 Contra [Any%] finished 703s 01:56:40",
            "self-audit 777: LIVE-ONLY 2 (UNNAMED 0)  REPLAY-ONLY 1  MINTED 0  MARATHON 2  against live and the import (session 3)",
        ],
        "{block}"
    );

    // The same day without the marathon: the block and its last line are
    // what they were before there was a MARATHON field.
    sql(
        &d.join("live.db"),
        "DELETE FROM runs WHERE session_id = 2; DELETE FROM sessions WHERE id = 2;",
    );
    let block = audit(d);
    assert!(!block.contains("MARATHON"), "{block}");
    assert_eq!(
        block.lines().last().unwrap(),
        "self-audit 777: LIVE-ONLY 2 (UNNAMED 0)  REPLAY-ONLY 1  MINTED 0  against live and the import (session 3)"
    );
}
