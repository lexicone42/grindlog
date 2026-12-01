//! SQLite persistence via sqlx. All times are i64 milliseconds; wall-clock
//! timestamps are unix epoch milliseconds (UTC).

use anyhow::Result;
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{FromRow, Row, SqlitePool};

pub const OUTCOME_FINISHED: &str = "finished";
pub const OUTCOME_RESET: &str = "reset";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  game TEXT NOT NULL,
  category TEXT NOT NULL,
  attempt_number INTEGER NOT NULL,
  started_at_ms INTEGER NOT NULL,
  ended_at_ms INTEGER NOT NULL,
  outcome TEXT NOT NULL,          -- 'finished' | 'reset'
  reset_reason TEXT,              -- 'zeroed' | 'disappeared' | 'desync'
  final_time_ms INTEGER,          -- set when finished (or corrected)
  last_timer_ms INTEGER,          -- last timer value seen (context for resets)
  session_id INTEGER,             -- broadcast this run belongs to
  ls_attempt INTEGER              -- LiveSplit's lifetime attempt counter
);
CREATE INDEX IF NOT EXISTS idx_runs_game ON runs (game, category);
CREATE INDEX IF NOT EXISTS idx_runs_started ON runs (started_at_ms);

CREATE TABLE IF NOT EXISTS transitions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at_ms INTEGER NOT NULL,
  from_phase TEXT NOT NULL,
  to_phase TEXT NOT NULL,
  game TEXT NOT NULL,
  category TEXT NOT NULL,
  detail TEXT
);

CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS splits (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id INTEGER NOT NULL,
  act_index INTEGER NOT NULL,
  act_name TEXT NOT NULL,
  cumulative_ms INTEGER NOT NULL,
  segment_ms INTEGER              -- cumulative minus previous act (when known)
);
CREATE INDEX IF NOT EXISTS idx_splits_run ON splits (run_id);

CREATE TABLE IF NOT EXISTS sessions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  started_at_ms INTEGER NOT NULL,
  ended_at_ms INTEGER,            -- NULL while the broadcast is ongoing
  source TEXT NOT NULL,           -- 'hls' | 'streamlink' | 'vod' | 'file'
  label TEXT NOT NULL,            -- channel name, vod id, or file path
  tag TEXT,                       -- e.g. 'arcathlon' for marathon broadcasts
  -- capture health, updated while the session runs
  frames INTEGER,                 -- frames analyzed
  parsed INTEGER,                 -- frames whose timer OCR parsed
  probing INTEGER,                -- frames spent without a locked layout
  relocks INTEGER,                -- layout locks/switches/re-anchors
  counter_reads INTEGER,          -- attempt-counter reads accepted
  events TEXT                     -- JSON [{t, k, d}] of layout events
);
"#;

pub async fn open(path: &str) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        // WAL lets `report` read while the live bot is writing.
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await?;
    sqlx::raw_sql(SCHEMA).execute(&pool).await?;
    // Migrations for databases created before newer columns existed.
    for (table, col, ty) in [
        ("runs", "session_id", "INTEGER"),
        ("runs", "ls_attempt", "INTEGER"),
        ("sessions", "tag", "TEXT"),
        ("sessions", "frames", "INTEGER"),
        ("sessions", "parsed", "INTEGER"),
        ("sessions", "probing", "INTEGER"),
        ("sessions", "relocks", "INTEGER"),
        ("sessions", "counter_reads", "INTEGER"),
        ("sessions", "events", "TEXT"),
        // The Twitch VOD of the broadcast, when known: live sessions look it
        // up at open, VOD sessions know it. With the broadcast's start, a
        // run's position in the VOD is `started_at_ms - vod_created_at_ms`.
        ("sessions", "vod_id", "TEXT"),
        ("sessions", "vod_created_at_ms", "INTEGER"),
    ] {
        let has: Option<i64> = sqlx::query_scalar(&format!(
            "SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?"
        ))
        .bind(col)
        .fetch_optional(&pool)
        .await?;
        if has.is_none() {
            sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN {col} {ty}"))
                .execute(&pool)
                .await?;
        }
    }
    Ok(pool)
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
pub struct RunRow {
    pub id: i64,
    pub game: String,
    pub category: String,
    pub attempt_number: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub outcome: String,
    pub reset_reason: Option<String>,
    pub final_time_ms: Option<i64>,
    pub last_timer_ms: Option<i64>,
    pub session_id: Option<i64>,
    pub ls_attempt: Option<i64>,
}

impl RunRow {
    /// How the run is named to people; see [`run_no`].
    pub fn run_no(&self) -> String {
        run_no(self.ls_attempt, self.attempt_number)
    }
}

/// The run's name in chat and the log: the runner's own LiveSplit attempt
/// counter ("run 96677") when it was read, and only otherwise our tracked
/// ordinal, marked as such ("tracked #2056") so nobody mistakes it for his.
/// The finish announcement, every chat reply and the site follow this one
/// rule, so a run is called the same thing everywhere.
pub fn run_no(ls_attempt: Option<i64>, attempt_number: i64) -> String {
    match ls_attempt {
        Some(n) => format!("run {n}"),
        None => format!("tracked #{attempt_number}"),
    }
}

pub struct NewRun<'a> {
    pub game: &'a str,
    pub category: &'a str,
    pub attempt_number: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub outcome: &'a str,
    pub reset_reason: Option<&'a str>,
    pub final_time_ms: Option<i64>,
    pub last_timer_ms: Option<i64>,
    pub session_id: Option<i64>,
    pub ls_attempt: Option<i64>,
}

