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

fn chmod_x(p: &Path) {
    Command::new("chmod").arg("+x").arg(p).status().unwrap();
}

/// The scratch tree the script runs in: itself, replay-big20.sh, stand-ins
/// for what would reach Twitch, and a live.toml with just what the two
/// scripts read.
fn scratch_tree(d: &Path) {
    for sub in ["scripts", "assets", "pass", "out"] {
        fs::create_dir_all(d.join(sub)).unwrap();
    }
    for script in ["self-audit.sh", "replay-big20.sh"] {
        fs::copy(
            repo().join("scripts").join(script),
            d.join("scripts").join(script),
        )
        .unwrap();
    }
    // Nothing on air; and no alert leaves the test whatever the count.
    for stub in ["list-vods.sh", "notify.sh"] {
        let p = d.join("scripts").join(stub);
        fs::write(&p, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        chmod_x(&p);
    }
    fs::write(d.join("scripts/self-audit-names.txt"), "Contra\n").unwrap();
    fs::write(
        d.join("live.toml"),
        "channel = \"someone\"\nname = \"Ninja Gaiden (NES)\"\nfollow_title = \"any\"\n",
    )
    .unwrap();
    fs::write(
        d.join("assets/arcathlon-rosters.toml"),
        "games = [\n  \"Batman\",\n  \"Zelda\",\n]\n",
    )
    .unwrap();
}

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
    scratch_tree(d);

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

/// A stand-in for the bot that replay-big20.sh runs: it writes the pass
/// database its generated config names, with the session as asked
/// (`STANDIN_SESSION` = closed, open or none) and one run in it, and exits
/// with `STANDIN_EXIT`. The real bot opens the database before anything
/// else, so every way it fails leaves one of these three shapes.
fn standin_bot(d: &Path) -> PathBuf {
    let p = d.join("standin-bot.sh");
    let schema = SCHEMA.replace('\n', " ");
    fs::write(
        &p,
        format!(
            r#"#!/usr/bin/env bash
cfg=$2
db=$(sed -n 's/^path = "\(.*\)"$/\1/p' "$cfg" | head -1)
sqlite3 "$db" "{schema}"
case $STANDIN_SESSION in
  closed) sqlite3 "$db" "INSERT INTO sessions VALUES (1, 1000000, 9000000, 'vod', '777');" ;;
  open) sqlite3 "$db" "INSERT INTO sessions VALUES (1, 1000000, NULL, 'vod', '777');" ;;
esac
[ "$STANDIN_SESSION" = none ] || sqlite3 "$db" "INSERT INTO runs VALUES (1, 'Ninja Gaiden (NES)', 'Any%', 'reset', NULL, 6000000, 6010000, 5, 1);"
exit "$STANDIN_EXIT"
"#
        ),
    )
    .unwrap();
    chmod_x(&p);
    p
}

/// Runs self-audit.sh for VOD 777 the way cron does (it replays, through
/// the real replay-big20.sh and the stand-in bot), or with `SELF_AUDIT_PASS`
/// when `pass` is given. Returns whether it succeeded and what it logged.
fn self_audit(d: &Path, session: &str, exit: i32, pass: Option<&Path>) -> (bool, String) {
    let log = d.join("log.txt");
    let _ = fs::remove_file(&log);
    let mut cmd = Command::new("bash");
    cmd.arg(d.join("scripts/self-audit.sh"))
        .arg("777")
        .env("LIVE", d.join("live.db"))
        .env("SELF_AUDIT_OUT", d.join("out"))
        .env("SELF_AUDIT_LOG", &log)
        .env("BIG20_BIN", standin_bot(d))
        .env("STANDIN_SESSION", session)
        .env("STANDIN_EXIT", exit.to_string())
        .env_remove("SELF_AUDIT_ALERT")
        .env_remove("SELF_AUDIT_PASS");
    if let Some(p) = pass {
        cmd.env("SELF_AUDIT_PASS", p);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        fs::read_to_string(&log).unwrap_or_default(),
    )
}

fn marked_done(d: &Path) -> bool {
    fs::read_to_string(d.join("out/done.txt"))
        .unwrap_or_default()
        .lines()
        .any(|l| l == "777")
}

