//! `scripts/suspects.sh`: the rows it calls suspect, and the ones it leaves
//! alone. Drives the real script with bash and sqlite3 over a scratch
//! database; skips, saying so, where sqlite3 is missing.

use std::path::PathBuf;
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

const DB: &str = "
CREATE TABLE runs (id INTEGER PRIMARY KEY, game TEXT, category TEXT, attempt_number INTEGER,
                   started_at_ms INTEGER, ended_at_ms INTEGER, outcome TEXT, reset_reason TEXT,
                   final_time_ms INTEGER, last_timer_ms INTEGER, session_id INTEGER, ls_attempt INTEGER);
-- The hour rollover of 2026-11-05: a reset at 59:59.77 and the rest of the
-- run filed as a finish of 18:02.69.
INSERT INTO runs VALUES (1,'Gargoyle''s Quest II','Any%',1,1000000000000,1000003600000,'reset','zeroed',NULL,3599770,1,9);
INSERT INTO runs VALUES (2,'Gargoyle''s Quest II','Any%',2,1000003600600,1000004683000,'finished',NULL,1082690,1082690,1,9);
-- A real reset at 9:20 and a restart: not under the ten minutes.
INSERT INTO runs VALUES (3,'Gargoyle''s Quest II','Any%',3,1000010000000,1000010560000,'reset','zeroed',NULL,560000,1,10);
INSERT INTO runs VALUES (4,'Gargoyle''s Quest II','Any%',4,1000010565000,1000015245000,'finished',NULL,4680000,4680000,1,11);
INSERT INTO runs VALUES (5,'Gargoyle''s Quest II','Any%',5,1000020000000,1000024700000,'finished',NULL,4700000,4700000,1,12);
INSERT INTO runs VALUES (6,'Gargoyle''s Quest II','Any%',6,1000030000000,1000034690000,'finished',NULL,4690000,4690000,1,13);
-- A phantom reset inside a run (New Ghostbusters II, 2026-10-28).
INSERT INTO runs VALUES (7,'New Ghostbusters II','JP Any%',1,1000040000000,1000040220000,'reset','zeroed',NULL,220000,1,6);
INSERT INTO runs VALUES (8,'New Ghostbusters II','JP Any%',2,1000040051000,1000040060000,'reset','desync',NULL,8700,1,NULL);
-- A resynchronised hour (Kid Icarus, 2026-11-04): the second row starts an
-- hour after the first began.
INSERT INTO runs VALUES (9,'Kid Icarus','Any%',1,1000050000000,1000053700000,'reset','desync',NULL,3604650,2,88);
INSERT INTO runs VALUES (10,'Kid Icarus','Any%',2,1000053600500,1000054057000,'reset','paused',NULL,456520,3,88);
-- Board rows overlap by nature and are left alone.
INSERT INTO runs VALUES (11,'Batman','Arcathlon',1,1000060000000,1000060900000,'finished',NULL,838000,838000,4,NULL);
INSERT INTO runs VALUES (12,'Castlevania','Arcathlon',1,1000060001000,1000061900000,'finished',NULL,993000,1831000,4,NULL);
-- Against the bests he posted (the personal-bests file below): a finish 9%
-- under a best run the day after it, and one a hair under it; a finish 5%
-- and one 15% under an old best, the game spelt as the site spells it; a
-- finish 13% under the only category posted, which is not the row's.
INSERT INTO runs VALUES (13,'Monster Party','Any%',1,1000070000000,1000070990000,'finished',NULL,983250,983250,5,3);
INSERT INTO runs VALUES (14,'Monster Party','Any%',2,1000071000000,1000072080000,'finished',NULL,1075000,1075000,5,4);
INSERT INTO runs VALUES (15,'The Flintstones: Surprise at Dinosaur Peak','Any% No Manipulation',1,1000073000000,1000074010000,'finished',NULL,1000000,1000000,5,1);
INSERT INTO runs VALUES (16,'The Flintstones: Surprise at Dinosaur Peak','Any% No Manipulation',2,1000075000000,1000075910000,'finished',NULL,900000,900000,5,2);
INSERT INTO runs VALUES (17,'Clash at Demonhead','Other',1,1000076000000,1000077560000,'finished',NULL,1550300,1550300,5,NULL);
-- A best he posted for a day the bot was recording: the finish of that day
-- is 2.8 s off it and the row that holds it is a reset (Uninvited,
-- 2026-10-29). Monster Party's is matched by its finish, the others were
-- made when nothing was recording.
CREATE TABLE sessions (id INTEGER PRIMARY KEY, started_at_ms INTEGER);
INSERT INTO sessions VALUES (5, 1000069000000);
INSERT INTO runs VALUES (18,'Uninvited','Any%',1,1000078000000,1000078661000,'finished',NULL,660840,660840,5,1);
INSERT INTO runs VALUES (19,'Uninvited','Big 20 #23',1,1000079000000,1000079660000,'reset','zeroed',NULL,658430,5,2);
";