pub async fn insert_run(pool: &SqlitePool, r: NewRun<'_>) -> Result<i64> {
    let res = sqlx::query(
        "INSERT INTO runs (game, category, attempt_number, started_at_ms, ended_at_ms, \
         outcome, reset_reason, final_time_ms, last_timer_ms, session_id, ls_attempt) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(r.game)
    .bind(r.category)
    .bind(r.attempt_number)
    .bind(r.started_at_ms)
    .bind(r.ended_at_ms)
    .bind(r.outcome)
    .bind(r.reset_reason)
    .bind(r.final_time_ms)
    .bind(r.last_timer_ms)
    .bind(r.session_id)
    .bind(r.ls_attempt)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn open_session(
    pool: &SqlitePool,
    started_at_ms: i64,
    source: &str,
    label: &str,
    tag: Option<&str>,
    vod: Option<(&str, i64)>,
) -> Result<i64> {
    let res = sqlx::query(
        "INSERT INTO sessions (started_at_ms, source, label, tag, vod_id, vod_created_at_ms) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(started_at_ms)
    .bind(source)
    .bind(label)
    .bind(tag)
    .bind(vod.map(|v| v.0))
    .bind(vod.map(|v| v.1))
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

/// The broadcast's VOD, learned after the session opened (Twitch creates the
/// archive a little after a stream starts).
pub async fn set_session_vod(
    pool: &SqlitePool,
    id: i64,
    vod_id: &str,
    vod_created_at_ms: i64,
) -> Result<()> {
    sqlx::query("UPDATE sessions SET vod_id = ?, vod_created_at_ms = ? WHERE id = ?")
        .bind(vod_id)
        .bind(vod_created_at_ms)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Name the broadcast, once the pane says what it is: the marathon tracker
/// tags a session with the event whose board it is following, so a marathon
/// day is identifiable without joining through its runs.
pub async fn set_session_tag(pool: &SqlitePool, id: i64, tag: &str) -> Result<()> {
    sqlx::query("UPDATE sessions SET tag = ? WHERE id = ?")
        .bind(tag)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The cumulative times a marathon event already has runs for, over the
/// window a broadcast can span, with the game each was filed under. A board
/// completion is recorded with the marathon total it happened at in
/// `last_timer_ms`, and within one run of an event that column is strictly
/// increasing, so it identifies a completion — which is what lets a bot
/// restarted mid-event pick the board up again without recording the
/// finished games a second time. Not across runs: two runs of one event on
/// one broadcast can finish different games on the same cumulative
/// (2026-10-06: 1:54:17 was the first run's Faria and the second run's
/// Monster Party), so the game comes with it, and when each ended, which
/// says which run it was (`marathon::this_run`).
pub async fn marathon_filed(
    pool: &SqlitePool,
    category: &str,
    since_ms: i64,
) -> Result<Vec<(i64, String, i64)>> {
    let v = sqlx::query_as::<_, (i64, String, i64)>(
        "SELECT last_timer_ms, game, ended_at_ms FROM runs WHERE category = ? AND ended_at_ms >= ? \
         AND last_timer_ms IS NOT NULL",
    )
    .bind(category)
    .bind(since_ms)
    .fetch_all(pool)
    .await?;
    Ok(v)
}

/// The highest LiveSplit number recorded for a game: the seed of its
/// counter tracker. Each splits file counts on its own.
pub async fn max_ls_attempt(pool: &SqlitePool, game: &str, category: &str) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(ls_attempt) FROM runs WHERE game = ? AND category = ?",
    )
    .bind(game)
    .bind(category)
    .fetch_one(pool)
    .await?)
}

/// Forget an attempt number that turned out to be a misread, wherever it was
/// recorded for this game in this session (fill-run-numbers infers it again
/// from its neighbours). Returns how many rows were cleared.
pub async fn clear_ls_attempt(
    pool: &SqlitePool,
    session_id: i64,
    game: &str,
    category: &str,
    value: i64,
) -> Result<u64> {
    let res = sqlx::query(
        "UPDATE runs SET ls_attempt = NULL \
         WHERE ls_attempt = ? AND session_id = ? AND game = ? AND category = ?",
    )
    .bind(value)
    .bind(session_id)
    .bind(game)
    .bind(category)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Close sessions left open by a process that died: ended at their last
/// run's end, or at their start when they recorded nothing. Returns how many.
pub async fn close_stale_sessions(pool: &SqlitePool) -> Result<u64> {
    let res = sqlx::query(
        "UPDATE sessions SET ended_at_ms = COALESCE( \
           (SELECT MAX(r.ended_at_ms) FROM runs r WHERE r.session_id = sessions.id), started_at_ms) \
         WHERE ended_at_ms IS NULL",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

pub async fn close_session(pool: &SqlitePool, id: i64, ended_at_ms: i64) -> Result<()> {
    sqlx::query("UPDATE sessions SET ended_at_ms = ? WHERE id = ?")
        .bind(ended_at_ms)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Capture health of one session: how much of the feed was read and what
/// the layout machinery did. Persisted on the session row so a bad day shows
/// up on the site instead of only in a log file.
#[derive(Debug, Clone, Default)]
pub struct SessionHealth {
    pub frames: i64,
    pub parsed: i64,
    pub probing: i64,
    pub relocks: i64,
    pub counter_reads: i64,
    pub events: Vec<serde_json::Value>,
}

impl SessionHealth {
    /// Record a session event (layout lock/switch/relock/drift/geometry,
    /// title, suspended/resumed, reference, counter); capped so a
    /// pathological day can't grow the row without bound.
    pub fn event(&mut self, at_ms: i64, kind: &str, detail: impl Into<String>) {
        self.push(serde_json::json!({"t": at_ms, "k": kind, "d": detail.into()}));
    }

    /// The cap keeps the NEWEST events, not the first 400. A full list used
    /// to refuse everything after it: on 2026-11-25 a morning of "Quest of
    /// the Crystal Palace" read in dozens of spellings filled it by 22:00
    /// UTC, the afternoon's Ninja Gaiden title never got in, and the site's
    /// live panel — which shows the last title event — said "last board
    /// read was Crystal Palace" through two hours of Ninja Gaiden runs. A
    /// marathon's "ended" would have been refused the same way. The oldest
    /// title read makes room (titles are the bulk, and an old spelling is
    /// the least worth keeping); with none left, the oldest event that is
    /// not a marathon's, whose state lines the panel reads back.
    fn push(&mut self, e: serde_json::Value) {
        const CAP: usize = 400;
        if self.events.len() >= CAP {
            let oldest = |k: &dyn Fn(&serde_json::Value) -> bool| self.events.iter().position(k);
            let evict =
                oldest(&|e| e["k"] == "title").or_else(|| oldest(&|e| e["k"] != "marathon"));
            match evict {
                Some(i) => {
                    self.events.remove(i);
                }
                None => return,
            }
        }
        self.events.push(e);
    }

    /// An event that also knows the canonical name of what it read.
    ///
    /// `d` stays the RAW reading, because that is the diagnostic record —
    /// the identity report counts spellings, and one session producing
    /// fifty-one of them is the thing worth seeing. `c` is what to show a
    /// person. Only a `title` event carries it, and only when the tracker
    /// managed to place the board.
    pub fn event_named(
        &mut self,
        at_ms: i64,
        kind: &str,
        detail: impl Into<String>,
        canonical: &str,
    ) {
        self.push(serde_json::json!({"t": at_ms, "k": kind, "d": detail.into(), "c": canonical}));
    }
}

#[cfg(test)]
mod event_cap_tests {
    use super::SessionHealth;

    /// A full event list keeps the newest: the title read after the cap is
    /// what the live panel shows, and a marathon's state lines survive.
    #[test]
    fn a_full_event_list_evicts_the_oldest_title_for_a_new_event() {
        let mut h = SessionHealth::default();
        h.event(0, "marathon", "Big 20 #23 run started");
        for i in 1..=500 {
            h.event(i, "title", format!("C stal Palace {i}"));
        }
        assert_eq!(h.events.len(), 400);
        h.event_named(600, "title", "Ninja Gaiden (NES)", "Ninja Gaiden (NES)");
        h.event(601, "marathon", "Big 20 #23 run ended");
        assert_eq!(h.events.len(), 400);
        let last_title = h.events.iter().rev().find(|e| e["k"] == "title").unwrap();
        assert_eq!(last_title["d"], "Ninja Gaiden (NES)");
        assert_eq!(h.events[0]["d"], "Big 20 #23 run started");
        assert_eq!(h.events.last().unwrap()["d"], "Big 20 #23 run ended");
        // Times stay in order: eviction removes, it never reorders.
        let ts: Vec<i64> = h.events.iter().map(|e| e["t"].as_i64().unwrap()).collect();
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
    }
}

pub async fn update_session_health(pool: &SqlitePool, id: i64, h: &SessionHealth) -> Result<()> {
    sqlx::query(
        "UPDATE sessions SET frames = ?, parsed = ?, probing = ?, relocks = ?, counter_reads = ?, events = ? \
         WHERE id = ?",
    )
    .bind(h.frames)
    .bind(h.parsed)
    .bind(h.probing)
    .bind(h.relocks)
    .bind(h.counter_reads)
    .bind(serde_json::Value::Array(h.events.clone()).to_string())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub source: String,
    pub label: String,
    pub tag: Option<String>,
    pub attempts: i64,
    pub finished: i64,
    pub best_ms: Option<i64>,
    pub frames: Option<i64>,
    pub parsed: Option<i64>,
    pub probing: Option<i64>,
    pub relocks: Option<i64>,
    pub counter_reads: Option<i64>,
    pub events: Option<serde_json::Value>,
    /// The broadcast's Twitch VOD and its start, when known.
    pub vod_id: Option<String>,
    pub vod_created_at_ms: Option<i64>,
}

/// Every session, with what the tracked game did in it.
///
/// `attempts`, `finished` and `best_ms` count runs of `game`/`category`
/// ONLY. A broadcast can hold runs of other games — a marathon day records
/// one run per game of the event, all under the live session — and counting
/// those here would change what the report's and the feed's session numbers
/// mean: "attempts" is this game's attempts, and a session's `best_ms` is
/// its best finish OF THIS GAME, not the shortest game of somebody's
/// ten-game day.
pub async fn recent_sessions(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    limit: i64,
) -> Result<Vec<SessionSummary>> {
    let rows = sqlx::query(
        "SELECT s.id, s.started_at_ms, s.ended_at_ms, s.source, s.label, s.tag, \
         s.frames, s.parsed, s.probing, s.relocks, s.counter_reads, s.events, \
         s.vod_id, s.vod_created_at_ms, \
         COUNT(r.id) AS attempts, \
         COALESCE(SUM(CASE WHEN r.outcome = 'finished' THEN 1 ELSE 0 END), 0) AS finished, \
         MIN(CASE WHEN r.outcome = 'finished' THEN r.final_time_ms END) AS best_ms \
         FROM sessions s LEFT JOIN runs r \
           ON r.session_id = s.id AND r.game = ? AND r.category = ? \
         GROUP BY s.id ORDER BY s.started_at_ms DESC, s.id DESC LIMIT ?",
    )
    .bind(game)
    .bind(category)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| SessionSummary {
            id: r.get("id"),
            started_at_ms: r.get("started_at_ms"),
            ended_at_ms: r.get("ended_at_ms"),
            source: r.get("source"),
            label: r.get("label"),
            tag: r.get("tag"),
            attempts: r.get("attempts"),
            finished: r.get("finished"),
            best_ms: r.get("best_ms"),
            frames: r.get("frames"),
            parsed: r.get("parsed"),
            probing: r.get("probing"),
            relocks: r.get("relocks"),
            counter_reads: r.get("counter_reads"),
            events: r
                .get::<Option<String>, _>("events")
                .and_then(|s| serde_json::from_str(&s).ok()),
            vod_id: r.get("vod_id"),
            vod_created_at_ms: r.get("vod_created_at_ms"),
        })
        .collect())
}

pub async fn next_attempt_number(pool: &SqlitePool, game: &str, category: &str) -> Result<i64> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE game = ? AND category = ?")
        .bind(game)
        .bind(category)
        .fetch_one(pool)
        .await?;
    Ok(n + 1)
}

/// Settings key: when `ls_season_best_ms` was read off the layout (unix ms).
pub const SEASON_BEST_AT_KEY: &str = "ls_season_best_at_ms";
/// Settings key: when `ls_sob_ms` was last read off the layout (unix ms), so
/// the site can tell which season a sum of best belongs to.
pub const SOB_AT_KEY: &str = "ls_sob_at_ms";

/// Does a season best read off the layout at `read_at` still stand as the
/// time to beat in a season that began at `season_start`? With no season
/// configured it always does; with one, only a reading made since it began
/// (a reading with no recorded time predates the setting, and the season).
pub fn season_reading_stands(read_at: Option<i64>, season_start: Option<i64>) -> bool {
    match (season_start, read_at) {
        (None, _) => true,
        (Some(s), Some(at)) => at >= s,
        (Some(_), None) => false,
    }
}

pub async fn personal_best(
    pool: &SqlitePool,
    game: &str,
    category: &str,
) -> Result<Option<RunRow>> {
    personal_best_since(pool, game, category, 0).await
}

/// The fastest finish among runs started at or after `since_ms`: the best
/// of a season (`game.seasons`).
pub async fn personal_best_since(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    since_ms: i64,
) -> Result<Option<RunRow>> {
    let row = sqlx::query_as::<_, RunRow>(
        "SELECT * FROM runs WHERE game = ? AND category = ? AND outcome = 'finished' \
         AND final_time_ms IS NOT NULL AND started_at_ms >= ? \
         ORDER BY final_time_ms ASC, id ASC LIMIT 1",
    )
    .bind(game)
    .bind(category)
    .bind(since_ms)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// The most recent run of a game/category: the one that *started* last, not
/// the last row inserted. Imports and backfills add older days after newer
/// ones, so the highest id can be a run from weeks ago; `!lastrun`,
/// `!correct` and `!void` mean the run the chat just watched.
pub async fn last_run(pool: &SqlitePool, game: &str, category: &str) -> Result<Option<RunRow>> {
    let row = sqlx::query_as::<_, RunRow>(
        "SELECT * FROM runs WHERE game = ? AND category = ? \
         ORDER BY started_at_ms DESC, id DESC LIMIT 1",
    )
    .bind(game)
    .bind(category)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// The previous run-through's time for a game: the finished run of the
/// game and category that started last before `before_ms`, with when it
/// started.
pub async fn previous_time(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    before_ms: i64,
) -> Result<Option<(i64, i64)>> {
    let row = sqlx::query_as::<_, (i64, i64)>(
        "SELECT final_time_ms, started_at_ms FROM runs WHERE game = ? AND category = ? \
         AND outcome = 'finished' AND final_time_ms IS NOT NULL AND started_at_ms < ? \
         ORDER BY started_at_ms DESC, id DESC LIMIT 1",
    )
    .bind(game)
    .bind(category)
    .bind(before_ms)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

async fn run_by_id(pool: &SqlitePool, id: i64) -> Result<Option<RunRow>> {
    let row = sqlx::query_as::<_, RunRow>("SELECT * FROM runs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TodayStats {
    pub attempts: i64,
    pub finished: i64,
    pub resets: i64,
    pub best_ms: Option<i64>,
}

pub async fn today_stats(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    day_start_ms: i64,
) -> Result<TodayStats> {
    let row = sqlx::query(
        "SELECT COUNT(*) AS attempts, \
         COALESCE(SUM(CASE WHEN outcome = 'finished' THEN 1 ELSE 0 END), 0) AS finished, \
         COALESCE(SUM(CASE WHEN outcome = 'reset' THEN 1 ELSE 0 END), 0) AS resets, \
         MIN(CASE WHEN outcome = 'finished' THEN final_time_ms END) AS best_ms \
         FROM runs WHERE game = ? AND category = ? AND started_at_ms >= ?",
    )
    .bind(game)
    .bind(category)
    .bind(day_start_ms)
    .fetch_one(pool)
    .await?;
    Ok(TodayStats {
        attempts: row.get("attempts"),
        finished: row.get("finished"),
        resets: row.get("resets"),
        best_ms: row.get("best_ms"),
    })
}

pub async fn total_attempts(pool: &SqlitePool, game: &str, category: &str) -> Result<i64> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE game = ? AND category = ?")
        .bind(game)
        .bind(category)
        .fetch_one(pool)
        .await?;
    Ok(n)
}

/// Overwrite the final time of the most recent run of a game/category (mod
/// `!correct`, see [`last_run`] for which run that is); also flips its
/// outcome to finished, since a corrected time implies completion. Returns
/// the corrected row.
pub async fn correct_last_run(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    final_ms: i64,
) -> Result<Option<RunRow>> {
    let Some(row) = last_run(pool, game, category).await? else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE runs SET final_time_ms = ?, outcome = 'finished', reset_reason = NULL \
         WHERE id = ?",
    )
    .bind(final_ms)
    .bind(row.id)
    .execute(pool)
    .await?;
    run_by_id(pool, row.id).await
}

/// Delete the most recent run of a game/category (mod `!void`, see
/// [`last_run`] for which run that is). Returns the deleted row.
pub async fn void_last_run(
    pool: &SqlitePool,
    game: &str,
    category: &str,
) -> Result<Option<RunRow>> {
    let Some(row) = last_run(pool, game, category).await? else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM runs WHERE id = ?")
        .bind(row.id)
        .execute(pool)
        .await?;
    Ok(Some(row))
}

pub async fn log_transition(
    pool: &SqlitePool,
    at_ms: i64,
    from_phase: &str,
    to_phase: &str,
    game: &str,
    category: &str,
    detail: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO transitions (at_ms, from_phase, to_phase, game, category, detail) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(at_ms)
    .bind(from_phase)
    .bind(to_phase)
    .bind(game)
    .bind(category)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_setting(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    let v: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(v)
}

pub async fn set_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// All runs for a game/category started at or after `since_ms`, in order.
pub async fn runs_since(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    since_ms: i64,
) -> Result<Vec<RunRow>> {
    let rows = sqlx::query_as::<_, RunRow>(
        "SELECT * FROM runs WHERE game = ? AND category = ? AND started_at_ms >= ? ORDER BY id",
    )
    .bind(game)
    .bind(category)
    .bind(since_ms)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The last runs of the tracked game, most recent first.
///
/// By `started_at_ms`, not by row id, and scoped to the game — this was
/// the only run query in the module with neither. Importing a VOD writes
/// rows with fresh ids and months-old timestamps, so id order stopped
/// being time order the first time a marathon was imported: this returned
/// fifteen Arcathlon rows from July while the newest actual run was Ninja
/// Gaiden in September, and published them as "recent runs" in the feed.
/// Its two siblings, `last_run` and `runs_brief`, already carry comments
/// about exactly this trap.
pub async fn recent_runs(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    limit: i64,
) -> Result<Vec<RunRow>> {
    let rows = sqlx::query_as::<_, RunRow>(
        "SELECT * FROM runs WHERE game = ? AND category = ? \
         ORDER BY started_at_ms DESC, id DESC LIMIT ?",
    )
    .bind(game)
    .bind(category)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, Serialize)]
pub struct DayStats {
    pub day: String,
    pub attempts: i64,
    pub finished: i64,
    pub resets: i64,
    pub best_ms: Option<i64>,
    /// The runner's own attempt counter at the day's first and last recorded
    /// run: `last_no - first_no + 1` is how many attempts he really made,
    /// which is the honest denominator for how many we captured.
    pub first_no: Option<i64>,
    pub last_no: Option<i64>,
}

/// Per-local-day breakdown for one game/category, oldest first.
pub async fn daily_stats(pool: &SqlitePool, game: &str, category: &str) -> Result<Vec<DayStats>> {
    let rows = sqlx::query(
        "SELECT date(started_at_ms / 1000, 'unixepoch', 'localtime') AS day, \
         COUNT(*) AS attempts, \
         COALESCE(SUM(CASE WHEN outcome = 'finished' THEN 1 ELSE 0 END), 0) AS finished, \
         COALESCE(SUM(CASE WHEN outcome = 'reset' THEN 1 ELSE 0 END), 0) AS resets, \
         MIN(CASE WHEN outcome = 'finished' THEN final_time_ms END) AS best_ms, \
         MIN(ls_attempt) AS first_no, MAX(ls_attempt) AS last_no \
         FROM runs WHERE game = ? AND category = ? GROUP BY day ORDER BY day",
    )
    .bind(game)
    .bind(category)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| DayStats {
            day: r.get("day"),
            attempts: r.get("attempts"),
            finished: r.get("finished"),
            resets: r.get("resets"),
            best_ms: r.get("best_ms"),
            first_no: r.get("first_no"),
            last_no: r.get("last_no"),
        })
        .collect())
}

/// Insert the recorded splits of a completed run. Segment times are derived
/// from consecutive cumulative values (only when the previous act is known).
pub async fn insert_splits(
    pool: &SqlitePool,
    run_id: i64,
    splits: &[crate::splits::RecordedSplit],
) -> Result<()> {
    for (n, s) in splits.iter().enumerate() {
        let segment_ms = if s.act_index == 0 {
            Some(s.cumulative_ms)
        } else {
            // previous recorded split must be exactly the preceding act
            splits[..n]
                .iter()
                .find(|p| p.act_index + 1 == s.act_index)
                .map(|p| s.cumulative_ms - p.cumulative_ms)
        };
        sqlx::query(
            "INSERT INTO splits (run_id, act_index, act_name, cumulative_ms, segment_ms) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(run_id)
        .bind(s.act_index as i64)
        .bind(&s.act_name)
        .bind(s.cumulative_ms)
        .bind(segment_ms)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct SplitRow {
    pub act_index: i64,
    pub act_name: String,
    pub cumulative_ms: i64,
    pub segment_ms: Option<i64>,
}

/// Splits (with their run ids) for all runs of a game/category started at or
/// after `since_ms` — feeds the site's per-run detail view.
pub async fn splits_since(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    since_ms: i64,
) -> Result<Vec<(i64, SplitRow)>> {
    let rows = sqlx::query(
        "SELECT s.run_id, s.act_index, s.act_name, s.cumulative_ms, s.segment_ms \
         FROM splits s JOIN runs r ON r.id = s.run_id \
         WHERE r.game = ? AND r.category = ? AND r.started_at_ms >= ? \
         ORDER BY s.run_id, s.act_index",
    )
    .bind(game)
    .bind(category)
    .bind(since_ms)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get("run_id"),
                SplitRow {
                    act_index: r.get("act_index"),
                    act_name: r.get("act_name"),
                    cumulative_ms: r.get("cumulative_ms"),
                    segment_ms: r.get("segment_ms"),
                },
            )
        })
        .collect())
}

pub async fn run_splits(pool: &SqlitePool, run_id: i64) -> Result<Vec<SplitRow>> {
    let rows = sqlx::query(
        "SELECT act_index, act_name, cumulative_ms, segment_ms FROM splits \
         WHERE run_id = ? ORDER BY act_index",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| SplitRow {
            act_index: r.get("act_index"),
            act_name: r.get("act_name"),
            cumulative_ms: r.get("cumulative_ms"),
            segment_ms: r.get("segment_ms"),
        })
        .collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct Gold {
    pub act_index: i64,
    pub act_name: String,
    pub gold_ms: i64,
    pub samples: i64,
    /// When the gold was set (start of the run that holds it).
    pub set_at_ms: i64,
}

/// Best plausible (gold) segment per act across all recorded runs of a
/// game/category, with the date each gold was set. A segment counts only if
/// it is at least 85% of the act's median segment (a real gold sits a few
/// percent under the median; a misread column is 20-90% under), and the
/// final act's gold comes only from runs that finished, since on a reset run
/// that column can only hold a misread of the comparison row. `samples` is
/// the number of recorded segments for the act, before this filter.
pub async fn golds(pool: &SqlitePool, game: &str, category: &str) -> Result<Vec<Gold>> {
    golds_between(pool, game, category, 0, i64::MAX).await
}

/// The golds of the runs started in `[from_ms, until_ms)`: a season's.
pub async fn golds_between(
    pool: &SqlitePool,
    game: &str,
    category: &str,
    from_ms: i64,
    until_ms: i64,
) -> Result<Vec<Gold>> {
    let rows = sqlx::query(
        /* A gold is the fastest segment that is plausible. Plausible means: not
           more than 15% under the act's MEDIAN (a real personal gold sits a
           few percent under it; a misread column is 20-90% under), and for
           the final act, from a run that actually finished — its segment is
           the finish, and on a reset run the column can only have supplied a
           misread of the comparison row. The median, not the mean: one
           absurd segment drags a mean far enough to let others through. */
        "WITH seg AS ( \
           SELECT s.act_index, s.act_name, s.segment_ms, r.started_at_ms, r.outcome, \
                  ROW_NUMBER() OVER (PARTITION BY s.act_index ORDER BY s.segment_ms) AS rk, \
                  COUNT(*) OVER (PARTITION BY s.act_index) AS cnt \
           FROM splits s JOIN runs r ON r.id = s.run_id \
           WHERE r.game = ? AND r.category = ? AND s.segment_ms IS NOT NULL \
             AND r.started_at_ms >= ? AND r.started_at_ms < ?), \
         med AS (SELECT act_index, segment_ms AS m FROM seg WHERE rk = (cnt + 1) / 2), \
         last AS (SELECT MAX(act_index) AS i FROM seg), \
         ok AS ( \
           SELECT seg.*, ROW_NUMBER() OVER (PARTITION BY seg.act_index \
                                            ORDER BY seg.segment_ms, seg.started_at_ms) AS rn \
           FROM seg JOIN med ON med.act_index = seg.act_index, last \
           WHERE seg.segment_ms >= 0.85 * med.m \
             AND (seg.act_index < last.i OR seg.outcome = 'finished')) \
         SELECT act_index, act_name, segment_ms AS gold_ms, started_at_ms AS set_at_ms, cnt AS samples \
         FROM ok WHERE rn = 1 ORDER BY act_index",
    )
    .bind(game)
    .bind(category)
    .bind(from_ms)
    .bind(until_ms)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Gold {
            act_index: r.get("act_index"),
            act_name: r.get("act_name"),
            gold_ms: r.get("gold_ms"),
            samples: r.get("samples"),
            set_at_ms: r.get("set_at_ms"),
        })
        .collect())
}

/// All runs for a game/category in chronological order (started_at_ms, then
/// id), trimmed for stats. Not insertion order: imports and backfills add
/// older days after newer ones, and PB progression, streaks and survival
/// only make sense in time order.
pub async fn runs_brief(
    pool: &SqlitePool,
    game: &str,
    category: &str,
) -> Result<Vec<crate::stats::RunBrief>> {
    let rows = sqlx::query(
        // Chronological, not insertion order: imports and backfills add older
        // days after newer ones, and everything derived from this sequence
        // (PB progression, streaks, survival) is only meaningful in time order.
        "SELECT started_at_ms, attempt_number, ls_attempt, outcome, final_time_ms, last_timer_ms \
         FROM runs WHERE game = ? AND category = ? ORDER BY started_at_ms, id",
    )
    .bind(game)
    .bind(category)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| crate::stats::RunBrief {
            started_at_ms: r.get("started_at_ms"),
            attempt_number: r.get("attempt_number"),
            ls_attempt: r.get("ls_attempt"),
            finished: r.get::<String, _>("outcome") == OUTCOME_FINISHED,
            final_time_ms: r.get("final_time_ms"),
            last_timer_ms: r.get("last_timer_ms"),
        })
        .collect())
}

/// What the pane was last seen timing, and whether the stream is up.
///
/// The bot reads the LiveSplit header on every pane pass and records it as
/// a `title` session event, whether or not it records runs from that
/// board. So it knows he is playing Die Hard even though Die Hard has no
/// runs and never will under this configuration — which is exactly what a
/// front page should lead with, and what a page built only from `runs`
/// cannot say.
#[derive(Debug, Clone, Serialize)]
pub struct NowPlaying {
    /// A capture session is open. Not the same as "a game is on screen".
    pub live: bool,
    /// The header as the pane last read it, and the category under it.
    pub game: Option<String>,
    pub category: Option<String>,
    /// When that reading was taken. Old means the pane has not been
    /// legible since, not that he stopped playing.
    pub at_ms: Option<i64>,
    /// A marathon board in force — his full run of the race — and how far
    /// it has got: the rows recorded so far this session and the cumulative
    /// the last of them ended at. The panel leads with this over the game
    /// name, because on that board the game name is one row of twenty.
    pub marathon: Option<MarathonNow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MarathonNow {
    /// The event's category, as the [[games]] entry names it.
    pub category: String,
    pub games: i64,
    pub reached_ms: Option<i64>,
    pub since_ms: i64,
}

/// The last board the pane reported, looking back through recent sessions
/// until one has a title. A broadcast that opens on a waiting screen has
/// no title of its own for a while, and "what he played last time" is a
/// better answer for a front page than nothing at all.
pub async fn now_playing(pool: &SqlitePool) -> Result<NowPlaying> {
    // By WHEN THE BROADCAST WAS, not by row id. Importing a VOD writes a
    // session with a fresh id and a months-old timestamp, so `ORDER BY id`
    // makes the newest import look like the newest broadcast — it reported
    // a July marathon as what was on screen.
    let rows = sqlx::query(
        "SELECT id, vod_id, ended_at_ms IS NULL AS open, source, COALESCE(events,'[]') AS events \
         FROM sessions ORDER BY started_at_ms DESC LIMIT 40",
    )
    .fetch_all(pool)
    .await?;
    // Live is any open capture of the stream, not merely the newest row.
    let live = rows
        .iter()
        .any(|r| r.get::<i64, _>("open") == 1 && r.get::<String, _>("source") == "hls");
    for r in &rows {
        let events: Vec<serde_json::Value> =
            serde_json::from_str(&r.get::<String, _>("events")).unwrap_or_default();
        let titles: Vec<&serde_json::Value> =
            events.iter().rev().filter(|e| e["k"] == "title").collect();
        // A marathon board in force: the newest marathon event says the
        // event started, or that its board was replaced under it (a rebuilt
        // tracker, the event still on); "ended" is the one that closes it.
        // The rows it has recorded are this session's runs of its category.
        // The tracker writes every completion as a marathon event too
        // ("Hydlide 18:32.0"), so the newest marathon event is not the
        // state: the newest one that says started, resumed, replaced or
        // ended is. "Resumed" is a tracker carried on with after a drop or a
        // restart (app.rs, MarathonKeep): the new session's only state line.
        let is_state = |d: &str| {
            d.ends_with(" started")
                || d.ends_with(" resumed")
                || d.ends_with(" board replaced")
                || d.ends_with(" ended")
        };
        let marathon = match events
            .iter()
            .rev()
            .find(|e| e["k"] == "marathon" && e["d"].as_str().is_some_and(is_state))
        {
            Some(e) => {
                let d = e["d"].as_str().unwrap_or_default();
                let category = d
                    .strip_suffix(" started")
                    .or_else(|| d.strip_suffix(" resumed"))
                    .or_else(|| d.strip_suffix(" board replaced"))
                    .map(str::to_string);
                match category {
                    Some(category) if r.get::<i64, _>("open") == 1 => {
                        // Across the BROADCAST, not this capture session: the bot
                        // restarts (a rollout mid-run, a reconnect) open a new
                        // session over the same run, and its rows so far are in
                        // the earlier ones. Sessions of one broadcast share its
                        // vod_id; before the archive resolves, this session alone.
                        let sid: i64 = r.get("id");
                        let vod: Option<String> = r.get("vod_id");
                        let row = sqlx::query(
                            "SELECT COUNT(*) AS n, MAX(r.last_timer_ms) AS reached \
                             FROM runs r JOIN sessions s ON r.session_id = s.id \
                             WHERE r.category = ? \
                               AND (r.session_id = ? OR (? IS NOT NULL AND s.vod_id = ?))",
                        )
                        .bind(&category)
                        .bind(sid)
                        .bind(&vod)
                        .bind(&vod)
                        .fetch_one(pool)
                        .await?;
                        Some(MarathonNow {
                            category,
                            games: row.get::<i64, _>("n"),
                            reached_ms: row.get::<Option<i64>, _>("reached"),
                            since_ms: e["t"].as_i64().unwrap_or_default(),
                        })
                    }
                    _ => None,
                }
            }
            None => None,
        };
        if let (None, Some(m)) = (titles.first(), marathon.as_ref()) {
            return Ok(NowPlaying {
                live,
                game: None,
                category: None,
                at_ms: Some(m.since_ms),
                marathon,
            });
        }
        if let Some(last) = titles.first() {
            // WHEN comes from the newest title event; WHAT comes from the
            // newest one the tracker managed to name.
            //
            // Not the same event, and that is the point. One board is read
            // many ways and only some of them place: Steel Legion arrived as
            // "Steel Leg:on", "Stee! Leg:on", "Steel Le" and "Any% All
            // osses" within a minute, and the roster folds the first and
            // third and not the others. Taking the name off the newest event
            // alone is a coin flip, and it came up "Stee! Leg:on" on the
            // page while the tracker was recording runs under Steel Legion.
            //
            // Walking back is bounded to this session and stops at the first
            // name found, so a board change replaces it as soon as ONE
            // reading of the new board places. What it can be wrong about is
            // a nameable board followed by an unnameable one, where it keeps
            // saying the old name — a stale label on a panel. The runs
            // themselves never inherit it: `ForeignRun` is cleared on a pass
            // that names nothing, precisely so a stale name cannot become a
            // wrong row.
            let named = titles.iter().find_map(|e| e["c"].as_str());
            return Ok(NowPlaying {
                live,
                game: named.or(last["d"].as_str()).map(str::to_string),
                category: None,
                at_ms: last["t"].as_i64(),
                marathon,
            });
        }
    }
    Ok(NowPlaying {
        live,
        game: None,
        category: None,
        at_ms: None,
        marathon: None,
    })
}

/// One run of a game this deployment does not follow, with the broadcast
/// it belongs to. A marathon puts ten of these in one session, which is
/// what lets the report group them back into the event they were.
#[derive(Debug, Clone, Serialize)]
pub struct OtherRun {
    pub game: String,
    pub category: String,
    pub started_at_ms: i64,
    pub final_time_ms: Option<i64>,
    pub outcome: String,
    /// The attempt number and how far the timer got: what a PRACTICE game's
    /// page is about, where most rows are resets. A marathon row has a
    /// final time and these add nothing to it.
    pub attempt_number: i64,
    pub last_timer_ms: Option<i64>,
    /// LiveSplit's own number for the attempt, read off that game's
    /// counter; None when it was not read.
    pub ls_attempt: Option<i64>,
    /// The session, so runs can be grouped by broadcast without exposing
    /// anything else about it.
    pub session: i64,
    /// What the session was tagged, which for a marathon is the event as
    /// its board titled itself ("Arcathlon #4").
    pub tag: Option<String>,
    pub day: String,
}

/// Every run of every game EXCEPT the configured one, oldest first.
///
/// The rest of this module is scoped to one (game, category) pair, which
/// is right for a page about one game. This is the other side of it: a
/// marathon day records ten games that have no page, and until now they
/// reached the site as nothing at all.
pub async fn other_runs(pool: &SqlitePool, game: &str, category: &str) -> Result<Vec<OtherRun>> {
    let rows = sqlx::query(
        "SELECT r.game, r.category, r.started_at_ms, r.final_time_ms, r.outcome, \
         r.attempt_number, r.last_timer_ms, r.ls_attempt, \
         r.session_id, s.tag, \
         date(r.started_at_ms/1000,'unixepoch','localtime') AS day \
         FROM runs r LEFT JOIN sessions s ON r.session_id = s.id \
         WHERE NOT (r.game = ? AND r.category = ?) \
         ORDER BY r.started_at_ms",
    )
    .bind(game)
    .bind(category)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| OtherRun {
            game: r.get("game"),
            category: r.get("category"),
            started_at_ms: r.get("started_at_ms"),
            final_time_ms: r.get("final_time_ms"),
            outcome: r.get("outcome"),
            attempt_number: r.get("attempt_number"),
            last_timer_ms: r.get("last_timer_ms"),
            ls_attempt: r.get("ls_attempt"),
            session: r.get::<Option<i64>, _>("session_id").unwrap_or(0),
            tag: r.get("tag"),
            day: r.get("day"),
        })
        .collect())
}

