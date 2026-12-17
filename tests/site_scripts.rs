//! The site scripts' decisions that a wrong answer makes public: which
//! full-run pages exist (a game page links only those) and which published
//! pages deploy-site.sh would delete from the bucket. Each test drives the
//! real script with bash and jq, and a stand-in `aws` that answers a
//! listing from a key file, logs every `s3 rm`, and refuses anything else.
//! They skip, saying so, where bash or jq is missing (CI has both).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

fn run_slugs(report: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.json");
    fs::write(&file, report).unwrap();
    let out = Command::new("jq")
        .arg("-c")
        .arg("-f")
        .arg(repo().join("scripts/big20-run-slugs.jq"))
        .arg(&file)
        .output()
        .expect("jq runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).expect("a list");
    v.iter()
        .map(|e| e["slug"].as_str().unwrap().to_string())
        .collect()
}

/// The full-run slugs build-site.sh renders and a game page links: the
/// day, then "-2" for a second run that day, in time order whatever order
/// the report lists them in; none without a race block.
#[test]
fn full_run_pages_are_named_by_day_in_time_order() {
    if !have("jq") {
        return;
    }
    let report = r#"{"big20":{"run_throughs":[
        {"day":"2026-09-17","started_at_ms":3000},
        {"day":"2026-09-18","started_at_ms":5000},
        {"day":"2026-09-17","started_at_ms":1000}]}}"#;
    assert_eq!(
        run_slugs(report),
        ["2026-09-17", "2026-09-17-2", "2026-09-18"]
    );
    assert!(run_slugs(r#"{"big20":null}"#).is_empty());
}

/// A scratch copy of the repo's deploy script, a site/ holding only what a
/// test puts there, and the stand-in aws.
struct Deploy {
    dir: tempfile::TempDir,
}

impl Deploy {
    fn new(bucket_keys: &[&str]) -> Deploy {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("scripts")).unwrap();
        fs::create_dir_all(d.join("site")).unwrap();
        fs::create_dir_all(d.join("bin")).unwrap();
        fs::copy(
            repo().join("scripts/deploy-site.sh"),
            d.join("scripts/deploy-site.sh"),
        )
        .unwrap();
        fs::write(d.join("keys.txt"), bucket_keys.join("\n") + "\n").unwrap();
        let aws = format!(
            r#"#!/usr/bin/env bash
d={d}
if [ "$1 $2" = "s3api list-objects-v2" ]; then
  while [ $# -gt 0 ]; do [ "$1" = --prefix ] && p=$2; shift; done
  grep -F -- "$p" "$d/keys.txt" | awk -v p="$p" 'index($0, p) == 1' \
    | jq -R . | jq -s '{{Contents: map({{Key: .}})}}'
elif [ "$1 $2" = "s3 rm" ]; then
  echo "$3" >> "$d/rm.log"
else
  echo "refused: aws $*" >&2; exit 3
fi
"#,
            d = d.display()
        );
        let p = d.join("bin/aws");
        fs::write(&p, aws).unwrap();
        Command::new("chmod").arg("+x").arg(&p).status().unwrap();
        Deploy { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn list(&self, keys: &[String]) {
        fs::write(
            self.path().join("site/generated-pages.txt"),
            keys.join("\n") + "\n",
        )
        .unwrap();
    }

    fn prune(&self, live: bool) -> Output {
        let path = format!(
            "{}:{}",
            self.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut c = Command::new("bash");
        c.arg(self.path().join("scripts/deploy-site.sh"))
            .arg("--prune-only")
            .env("PATH", path)
            .env_remove("NG_PRUNE_FORCE")
            .env_remove("NG_PRUNE_PAGES");
        if live {
            c.env("NG_PRUNE_PAGES", "1");
        }
        c.output().unwrap()
    }

    fn removed(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("rm.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

/// Orphans come from the build's page list, never from site/'s directories:
/// another deploy's build may have emptied those this very second. Here
/// site/game/ does not exist at all, and only the one page the list does
/// not name is deleted; api/, the game index and other key shapes are
/// never candidates.
#[test]
fn prune_reads_the_page_list_not_a_half_built_tree() {
    if !have("bash") || !have("jq") {
        return;
    }
    let d = Deploy::new(&[
        "game/a/index.html",
        "game/b/index.html",
        "game/index.html",
        "game/a/cover.png",
        "api/v1/days/2026-11-24.json",
        "big20/runs/2026-10-10/index.html",
        "big20/runs/2026-11-24/index.html",
        "big20/runs/index.html",
    ]);
    d.list(&[
        "big20/runs/2026-10-10/index.html".into(),
        "game/a/index.html".into(),
    ]);
    let o = d.prune(true);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!text(&o).contains("!!!"), "{}", text(&o));
    assert_eq!(
        d.removed(),
        [
            "s3://ng.lexicone.com/game/b/index.html",
            "s3://ng.lexicone.com/big20/runs/2026-11-24/index.html"
        ]
    );
}

/// A dry run deletes nothing, so it never prints the "!!!" healthcheck.sh
/// turns into a failed deploy, and it shows the whole list even where a
/// live run would refuse; a live run refuses the same prefix loudly and
/// deletes none of it.
#[test]
fn a_dry_run_lists_what_a_live_run_would_refuse_without_alarming() {
    if !have("bash") || !have("jq") {
        return;
    }
    let keys: Vec<String> = (0..30).map(|i| format!("game/g{i}/index.html")).collect();
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let d = Deploy::new(&refs);
    d.list(&keys[..1]);

    let dry = d.prune(false);
    let out = text(&dry);
    assert!(dry.status.success(), "{out}");
    assert!(!out.contains("!!!"), "{out}");
    assert!(out.contains("29 of 30 pages under game/"), "{out}");
    assert_eq!(out.matches("would delete").count(), 29, "{out}");
    assert!(d.removed().is_empty());

    let live = d.prune(true);
    assert!(!live.status.success());
    assert!(
        text(&live).contains("!!! prune: 29 of 30"),
        "{}",
        text(&live)
    );
    assert!(d.removed().is_empty());
}

/// No page list (no build has written one yet): a dry run says so quietly,
/// a live run refuses with "!!!"; neither deletes anything.
#[test]
fn without_a_page_list_nothing_is_deleted() {
    if !have("bash") || !have("jq") {
        return;
    }
    let d = Deploy::new(&["game/a/index.html"]);
    let dry = d.prune(false);
    assert!(dry.status.success(), "{}", text(&dry));
    assert!(!text(&dry).contains("!!!"));
    let live = d.prune(true);
    assert!(!live.status.success());
    assert!(
        text(&live).contains("!!! prune: no list"),
        "{}",
        text(&live)
    );
    assert!(d.removed().is_empty());
}

/// healthcheck.sh's recording-idle line as of `now`, over a scratch tree: a
/// database whose one open hls session started at `opened` and has filed
/// nothing, and a live log of `log` lines ("<seconds> <text>", stamped the
/// way the bot stamps them, colour codes and all).
fn recording_idle(now: i64, opened: i64, log: &[(i64, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::create_dir_all(d.join("scripts")).unwrap();
    fs::create_dir_all(d.join("logs")).unwrap();
    fs::copy(
        repo().join("scripts/healthcheck.sh"),
        d.join("scripts/healthcheck.sh"),
    )
    .unwrap();
    let sql = format!(
        "CREATE TABLE sessions (id INTEGER PRIMARY KEY, started_at_ms INTEGER, ended_at_ms INTEGER, source TEXT);
         CREATE TABLE runs (id INTEGER PRIMARY KEY, session_id INTEGER);
         INSERT INTO sessions VALUES (7, {}, NULL, 'hls');",
        opened * 1000
    );
    let made = Command::new("sqlite3")
        .arg(d.join("ninja-gaiden.db"))
        .arg(sql)
        .output()
        .expect("sqlite3 runs");
    assert!(made.status.success(), "{}", text(&made));
    let mut lines = String::new();
    for (at, what) in log {
        let stamp = Command::new("date")
            .args(["-u", "-d", &format!("@{at}"), "+%Y-%m-%dT%H:%M:%S.000000Z"])
            .output()
            .expect("date runs");
        lines += &format!(
            "\x1b[2m{}\x1b[0m \x1b[32m INFO\x1b[0m ngtwitchtimer::app: {what}\n",
            String::from_utf8_lossy(&stamp.stdout).trim()
        );
    }
    fs::write(d.join("logs/live.log"), lines).unwrap();
    let out = Command::new("bash")
        .arg(d.join("scripts/healthcheck.sh"))
        .arg("-v")
        .env("NG_NOW", now.to_string())
        .env_remove("NG_DB")
        .env_remove("NG_ALERT_URL")
        .env_remove("NG_ALERT_MAIL")
        .output()
        .expect("bash runs");
    text(&out)
        .lines()
        .find(|l| l.contains("recording-idle"))
        .unwrap_or_else(|| panic!("no recording-idle line in:\n{}", text(&out)))
        .to_string()
}

/// A marathon board nobody tracks suspends recording on purpose, and the
/// bot says when it takes one up and lets it go. recording-idle alerted on
/// every Arcathlon day of 2026-12-01..03; it must take the session's own
/// last "event board" line as the explanation while the board is up, give
/// the timer two hours again once it has gone, and still alert on a pane
/// that is another game's with no board to explain it.
#[test]
fn a_marathon_board_explains_a_silent_session_only_while_it_is_up() {
    if !have("bash") || !have("jq") || !have("sqlite3") {
        return;
    }
    const UP: &str = "event board Some(\"Arcathion #4\"): a marathon nothing here tracks by its rows; its timer is the event's total and records nothing until the board goes";
    const GONE: &str = "event board gone; the timer records again";
    const OTHER: &str = "layout title: \"Crystalis\" [Any%] — NOT the tracked game";
    let now = 1_796_335_802; // 2026-12-03T22:10:02Z
    let h = 3600;
    let opened = now - 4 * h;

    // The 2026-12-03 alert: four hours in, the board up since minute 25.
    let up = recording_idle(now, opened, &[(opened + 1500, UP), (now - 60, OTHER)]);
    assert!(up.starts_with("ok "), "{up}");
    assert!(
        up.contains("a marathon board has suspended recording since"),
        "{up}"
    );

    // No board: the same pane is the failure the signal exists for. A board
    // line from before the session opened (yesterday's) explains nothing.
    let none = recording_idle(now, opened, &[(opened - 20 * h, UP), (now - 60, OTHER)]);
    assert!(none.starts_with("FAIL"), "{none}");
    assert!(none.contains("another game's pane for 4 h"), "{none}");

    // Gone ten minutes ago: not yet an alert (2026-12-02's came 49 seconds
    // after). Gone three hours ago with nothing filed since: an alert again.
    let went = recording_idle(
        now,
        opened,
        &[(opened + 60, UP), (now - 600, GONE), (now - 60, OTHER)],
    );
    assert!(went.starts_with("ok "), "{went}");
    assert!(
        went.contains("10 min after its marathon board went"),
        "{went}"
    );
    let long_gone = recording_idle(
        now,
        opened,
        &[(opened + 60, UP), (now - 3 * h, GONE), (now - 60, OTHER)],
    );
    assert!(long_gone.starts_with("FAIL"), "{long_gone}");
    assert!(
        long_gone.contains("the marathon board went at"),
        "{long_gone}"
    );

    // Gone and back: the last line decides.
    let back = recording_idle(
        now,
        opened,
        &[
            (opened + 60, UP),
            (now - 3 * h, GONE),
            (now - 2 * h, UP),
            (now - 60, OTHER),
        ],
    );
    assert!(back.starts_with("ok "), "{back}");

    // A sighting that never lets go suspends recording for good.
    let stuck = recording_idle(now, now - 7 * h, &[(now - 7 * h + 60, UP)]);
    assert!(stuck.starts_with("FAIL"), "{stuck}");
    assert!(stuck.contains("suspended recording for 6 h"), "{stuck}");
}

/// The tables import-vod.sh and merge-backfill.sh read and write, as
/// src/db.rs creates them (with the VOD columns later binaries add).
const SCHEMA: &str = "
  CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT, game TEXT NOT NULL, category TEXT NOT NULL,
    attempt_number INTEGER NOT NULL, started_at_ms INTEGER NOT NULL, ended_at_ms INTEGER NOT NULL,
    outcome TEXT NOT NULL, reset_reason TEXT, final_time_ms INTEGER, last_timer_ms INTEGER,
    session_id INTEGER, ls_attempt INTEGER);
  CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
  CREATE TABLE splits (id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER NOT NULL, act_index INTEGER NOT NULL,
    act_name TEXT NOT NULL, cumulative_ms INTEGER NOT NULL, segment_ms INTEGER);
  CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT, started_at_ms INTEGER NOT NULL, ended_at_ms INTEGER,
    source TEXT NOT NULL, label TEXT NOT NULL, tag TEXT, frames INTEGER, parsed INTEGER, probing INTEGER,
    relocks INTEGER, counter_reads INTEGER, events TEXT, vod_id TEXT, vod_created_at_ms INTEGER);";

/// 2026-12-01T12:00:00Z. The fixtures sit within two hours either side of
/// it, and import-vod.sh is run with TZ=UTC (`Import::run`) so that is one
/// local date wherever the tests run: the script groups by sqlite's
/// 'localtime', and at UTC+13 the same rows would straddle midnight.
const NOON: i64 = 1_796_126_400_000;

fn sql(db: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3")
        .arg(db)
        .arg(sql)
        .output()
        .expect("sqlite3 runs");
    assert!(o.status.success(), "{}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// `n` resets of `game` from `at` a minute apart, in session `session`.
fn runs(game: &str, n: usize, at: i64, session: i64) -> String {
    (0..n as i64)
        .map(|i| {
            let s = at + i * 60_000;
            format!(
                "INSERT INTO runs (game, category, attempt_number, started_at_ms, ended_at_ms, outcome, session_id)
                 VALUES ('{game}', 'Any%', 0, {s}, {}, 'reset', {session});",
                s + 30_000
            )
        })
        .collect()
}

/// A scratch tree for import-vod.sh: the real script, stand-ins for
/// fill-run-numbers.sh and for deploy-site.sh (which only notes that it was
/// called), the "live" database `live_sql` fills, and a completed per-VOD
/// database `vod_sql` fills, as vod 77.
struct Import {
    dir: tempfile::TempDir,
}

impl Import {
    fn new(live_sql: &str, vod_sql: &str) -> Import {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("scripts")).unwrap();
        fs::create_dir_all(d.join("backfill-db")).unwrap();
        fs::copy(
            repo().join("scripts/import-vod.sh"),
            d.join("scripts/import-vod.sh"),
        )
        .unwrap();
        for (name, body) in [
            ("fill-run-numbers.sh", "exit 0".to_string()),
            (
                "deploy-site.sh",
                format!("echo deployed >> {}/deploy.log", d.display()),
            ),
        ] {
            let p = d.join("scripts").join(name);
            fs::write(&p, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&p).status().unwrap();
        }
        sql(&d.join("ninja-gaiden.db"), &format!("{SCHEMA}{live_sql}"));
        sql(
            &d.join("backfill-db/vod-77.db"),
            &format!("{SCHEMA}{vod_sql}"),
        );
        Import { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, live: Option<&str>, args: &[&str]) -> Output {
        let mut c = Command::new("bash");
        c.arg(self.path().join("scripts/import-vod.sh"))
            .arg("77")
            .args(args)
            .env("TZ", "UTC")
            .env_remove("LIVE");
        if let Some(l) = live {
            c.env("LIVE", l);
        }
        c.output().unwrap()
    }

    fn count(&self, db: &str, what: &str) -> String {
        sql(&self.path().join(db), what)
    }
}

/// The per-VOD pass both import tests land: one closed session of vod 77
/// at 10:00 with `n` Ninja Gaiden resets.
fn vod_pass(n: usize) -> String {
    let s = NOON - 7_200_000;
    format!(
        "INSERT INTO sessions (id, started_at_ms, ended_at_ms, source, label) VALUES (1, {s}, {}, 'vod', 'vod 77');{}",
        s + 3_600_000,
        runs("Ninja Gaiden (NES)", n, s + 60_000, 1)
    )
}

/// The bot is live (an hls session open since 11:00 with a run filed) on the
/// day vod 77 covers. Against the real database the import refuses, exit 2,
/// and touches nothing: the day-wipe used to take the open session's row
/// and today's runs with it (2026-12-16 review). Against a copy the import
/// goes ahead, but the open session is never deleted, and `--deploy` is
/// skipped because deploy-site.sh would publish the real database.
#[test]
fn import_vod_never_replaces_the_day_the_bot_is_capturing() {
    if !have("bash") || !have("sqlite3") || !have("flock") {
        return;
    }
    let live = format!(
        "INSERT INTO sessions (id, started_at_ms, ended_at_ms, source, label) VALUES (5, {}, {}, 'hls', 'arcus');
         INSERT INTO sessions (id, started_at_ms, ended_at_ms, source, label) VALUES (6, {}, NULL, 'hls', 'arcus');{}{}",
        NOON - 7_200_000,
        NOON - 3_700_000,
        NOON - 3_600_000,
        runs("Ninja Gaiden (NES)", 4, NOON - 7_000_000, 5),
        runs("Ninja Gaiden (NES)", 1, NOON - 3_000_000, 6),
    );
    let t = Import::new(&live, &vod_pass(5));
    let o = t.run(None, &["--deploy"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("the bot is capturing"), "{}", text(&o));
    assert_eq!(t.count("ninja-gaiden.db", "SELECT COUNT(*) FROM runs"), "5");
    assert_eq!(
        t.count("ninja-gaiden.db", "SELECT GROUP_CONCAT(id) FROM sessions"),
        "5,6"
    );
    assert!(!t.path().join("deploy.log").exists());

    fs::copy(t.path().join("ninja-gaiden.db"), t.path().join("copy.db")).unwrap();
    let o = t.run(Some("copy.db"), &["--deploy"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("--deploy ignored"), "{}", text(&o));
    assert!(!t.path().join("deploy.log").exists());
    // The closed session is replaced by the pass's; the open one stays.
    assert_eq!(
        t.count(
            "copy.db",
            "SELECT GROUP_CONCAT(source || ':' || (ended_at_ms IS NULL), ' ') FROM (SELECT * FROM sessions ORDER BY id)"
        ),
        "hls:1 vod:0"
    );
    // The day's five Ninja Gaiden runs (the open session's one among them,
    // as a real import after the broadcast would) are the pass's five now.
    assert_eq!(t.count("copy.db", "SELECT COUNT(*) FROM runs"), "5");
    // The real database was not the target and is as it was.
    assert_eq!(t.count("ninja-gaiden.db", "SELECT COUNT(*) FROM runs"), "5");
}

/// The thinner-pass gate measures the pass against the rows it would
/// replace, not the whole day. Here the day also holds 30 runs of another
/// game, which the import leaves alone: a full Ninja Gaiden pass lands
/// (before 2026-12-16 it was 5 of 35, refused, and --force was the advice)
/// and the other game keeps its rows; a pass with fewer Ninja Gaiden runs
/// than the day held is still refused, exit 3, and changes nothing.
#[test]
fn import_vod_gate_counts_only_the_rows_it_replaces() {
    if !have("bash") || !have("sqlite3") || !have("flock") {
        return;
    }
    let live = format!(
        "INSERT INTO sessions (id, started_at_ms, ended_at_ms, source, label) VALUES (5, {}, {}, 'hls', 'arcus');{}{}",
        NOON - 7_200_000,
        NOON + 3_600_000,
        runs("Ninja Gaiden (NES)", 5, NOON - 7_000_000, 5),
        runs("Crystalis", 30, NOON - 1_800_000, 5),
    );
    let full = Import::new(&live, &vod_pass(5));
    let o = full.run(None, &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("30 run(s) of other games"),
        "{}",
        text(&o)
    );
    assert_eq!(
        full.count(
            "ninja-gaiden.db",
            "SELECT GROUP_CONCAT(game || ':' || n, ' ') FROM (SELECT game, COUNT(*) n FROM runs GROUP BY game ORDER BY game)"
        ),
        "Crystalis:30 Ninja Gaiden (NES):5"
    );

    let thin = Import::new(&live, &vod_pass(3));
    let o = thin.run(None, &[]);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    assert!(
        text(&o).contains("replacing in ninja-gaiden.db: 5 runs"),
        "{}",
        text(&o)
    );
    assert_eq!(
        thin.count("ninja-gaiden.db", "SELECT COUNT(*) FROM runs"),
        "35"
    );
}

/// merge-backfill.sh --swap drops every marathon and Big 20 import, so it
/// refuses without NG_MERGE_SWAP_LOSSY=1, and with it while the bot or its
/// supervisor runs (a stand-in pgrep says one does: the real one would
/// answer for whatever this machine runs). Either way it refuses before
/// building anything and leaves the live database alone.
#[test]
fn merge_backfill_swap_refuses_unless_asked_and_the_bot_is_stopped() {
    if !have("bash") || !have("sqlite3") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::create_dir_all(d.join("scripts")).unwrap();
    fs::create_dir_all(d.join("bin")).unwrap();
    fs::copy(
        repo().join("scripts/merge-backfill.sh"),
        d.join("scripts/merge-backfill.sh"),
    )
    .unwrap();
    fs::write(d.join("bin/pgrep"), "#!/usr/bin/env bash\nexit 0\n").unwrap();
    Command::new("chmod")
        .arg("+x")
        .arg(d.join("bin/pgrep"))
        .status()
        .unwrap();
    let db = d.join("ninja-gaiden.db");
    sql(&db, &format!("{SCHEMA}{}", vod_pass(2)));
    let before = fs::read(&db).unwrap();
    let swap = |lossy: bool| {
        let mut c = Command::new("bash");
        c.arg(d.join("scripts/merge-backfill.sh"))
            .arg("--swap")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    d.join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env_remove("NG_MERGE_SWAP_LOSSY");
        if lossy {
            c.env("NG_MERGE_SWAP_LOSSY", "1");
        }
        c.output().unwrap()
    };

    let o = swap(false);
    assert!(!o.status.success());
    assert!(text(&o).contains("NG_MERGE_SWAP_LOSSY=1"), "{}", text(&o));
    let o = swap(true);
    assert!(!o.status.success());
    assert!(text(&o).contains("is running"), "{}", text(&o));

    assert!(!d.join("ninja-gaiden-merged.db").exists());
    assert_eq!(fs::read(&db).unwrap(), before);
}