/// Until 2026-12-16 replay-big20.sh exited 0 whatever the bot did, so a
/// replay that died was compared as if it were the whole day: with no
/// session the span was empty, every query on it failed quietly, the block
/// read LIVE-ONLY 0 REPLAY-ONLY 0, and the VOD was marked done and never
/// audited again. A replay that did not finish is now a failed audit, said
/// so in the log, and the VOD stays for the next night.
#[test]
fn a_replay_that_did_not_finish_is_a_failed_audit_not_marked_done() {
    if !have("bash") || !have("sqlite3") || !have("flock") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    scratch_tree(d);
    sql(&d.join("live.db"), SCHEMA);

    // The capture died: the bot exits 1 and leaves its session open.
    let (ok, log) = self_audit(d, "open", 1, None);
    assert!(!ok, "{log}");
    assert!(
        log.starts_with("self-audit 777: replay failed; not compared, not marked done"),
        "{log}"
    );
    assert!(!log.contains("LIVE-ONLY"), "{log}");
    assert!(!marked_done(d));
    let replay = fs::read_to_string(d.join("out/replay-777.txt")).unwrap();
    assert!(replay.contains("!!! VOD 777 failed"), "{replay}");

    // The bot said nothing was wrong, but no session was ever opened (the
    // VOD's date lookup failed at 04:30): the guard on the pass catches it.
    let (ok, log) = self_audit(d, "none", 0, None);
    assert!(!ok, "{log}");
    assert!(
        log.starts_with("self-audit 777: the replay did not finish (0 session(s), 0 open in "),
        "{log}"
    );
    assert!(!marked_done(d));

    // A second look at a pass still being written is refused the same way.
    let (ok, log) = self_audit(d, "open", 0, None);
    assert!(!ok, "{log}");
    assert!(
        log.contains("did not finish (1 session(s), 1 open in "),
        "{log}"
    );
    let (ok, log) = self_audit(d, "closed", 0, Some(&d.join("out")));
    assert!(!ok, "{log}");
    assert!(
        log.contains("did not finish (1 session(s), 1 open in "),
        "{log}"
    );
    assert!(!marked_done(d));

    // A pass sqlite cannot read at all is said in the log too, not left to
    // die on the query.
    fs::write(d.join("pass/vod-777.db"), "cut short").unwrap();
    let (ok, log) = self_audit(d, "closed", 0, Some(&d.join("pass")));
    assert!(!ok, "{log}");
    assert!(
        log.contains("did not finish (0 session(s), ? open in "),
        "{log}"
    );
    assert!(!marked_done(d));

    // And a replay that finished is compared and marked done, as before.
    let (ok, log) = self_audit(d, "closed", 0, None);
    assert!(ok, "{log}");
    assert!(
        log.lines()
            .last()
            .unwrap()
            .starts_with("self-audit 777: LIVE-ONLY 0 (UNNAMED 0)  REPLAY-ONLY 1"),
        "{log}"
    );
    assert!(marked_done(d));
}

/// A self-audit's replay runs 8 to 14.5 hours, and a second one started in
/// that window picked the same VOD and had replay-big20.sh delete the
/// database the first bot was writing. While one holds the lock a second
/// replays nothing, touches no file of the pass, and says so.
#[test]
fn a_second_self_audit_does_not_replay_while_one_is_replaying() {
    if !have("bash") || !have("sqlite3") || !have("flock") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    scratch_tree(d);
    sql(&d.join("live.db"), SCHEMA);
    let lock = d.join("out/.self-audit.lock");
    let marker = d.join("out/vod-777.db");
    fs::write(&marker, "the first replay's database").unwrap();
    // -o: the sleep does not inherit the lock, so killing flock frees it.
    // The sleep outlives this test by up to a minute, so it is given no
    // descriptor of ours: holding the test's stdout, it kept a pipe reading
    // `cargo test` open for that minute after the tests were over.
    let mut holder = Command::new("flock")
        .arg("-o")
        .arg(&lock)
        .args(["sleep", "60"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Wait until the holder has it.
    let held = || {
        !Command::new("flock")
            .arg("-n")
            .arg(&lock)
            .arg("true")
            .status()
            .unwrap()
            .success()
    };
    for _ in 0..100 {
        if held() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(held(), "the stand-in holder never took the lock");

    let (ok, log) = self_audit(d, "closed", 0, None);
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(ok, "{log}");
    assert!(log.starts_with("self-audit 777 ("), "{log}");
    assert!(log.contains("holds "), "{log}");
    assert!(log.trim_end().ends_with("; nothing done"), "{log}");
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "the first replay's database"
    );
    assert!(!d.join("out/replay-777.txt").exists());
    assert!(!marked_done(d));

    // With the lock free the same run replays and finishes.
    let (ok, log) = self_audit(d, "closed", 0, None);
    assert!(ok, "{log}");
    assert!(marked_done(d));
}