/// One (game, category) pair and what the database holds for it. Every
/// pair, not just the configured one: the page leads with the game this
/// deployment follows and lists the rest from here, and a marathon day
/// puts ten games in the database that have no page of their own.
#[derive(Debug, Clone, Serialize)]
pub struct GameSummary {
    pub game: String,
    pub category: String,
    pub best_ms: Option<i64>,
    pub finished: i64,
    pub attempts: i64,
    /// When it was first and last attempted. A game he ran once in a
    /// marathon in July and a game he is grinding this week are different
    /// things, and an attempt count alone does not say which is which.
    pub first_at_ms: Option<i64>,
    pub last_at_ms: Option<i64>,
}

pub async fn summaries(pool: &SqlitePool) -> Result<Vec<GameSummary>> {
    let rows = sqlx::query(
        "SELECT game, category, \
         MIN(CASE WHEN outcome = 'finished' THEN final_time_ms END) AS best_ms, \
         COALESCE(SUM(CASE WHEN outcome = 'finished' THEN 1 ELSE 0 END), 0) AS finished, \
         COUNT(*) AS attempts, \
         MIN(started_at_ms) AS first_at_ms, MAX(started_at_ms) AS last_at_ms \
         FROM runs GROUP BY game, category ORDER BY game, category",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| GameSummary {
            game: r.get("game"),
            category: r.get("category"),
            best_ms: r.get("best_ms"),
            finished: r.get("finished"),
            attempts: r.get("attempts"),
            first_at_ms: r.get("first_at_ms"),
            last_at_ms: r.get("last_at_ms"),
        })
        .collect())
}