/// What `scripts/fetch-pbs.sh` writes: game, category, seconds, the day the
/// run was made, place, link.
const BESTS: &str = "# fetched 2001-09-12T00:00:00+00:00 user x\n\
Clash at Demonhead\tAny%\t1788\t2000-10-16\t40\t\n\
Monster Party\tAny%\t1078\t2001-09-10\t28\t\n\
Monster Party\t100%\t1500\t2000-03-01\t3\t\n\
The Flintstones: The Surprise at Dinosaur Peak!\tAny% No Manipulation\t1057.38\t1999-10-22\t28\t\n\
Uninvited\tAny%\t658\t2001-09-10\t3\t\n\
Uninvited\tGame Time\t300\t2001-09-10\t1\t\n\
Zelda II: The Adventure of Link\t100%\t4672\t2001-09-10\t56\t\n";

#[test]
fn the_shapes_of_the_mended_rows_are_suspects_and_a_plain_restart_is_not() {
    if !have("sqlite3") {
        return;
    }
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("ng-suspects-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("runs.db");
    let bests = dir.join("personal-bests.tsv");
    std::fs::write(&bests, BESTS).unwrap();
    // A posted best the timer does not measure (a sum of in-game times) is
    // listed as such and is not looked for.
    let skip = dir.join("pb-not-timer.tsv");
    std::fs::write(&skip, "# why\nUninvited (NES)\tGame time\tin-game time\n").unwrap();
    let made = Command::new("sqlite3").arg(&db).arg(DB).output().unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );

    let out = Command::new("bash")
        .arg(repo.join("scripts/suspects.sh"))
        .arg("--all")
        .env("NG_DB", &db)
        .env("NG_PB_FILE", &bests)
        .env("NG_PB_SKIP", &skip)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("SUSPECT ")).collect();
    let has = |rule: &str, a: &str, b: &str| {
        lines
            .iter()
            .any(|l| l.starts_with(&format!("SUSPECT {rule} ")) && l.contains(a) && l.contains(b))
    };
    assert!(
        has("rollover", "run 1 reset at 59:59.77", "run 2 starts"),
        "{text}"
    );
    assert!(has("short", "run 2 finished 18:02.69", "median"), "{text}");
    assert!(
        has("overlap", "run 8 (reset 0:08.70)", "into run 7"),
        "{text}"
    );
    assert!(
        has(
            "period",
            "run 9 reset at 1:00:04.65",
            "run 10 starts 60 min"
        ),
        "{text}"
    );
    assert!(
        has(
            "pb",
            "run 13 finished 16:23.25, 9% under the 17:58",
            "(Any%, run 2001-09-10)"
        ),
        "{text}"
    );
    assert!(
        has("pb", "run 16 finished 15:00.00, 15% under the 17:37", ""),
        "{text}"
    );
    assert!(
        has(
            "posted",
            "Uninvited [Any%]: he posted 10:58 (run 2001-09-10)",
            "run 19 is a reset at 10:58.43"
        ),
        "{text}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("SUSPECT posted "))
            .count(),
        1,
        "{text}"
    );
    // The plain restart, the honest finishes, the board rows, and the
    // finishes a posted best does not contradict: nothing.
    for id in [3, 4, 5, 6, 11, 12, 14, 15, 17, 18] {
        assert!(
            !lines.iter().any(|l| l.contains(&format!("run {id} "))),
            "run {id} is no suspect:\n{text}"
        );
    }
    assert!(text.trim_end().ends_with("in the whole database"), "{text}");

    // One day only: a day with no rows has no suspects and still says so.
    let out = Command::new("bash")
        .arg(repo.join("scripts/suspects.sh"))
        .args(["--day", "1999-01-01"])
        .env("NG_DB", &db)
        .env("NG_PB_FILE", &bests)
        .env("NG_PB_SKIP", &skip)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "suspects: 0 in 1999-01-01"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