// ---- the per-day feed (api.rs). Days are SQLite's local dates, the very
// expression `daily_stats` groups by, so the feed's files, the site's daily
// rows and import-vod.sh's day replacement all draw the same boundaries.

const LOCAL_DAY: &str = "date(started_at_ms / 1000, 'unixepoch', 'localtime')";

/// Every run of a game/category with the local day it started on, in
/// chronological order (started_at_ms, then id).
pub async fn runs_with_day(
    pool: &SqlitePool,
    game: &str,
    category: &str,
) -> Result<Vec<(String, RunRow)>> {
    let rows = sqlx::query(&format!(
        "SELECT *, {LOCAL_DAY} AS day FROM runs WHERE game = ? AND category = ? \
         ORDER BY started_at_ms, id"
    ))
    .bind(game)
    .bind(category)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| Ok((r.get("day"), RunRow::from_row(r)?)))
        .collect()
}

/// Every session's id with the local day it started on.
pub async fn session_days(pool: &SqlitePool) -> Result<Vec<(i64, String)>> {
    let rows = sqlx::query(&format!("SELECT id, {LOCAL_DAY} AS day FROM sessions"))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("id"), r.get("day")))
        .collect())
}

/// Today as SQLite sees it — the same clock and zone as the day grouping.
pub async fn local_today(pool: &SqlitePool) -> Result<String> {
    let day: String = sqlx::query_scalar("SELECT date('now', 'localtime')")
        .fetch_one(pool)
        .await?;
    Ok(day)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TransitionRow {
    pub at_ms: i64,
    pub from_phase: String,
    pub to_phase: String,
    pub game: String,
    pub category: String,
    pub detail: Option<String>,
}

/// The latest state-machine transition on record, if any.
pub async fn last_transition(pool: &SqlitePool) -> Result<Option<TransitionRow>> {
    let row = sqlx::query_as::<_, TransitionRow>(
        "SELECT at_ms, from_phase, to_phase, game, category, detail FROM transitions \
         ORDER BY at_ms DESC, id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Every category the database holds a run under, by spelling: what a
/// category line read off a pane is snapped to, so "Tradnional" files as
/// the "Traditional" it already holds rather than as a category of its own —
/// with how many runs each spelling has, since a misread that got in files
/// a row or two and the spelling in use files hundreds.
pub async fn known_categories(pool: &SqlitePool) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as::<_, (String, i64)>(
        "SELECT category, COUNT(*) FROM runs GROUP BY category ORDER BY COUNT(*) DESC, category",
    )
    .fetch_all(pool)
    .await?)
}

/// The games the database holds runs of besides the tracked one, each with
/// what speaks for the name: its runs, the broadcasts they span and how
/// many finished. What `known::Known::admit` decides on — a title vote
/// (`follow_title = "any"`) spells a game the way it was filed before only
/// when the name has earned it, so a damaged header filed once is not a
/// spelling every later one is measured against.
pub async fn game_evidence(
    pool: &SqlitePool,
    game: &str,
    category: &str,
) -> Result<Vec<crate::known::Evidence>> {
    Ok(sqlx::query_as::<_, (String, i64, i64, i64)>(
        "SELECT game, COUNT(*), COUNT(DISTINCT session_id), \
                COALESCE(SUM(outcome = 'finished'), 0) \
         FROM runs WHERE NOT (game = ? AND category = ?) GROUP BY game ORDER BY game",
    )
    .bind(game)
    .bind(category)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(name, runs, sessions, finished)| crate::known::Evidence {
        name,
        runs,
        sessions,
        finished,
    })
    .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let pool = open(path.to_str().unwrap()).await.unwrap();
        (dir, pool)
    }

    fn run(game: &'static str, attempt: i64, start: i64, final_ms: Option<i64>) -> NewRun<'static> {
        NewRun {
            game,
            category: "Any%",
            attempt_number: attempt,
            started_at_ms: start,
            ended_at_ms: start + 100_000,
            outcome: if final_ms.is_some() {
                OUTCOME_FINISHED
            } else {
                OUTCOME_RESET
            },
            reset_reason: if final_ms.is_some() {
                None
            } else {
                Some("zeroed")
            },
            final_time_ms: final_ms,
            last_timer_ms: final_ms.or(Some(42_000)),
            session_id: None,
            ls_attempt: None,
        }
    }

    /// What speaks for a name: its runs, the broadcasts they span and how
    /// many finished, the tracked game left out.
    #[tokio::test]
    async fn a_games_evidence_is_its_runs_broadcasts_and_finishes() {
        let (_dir, pool) = test_pool().await;
        let rows = [
            ("Kid Icarus", 1, Some(600_000)),
            ("Kid Icarus", 1, None),
            ("Kid Icarus", 2, None),
            ("Kus Icarus", 2, None),
            ("smb", 1, Some(295_000)),
        ];
        for (i, (game, session, final_ms)) in rows.into_iter().enumerate() {
            let mut r = run(game, i as i64 + 1, 1000 * i as i64, final_ms);
            r.session_id = Some(session);
            insert_run(&pool, r).await.unwrap();
        }
        let ev = game_evidence(&pool, "smb", "Any%").await.unwrap();
        let got: Vec<_> = ev
            .iter()
            .map(|e| (e.name.as_str(), e.runs, e.sessions, e.finished))
            .collect();
        assert_eq!(got, vec![("Kid Icarus", 3, 2, 1), ("Kus Icarus", 1, 1, 0)]);
    }

    /// A season starts over: the best since its first day is not the best
    /// of all time, and a season with no finish yet has none.
    #[tokio::test]
    async fn the_best_of_a_season_counts_only_its_own_runs() {
        let (_dir, pool) = test_pool().await;
        insert_run(&pool, run("smb", 1, 1000, Some(295_000)))
            .await
            .unwrap();
        insert_run(&pool, run("smb", 2, 5000, Some(305_000)))
            .await
            .unwrap();
        let since = |s| personal_best_since(&pool, "smb", "Any%", s);
        assert_eq!(
            since(0).await.unwrap().unwrap().final_time_ms,
            Some(295_000)
        );
        assert_eq!(
            since(4000).await.unwrap().unwrap().final_time_ms,
            Some(305_000)
        );
        assert!(since(6000).await.unwrap().is_none());
        assert!(season_reading_stands(None, None));
        assert!(!season_reading_stands(None, Some(4000)));
        assert!(!season_reading_stands(Some(3000), Some(4000)));
        assert!(season_reading_stands(Some(4500), Some(4000)));
    }

    #[tokio::test]
    async fn pb_and_attempt_numbers() {
        let (_dir, pool) = test_pool().await;
        assert_eq!(next_attempt_number(&pool, "smb", "Any%").await.unwrap(), 1);
        insert_run(&pool, run("smb", 1, 1000, Some(300_000)))
            .await
            .unwrap();
        insert_run(&pool, run("smb", 2, 2000, None)).await.unwrap();
        insert_run(&pool, run("smb", 3, 3000, Some(295_000)))
            .await
            .unwrap();
        assert_eq!(next_attempt_number(&pool, "smb", "Any%").await.unwrap(), 4);
        let pb = personal_best(&pool, "smb", "Any%").await.unwrap().unwrap();
        assert_eq!(pb.final_time_ms, Some(295_000));
        assert_eq!(pb.attempt_number, 3);
        assert!(personal_best(&pool, "other", "Any%")
            .await
            .unwrap()
            .is_none());
    }

    /// `summaries` is what the page's other-games list is built from, so
    /// it has to cover every game the database holds rather than the one
    /// the deployment follows, and it has to say when each was played: a
    /// game run once in a marathon in July and a game being ground this
    /// week are different things, and an attempt count cannot tell them
    /// apart.
    #[tokio::test]
    async fn summaries_cover_every_game_and_say_when_it_was_played() {
        let (_dir, pool) = test_pool().await;
        for r in [
            run("smb", 1, 1_000, Some(300_000)),
            run("smb", 2, 9_000, None),
            run("smb", 3, 5_000, Some(295_000)),
            run("astyanax", 1, 7_000, Some(1_308_000)),
        ] {
            insert_run(&pool, r).await.unwrap();
        }
        let s = summaries(&pool).await.unwrap();
        assert_eq!(s.len(), 2, "one row per game, whatever is configured");

        let smb = s.iter().find(|x| x.game == "smb").unwrap();
        assert_eq!(smb.attempts, 3);
        assert_eq!(smb.finished, 2);
        assert_eq!(smb.best_ms, Some(295_000));
        // The span covers every run, finished or not: the reset at 9000 is
        // the last time he played it, and a list ordered by recency that
        // ignored resets would put a day of failed attempts before a day
        // he never opened the game.
        assert_eq!(smb.first_at_ms, Some(1_000));
        assert_eq!(smb.last_at_ms, Some(9_000));

        let one = s.iter().find(|x| x.game == "astyanax").unwrap();
        assert_eq!((one.attempts, one.finished), (1, 1));
        assert_eq!(one.first_at_ms, one.last_at_ms, "played once, one moment");
    }

    #[tokio::test]
    async fn today_stats_filters_by_day_start() {
        let (_dir, pool) = test_pool().await;
        insert_run(&pool, run("smb", 1, 500, Some(310_000)))
            .await
            .unwrap(); // "yesterday"
        insert_run(&pool, run("smb", 2, 5000, None)).await.unwrap();
        insert_run(&pool, run("smb", 3, 6000, Some(290_000)))
            .await
            .unwrap();
        let t = today_stats(&pool, "smb", "Any%", 1000).await.unwrap();
        assert_eq!(t.attempts, 2);
        assert_eq!(t.finished, 1);
        assert_eq!(t.resets, 1);
        assert_eq!(t.best_ms, Some(290_000));
        let empty = today_stats(&pool, "smb", "Any%", 99_999).await.unwrap();
        assert_eq!(empty.attempts, 0);
        assert_eq!(empty.best_ms, None);
    }

    #[tokio::test]
    async fn correct_and_void_last_run() {
        let (_dir, pool) = test_pool().await;
        assert!(correct_last_run(&pool, "smb", "Any%", 1)
            .await
            .unwrap()
            .is_none());
        insert_run(&pool, run("smb", 1, 1000, None)).await.unwrap();
        let fixed = correct_last_run(&pool, "smb", "Any%", 123_400)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fixed.final_time_ms, Some(123_400));
        assert_eq!(fixed.outcome, OUTCOME_FINISHED);
        assert_eq!(fixed.reset_reason, None);

        let gone = void_last_run(&pool, "smb", "Any%").await.unwrap().unwrap();
        assert_eq!(gone.id, fixed.id);
        assert!(last_run(&pool, "smb", "Any%").await.unwrap().is_none());
    }

    /// The last run is the one that started last within the tracked
    /// game/category, not the highest id: a backfill import writes older
    /// days after newer ones, and another game's run is not ours.
    /// The previous run-through's time is the latest finished run of the
    /// game that started before the one in hand.
    #[tokio::test]
    async fn the_previous_time_is_the_last_finished_before() {
        let (_dir, pool) = test_pool().await;
        insert_run(&pool, run("smb", 3, 1_000_000, Some(300_000)))
            .await
            .unwrap();
        insert_run(&pool, run("smb", 5, 2_000_000, None))
            .await
            .unwrap();
        insert_run(&pool, run("smb", 7, 5_000_000, Some(290_000)))
            .await
            .unwrap();
        assert_eq!(
            previous_time(&pool, "smb", "Any%", 4_000_000)
                .await
                .unwrap(),
            Some((300_000, 1_000_000))
        );
        assert_eq!(
            previous_time(&pool, "smb", "Any%", 6_000_000)
                .await
                .unwrap(),
            Some((290_000, 5_000_000))
        );
        assert_eq!(
            previous_time(&pool, "smb", "Any%", 500_000).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn last_run_is_the_latest_started_of_the_game() {
        let (_dir, pool) = test_pool().await;
        assert!(last_run(&pool, "smb", "Any%").await.unwrap().is_none());
        // Live: attempt 7 finished just now.
        let live = insert_run(&pool, run("smb", 7, 5_000_000, Some(300_000)))
            .await
            .unwrap();
        // Then an import lands a run from days ago (higher id, older start)
        // and another game's run starts even later.
        let imported = insert_run(&pool, run("smb", 3, 1_000_000, None))
            .await
            .unwrap();
        insert_run(&pool, run("zelda", 1, 9_000_000, None))
            .await
            .unwrap();
        assert!(imported > live);

        let last = last_run(&pool, "smb", "Any%").await.unwrap().unwrap();
        assert_eq!(last.id, live);
        assert_eq!(last.attempt_number, 7);

        // !correct and !void act on that same run, leaving the import alone.
        let fixed = correct_last_run(&pool, "smb", "Any%", 299_000)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fixed.id, live);
        assert_eq!(fixed.final_time_ms, Some(299_000));
        let gone = void_last_run(&pool, "smb", "Any%").await.unwrap().unwrap();
        assert_eq!(gone.id, live);
        let remaining = last_run(&pool, "smb", "Any%").await.unwrap().unwrap();
        assert_eq!(remaining.id, imported);
        assert_eq!(remaining.outcome, OUTCOME_RESET);
        // The other game's run was never a candidate.
        let z = last_run(&pool, "zelda", "Any%").await.unwrap().unwrap();
        assert_eq!(z.attempt_number, 1);
    }

    #[test]
    fn run_no_prefers_the_runners_counter() {
        assert_eq!(run_no(Some(96_677), 2056), "run 96677");
        assert_eq!(run_no(None, 2056), "tracked #2056");
        let mut r = RunRow {
            id: 1,
            game: "smb".into(),
            category: "Any%".into(),
            attempt_number: 2056,
            started_at_ms: 0,
            ended_at_ms: 0,
            outcome: OUTCOME_FINISHED.into(),
            reset_reason: None,
            final_time_ms: Some(1),
            last_timer_ms: Some(1),
            session_id: None,
            ls_attempt: Some(96_677),
        };
        assert_eq!(r.run_no(), "run 96677");
        r.ls_attempt = None;
        assert_eq!(r.run_no(), "tracked #2056");
    }

    #[tokio::test]
    async fn session_lifecycle_and_summary() {
        let (_dir, pool) = test_pool().await;
        let sid = open_session(&pool, 1000, "hls", "somechannel", None, None)
            .await
            .unwrap();
        let mut r = run("smb", 1, 2000, Some(300_000));
        r.session_id = Some(sid);
        insert_run(&pool, r).await.unwrap();
        insert_run(&pool, run("smb", 2, 3000, None)).await.unwrap(); // no session

        // Another game finished in the same broadcast, in less time: a
        // marathon day records one run per game of the event against the
        // live session. It is not this game's attempt and not its best.
        let mut other = run("king kong 2", 1, 4000, Some(264_000));
        other.session_id = Some(sid);
        insert_run(&pool, other).await.unwrap();
        close_session(&pool, sid, 10_000).await.unwrap();

        let s = recent_sessions(&pool, "smb", "Any%", 5).await.unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].id, sid);
        assert_eq!(s[0].ended_at_ms, Some(10_000));
        assert_eq!(s[0].attempts, 1);
        assert_eq!(s[0].finished, 1);
        assert_eq!(s[0].best_ms, Some(300_000));
        assert_eq!(s[0].label, "somechannel");
        // The other game's session, counted as its own.
        let s = recent_sessions(&pool, "king kong 2", "Any%", 5)
            .await
            .unwrap();
        assert_eq!(s[0].attempts, 1);
        assert_eq!(s[0].best_ms, Some(264_000));
    }

    #[tokio::test]
    async fn settings_roundtrip() {
        let (_dir, pool) = test_pool().await;
        assert_eq!(get_setting(&pool, "game").await.unwrap(), None);
        set_setting(&pool, "game", "SMB1").await.unwrap();
        set_setting(&pool, "game", "SMB3").await.unwrap();
        assert_eq!(
            get_setting(&pool, "game").await.unwrap().as_deref(),
            Some("SMB3")
        );
    }

    #[tokio::test]
    async fn summaries_group_by_game() {
        let (_dir, pool) = test_pool().await;
        insert_run(&pool, run("smb", 1, 1000, Some(300_000)))
            .await
            .unwrap();
        insert_run(&pool, run("smb", 2, 2000, None)).await.unwrap();
        insert_run(&pool, run("zelda", 1, 3000, None))
            .await
            .unwrap();
        let s = summaries(&pool).await.unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].game, "smb");
        assert_eq!(s[0].attempts, 2);
        assert_eq!(s[0].best_ms, Some(300_000));
        assert_eq!(s[1].game, "zelda");
        assert_eq!(s[1].best_ms, None);
    }

    /// The live panel names the board from the newest reading the tracker
    /// managed to PLACE, not from the newest reading.
    ///
    /// A marathon board in force leads the panel: the race he is running,
    /// how many of its rows are recorded this session, and the cumulative
    /// the last of them ended at. "ended" closes it; a board replaced under
    /// it (the tracker rebuilt) does not.
    #[tokio::test]
    async fn the_live_panel_leads_with_a_marathon_in_force() {
        let (_dir, pool) = test_pool().await;
        let sid = open_session(&pool, 1000, "hls", "arcus", None, None)
            .await
            .unwrap();
        let mut h = SessionHealth::default();
        h.event_named(10, "title", "Practice Run".to_string(), "Practice Run");
        h.event(20, "marathon", "Big 20 #23 run started".to_string());
        update_session_health(&pool, sid, &h).await.unwrap();
        for (game, seg, cum) in [
            ("Die Hard", 142_000, 142_000),
            ("Pac-Mania", 446_000, 618_000),
        ] {
            insert_run(
                &pool,
                NewRun {
                    game,
                    category: "Big 20 #23 run",
                    attempt_number: 1,
                    started_at_ms: 2_000,
                    ended_at_ms: 2_000 + cum,
                    outcome: OUTCOME_FINISHED,
                    reset_reason: None,
                    final_time_ms: Some(seg),
                    last_timer_ms: Some(cum),
                    session_id: Some(sid),
                    ls_attempt: None,
                },
            )
            .await
            .unwrap();
        }
        // The bot restarted mid-run: a new session over the same broadcast,
        // the marathon taken up again, the earlier rows in the old session.
        set_session_vod(&pool, sid, "2876668056", 1_000)
            .await
            .unwrap();
        close_session(&pool, sid, 3_000).await.unwrap();
        let sid2 = open_session(&pool, 4_000, "hls", "arcus", None, None)
            .await
            .unwrap();
        set_session_vod(&pool, sid2, "2876668056", 1_000)
            .await
            .unwrap();
        let mut h = SessionHealth::default();
        h.event(20, "marathon", "Big 20 #23 run started".to_string());
        // Every completion is a marathon event too, and must not read as
        // the state: the newest state line is "started".
        h.event(25, "marathon", "Hydlide 18:32.0".to_string());
        update_session_health(&pool, sid2, &h).await.unwrap();
        let now = now_playing(&pool).await.unwrap();
        let m = now.marathon.expect("a marathon in force");
        assert_eq!(m.category, "Big 20 #23 run");
        assert_eq!(
            m.games, 2,
            "the earlier session's rows count: one broadcast"
        );
        assert_eq!(m.reached_ms, Some(618_000));
        assert_eq!(m.since_ms, 20);

        h.event(30, "marathon", "Big 20 #23 run board replaced".to_string());
        update_session_health(&pool, sid2, &h).await.unwrap();
        assert!(
            now_playing(&pool).await.unwrap().marathon.is_some(),
            "rebuilt, still on"
        );

        h.event(40, "marathon", "Big 20 #23 run ended".to_string());
        update_session_health(&pool, sid2, &h).await.unwrap();
        assert!(now_playing(&pool).await.unwrap().marathon.is_none());

        // A tracker carried on with after a drop: the new session's only
        // state line says "resumed", and the event is in force.
        let mut h = SessionHealth::default();
        h.event(50, "marathon", "Big 20 #23 run resumed".to_string());
        update_session_health(&pool, sid2, &h).await.unwrap();
        let m = now_playing(&pool)
            .await
            .unwrap()
            .marathon
            .expect("resumed, in force");
        assert_eq!(m.category, "Big 20 #23 run");
    }

    /// These are the eight readings session #194 actually recorded of one
    /// Steel Legion board inside a minute. The roster folds some and not
    /// others, and which one lands last is a coin flip — it came up "Stee!
    /// Leg:on" on the public page while the tracker was recording runs
    /// under Steel Legion the whole time.
    #[tokio::test]
    async fn the_live_panel_names_a_board_from_its_best_reading() {
        let (_dir, pool) = test_pool().await;
        let sid = open_session(&pool, 1000, "hls", "arcus", None, None)
            .await
            .unwrap();
        let mut h = SessionHealth::default();
        for (t, raw, canonical) in [
            (10, "Steel Leg:on", Some("Steel Legion")),
            (20, "Stee! Leg:on", None),
            (30, "Steel Le", Some("Steel Legion")),
            (40, "Any% All osses", None),
            (50, "Stee! Leg:on", None),
        ] {
            match canonical {
                Some(c) => h.event_named(t, "title", raw.to_string(), c),
                None => h.event(t, "title", raw.to_string()),
            }
        }
        update_session_health(&pool, sid, &h).await.unwrap();

        let now = now_playing(&pool).await.unwrap();
        assert_eq!(now.game.as_deref(), Some("Steel Legion"));
        assert_eq!(now.at_ms, Some(50), "seen just now, named from earlier");
        assert!(now.live, "an open hls session is a live broadcast");

        // One reading of a new board is enough to replace it: the walk back
        // stops at the first name it finds.
        h.event_named(60, "title", "Excitebi<e".to_string(), "Excitebike");
        h.event(70, "title", "Excitebi<e".to_string());
        update_session_health(&pool, sid, &h).await.unwrap();
        let now = now_playing(&pool).await.unwrap();
        assert_eq!(now.game.as_deref(), Some("Excitebike"));
        assert_eq!(now.at_ms, Some(70));

        // A board nothing ever placed keeps its raw reading rather than
        // inventing one — an honest damaged name beats a confident wrong.
        let (_dir2, pool2) = test_pool().await;
        let sid2 = open_session(&pool2, 1000, "hls", "arcus", None, None)
            .await
            .unwrap();
        let mut h2 = SessionHealth::default();
        h2.event(10, "title", "Some Homebrew".to_string());
        update_session_health(&pool2, sid2, &h2).await.unwrap();
        assert_eq!(
            now_playing(&pool2).await.unwrap().game.as_deref(),
            Some("Some Homebrew")
        );
    }

    /// A misread number is cleared for the game it was read for, not for
    /// another game whose counter happens to stand at the same value; the
    /// seed of a game's tracker is that game's own highest number.
    #[tokio::test]
    async fn a_run_number_is_cleared_and_seeded_per_game() {
        let (_dir, pool) = test_pool().await;
        let sid = open_session(&pool, 1000, "hls", "somechannel", None, None)
            .await
            .unwrap();
        for (game, no) in [("Moon Crystal", 51), ("Jaws", 51), ("Moon Crystal", 50)] {
            let mut r = run(game, 1, 2000, None);
            r.session_id = Some(sid);
            r.ls_attempt = Some(no);
            insert_run(&pool, r).await.unwrap();
        }
        assert_eq!(
            max_ls_attempt(&pool, "Moon Crystal", "Any%").await.unwrap(),
            Some(51)
        );
        assert_eq!(
            max_ls_attempt(&pool, "Excitebike", "Any%").await.unwrap(),
            None
        );
        let n = clear_ls_attempt(&pool, sid, "Moon Crystal", "Any%", 51)
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            max_ls_attempt(&pool, "Moon Crystal", "Any%").await.unwrap(),
            Some(50)
        );
        assert_eq!(
            max_ls_attempt(&pool, "Jaws", "Any%").await.unwrap(),
            Some(51)
        );
    }
}
