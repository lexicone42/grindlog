//! Marathon boards: ten different games back to back, tracked by what the
//! board says is finished rather than by the timer.
//!
//! The streamer runs two kinds of day. On a Ninja Gaiden day the pane times
//! one game, the timer resets, and every attempt is a run — the state machine
//! in `state.rs` reads that. On an "Arcathlon" day he plays ten NES games in
//! a row, one LiveSplit split row per game, and the pane's big timer is the
//! marathon TOTAL: it pauses between games, never resets, and finishing a
//! game is not a thing that happens to it. Driving the run state machine from
//! it would record one four-hour run, or ten runs whose times are totals.
//!
//! So this module tracks the ROWS. A marathon has no resets — he plays each
//! game to the end — so every row completes exactly once, and when it does
//! the board itself prints the authoritative segment and cumulative time.
//! One completed row is one finished run of that game, filed under the game's
//! canonical name — the roster's spelling of it, where a roster is configured
//! ([`crate::roster`]) — so his Astyanax times accumulate across events in the
//! same `runs.game` every stats, report and chat query already groups by, and
//! a pass that read the row "nax" does not start a second history.
//!
//! What makes it harder than "a row gained a time":
//!
//! - **A numbered event prints comparison times from the first frame.**
//!   "Arcathlon #6" lists its ten games alphabetically with the times to
//!   beat, so a cumulative on the board does not mean the game is done. What
//!   means it is done is that the cumulative CHANGED from the one the row
//!   showed when the board came into view — by five seconds on one measured
//!   case (Jurassic Park, comparison 1:27:37, result 1:27:42), so the
//!   comparison is exact, never within a tolerance.
//! - **A randomized event reveals each game as it is drawn**, "???" in the
//!   slots still to come and "-" in their time columns. There the baseline is
//!   the absence of a time, and a "???" row gaining a name is a game drawn.
//! - **OCR damages one row per pass or so.** A cumulative is taken only once
//!   two passes a good minute apart agree on it. The board is static text,
//!   and static text misread once is misread the same way again ten seconds
//!   later off nearly the same pixels — a completed 23:19 read "23:10" on two
//!   consecutive ten-second passes of one broadcast — so agreement has to be
//!   spread out to be worth anything. And because a completion is permanent,
//!   a row that goes back to the value it had never had a completion at all.
//! - **A row that goes unread shifts every row below it** onto somebody
//!   else's game, and the names are what catch that. Rows are placed by
//!   position and the names have to bear the placing out; a pass with fewer
//!   rows than the board has is NOT automatically a shift, because the pane's
//!   bottom edge picks up the line of text under it now and then and leaves
//!   the board one row longer than it really is.
//! - **A row's name is read several ways**, and the pane's edge puts a stray
//!   letter in front of it more often than not, so the spellings are grouped
//!   before they are counted and the run is filed under the one they agree
//!   on — and then under the roster's name for that game, because the
//!   spelling a row agrees on is a reading too, and "nax" and "Astyanax" are
//!   one game's history or the site shows two.
//! - **A completed row keeps its time for the rest of the event**, so a
//!   completion has to be recorded once and only once. Every slot is recorded
//!   at most once here, and `seed` re-arms that across a restart from what is
//!   already in the database.
//! - **The marathon total is a reading too.** It is what tells a result from
//!   a comparison time — the two are the same number at the moment a game
//!   ends — but the big timer goes illegible like anything else on screen, and
//!   tesseract does not stop answering when it does: it parses the wreckage
//!   into numbers, minutes or hours from the truth and different every frame.
//!   Three broadcasts recorded four games of ten that way. So a completion
//!   needs the total OR the board's own arithmetic — this row's cumulative
//!   less the row above's, against this row's segment column — and where the
//!   tracker has watched the row above finish, the board is the better
//!   witness: it is static text, cumulative, and it keeps a finished row's
//!   time for the rest of the event.
//!
//! Nothing in this module talks to the database or the clock: `observe` takes
//! a board and returns the completions to record, which is what makes it
//! testable against boards copied out of a real broadcast.

use std::collections::HashMap;
use std::sync::Arc;

use crate::board::{game_matches, Board, BoardRow};
use crate::config::{Config, GameAlias, GameMode};
use crate::roster::Rosters;
use crate::signature::{BoardSignature, Labels, Shape};
use crate::timeparse::{parse_time, time_shaped};
use tracing::{debug, info, warn};

/// Passes that must agree before a cumulative time is believed. The board is
/// static text re-read once a minute, so a real value repeats and a digit
/// slip does not.
pub const AGREE: u32 = 2;

/// How far apart those readings must lie. The pane pass runs every ten
/// seconds until the board's geometry settles and every minute afterwards,
/// and static text misread once is misread the same way again ten seconds
/// later off nearly the same pixels — measured: a completed row's 23:19 read
/// "23:10" on two consecutive ten-second passes and on no other pass of the
/// broadcast. A minute apart the frame is a different frame.
pub const AGREE_SPREAD_MS: i64 = 45_000;

/// How far a row's own segment column may sit from the difference between
/// its cumulative and the previous game's before the reading is held back
/// for another pass. The board prints whole seconds.
const SEGMENT_SLACK_MS: i64 = 1000;
/// The slack for REFUSING a candidate by its segment column: a transition row recorded from its own
/// display is rounded on its own, so the row under it can read two seconds
/// off the arithmetic and still be right (Steel Legion 14:44 at 1:42:00
/// under a transition at 1:27:18: 882 wanted, 884 read). Vouching for a
/// completion keeps the tighter slack.
const DENY_SLACK_MS: i64 = 2500;
/// The slack for a segment checked against a DERIVED cumulative (see
/// `backfill`): the derived value is one displayed time less another, and
/// LiveSplit rounds each of them, so the difference can be out by a second
/// on top of the second the segment column itself is allowed.
const DERIVED_SLACK_MS: i64 = 2000;
const HOUR_MS: i64 = 3_600_000;

/// Are these the same time, one of them read without its hour digit? The
/// cumulative column loses the hour on some passes at 480p ("12:28" for
/// 1:12:28), and a value under an hour whose minutes and seconds are the
/// other's is that other value, not a different one.
fn same_time(a: i64, b: i64) -> bool {
    a == b || (a.min(b) < HOUR_MS && a.max(b) % HOUR_MS == a.min(b))
}

/// How many times a row's segment is asked for ([`Marathon::segment_for`],
/// once per candidate a pass still holds, so usually once a pass) before
/// the difference is recorded instead of the column, and said so.
const SEGMENT_PATIENCE: u32 = 4;

/// How long after the runner's row has moved below a row that arrived with
/// its comparison the row's own cumulative column is left to settle before
/// the row under it is asked instead (`backfill`). Harvest files the column's
/// own reading; the arithmetic is a second out half the time.
const BACKFILL_PATIENCE_MS: i64 = SEGMENT_PATIENCE as i64 * 60_000;

/// How far a completion's cumulative may exceed the marathon total that was
/// last read. At the moment a game ends the two are the same value; a
/// comparison time still to be run is minutes ahead of the total, which is
/// what this rejects.
const AHEAD_OF_TOTAL_MS: i64 = 60_000;

/// Passes in a row a total must read behind what a tracker in force filed
/// before it is a new run of the event (`Marathon::new_run_under`).
const NEW_RUN_PASSES: usize = 3;

/// The least time those passes must span.
const NEW_RUN_SPAN_MS: i64 = 120_000;

/// How closely two totals a pass apart must keep time with the wall clock to
/// be one running timer. The total handed over is the last reading, up to
/// thirty seconds before its pass, so not tighter than that.
const KEEPS_TIME_MS: i64 = 40_000;

/// How far ahead of the total a row's FIRST reading may stand and still be
/// taken for a finish rather than a comparison (`vote`, the empty-baseline
/// shortcut). A finish is never ahead of the clock by more than the pass
/// that read it; a comparison the runner is about to reach is ahead of it
/// by exactly the time he has left (Die Hard's 2:06 with the total at 1:14
/// on 2026-10-01, filed as a finish and the previous run's time).
const FIRST_READING_AHEAD_MS: i64 = 5_000;

/// How near zero the clock this session follows must have begun for the
/// session to have watched the event from its start (`Marathon::watched_from`).
/// The total stands at 0:00 before the first game and is read within seconds
/// of starting; a session that comes to an event part-way begins at whatever
/// the total stands at, minutes or hours in.
const WATCHED_FROM_START_MS: i64 = 60_000;

/// How far behind the marathon total a cumulative may be and still be a game
/// that has only just finished. Three minutes: the board is read once a
/// minute, and the total is frozen through the pause between games anyway.
const JUST_NOW_MS: i64 = 180_000;

/// How long the total stands still, away from zero, before the run is taken
/// to have ended: two pane passes, and more than any stall of the reader.
const STOPPED_TOTAL_MS: i64 = 30_000;

/// Passes a settled, coherent cumulative can go with nothing vouching for it
/// before the log says so.
const UNVOUCHED_PASSES: u32 = 5;

/// Passes a row must come back without cells, beside rows that have theirs,
/// to count as a split he skipped.
const SKIPPED_PASSES: u32 = 3;

/// How far past the total as last read a finish filed at the broadcast's
/// end may land: the pass that read the finished row read the total a few
/// seconds before or after it.
const CLOSE_AHEAD_MS: i64 = 10_000;

/// How far the segment a row shows on the board's last pass may sit from
/// the difference between its cumulative and the row above's and still be
/// the finish that pass shows (`Marathon::last_pass_finish`). The board
/// prints whole seconds, each cell rounded on its own.
pub const LAST_PASS_SLACK_MS: i64 = SEGMENT_SLACK_MS;

/// Rows this tracker filed that must show their comparisons again, on one
/// pass, for the pass to be the board reset (`Marathon::board_reset`).
const RESET_ROWS: usize = 2;

/// A game the board says is finished, ready to be recorded as a run.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    /// Which row of the board (0-based, top down).
    pub slot: usize,
    /// The name the run is filed under: the roster's spelling of this game
    /// where the roster knows it, and the row's own name where it does not.
    pub game: String,
    /// The row's name as the board was read, when that is not what the run is
    /// filed under. What the roster did to the reading, for the log.
    pub as_read: Option<String>,
    /// No roster name fits this row, so the run is filed under the reading.
    /// Counted in the session's health events: a roster that has gone stale
    /// must be visible, not silent.
    pub unmatched: bool,
    /// The event: the `[[games]]` entry's name.
    pub category: String,
    /// The row's segment time — this game's run.
    pub segment_ms: i64,
    /// The row's cumulative time: the marathon total when it ended, and the
    /// completion's identity for reconciling against the database.
    pub cumulative_ms: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    /// Set when the segment column never agreed with the difference between
    /// this row's cumulative and the previous game's, and the difference was
    /// recorded instead.
    pub segment_derived: bool,
    /// Set when the row was filed from the row under it: its own cumulative
    /// column never settled, and the row below, recorded with a settled
    /// segment, said what this one ended at (see `Marathon::backfill`).
    pub backfilled: bool,
}

/// What the board showed for one row on one pass.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cells {
    segment_ms: Option<i64>,
    cumulative_ms: Option<i64>,
    /// The row's time columns were READ and hold no time: LiveSplit's "-",
    /// or a slot still printing "???". A row that came back with no cells at
    /// all is not this — it is a row nothing was read off.
    blank: bool,
}

/// A map as a list of pairs, for the checkpoint: JSON keys are strings, and
/// a vote is keyed by a reading that may be absent or a pair of times.
mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashMap;
    use std::hash::Hash;

    pub fn serialize<K, V, S>(m: &HashMap<K, V>, s: S) -> Result<S::Ok, S::Error>
    where
        K: Serialize + Ord,
        V: Serialize,
        S: Serializer,
    {
        let mut v: Vec<(&K, &V)> = m.iter().collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        s.collect_seq(v)
    }

    pub fn deserialize<'de, K, V, D>(d: D) -> Result<HashMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}

/// The cumulative a row showed when the board came into view.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
enum Baseline {
    /// Not settled yet; no completion can be read off this row.
    #[default]
    Unknown,
    /// The row had no time of its own: a randomized event's undrawn or
    /// unfinished game.
    Empty,
    /// A numbered event's comparison time.
    Was(i64),
}

/// How often a value was read off a row, and over what stretch of the
/// broadcast.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
struct Vote {
    count: u32,
    first_ms: i64,
    last_ms: i64,
}

impl Vote {
    fn spread_ms(&self) -> i64 {
        self.last_ms - self.first_ms
    }
}

/// Has the board said this often enough, and over long enough, to be
/// believed? [`AGREE`] readings [`AGREE_SPREAD_MS`] apart, which is the one
/// standard every reading off this board is held to: the cumulative that
/// makes a completion, the baseline it has to differ from, and the segment
/// column that checks it.
fn settled(v: &Vote) -> bool {
    v.count >= AGREE && v.spread_ms() >= AGREE_SPREAD_MS
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct Slot {
    /// Every spelling of the row's name that was legible, by how often it was
    /// read. The board prints one name and tesseract makes several of it.
    names: HashMap<String, u32>,
    baseline: Baseline,
    /// Votes for what the baseline is, until one of them is believed.
    /// `None` stands for "no time in the row's columns".
    ///
    /// Held to exactly what a cumulative is held to — [`AGREE`] readings at
    /// least [`AGREE_SPREAD_MS`] apart — because the two decisions are the
    /// same decision. A baseline is the value the row showed before anything
    /// happened to it, and a wrong one turns the row's REAL value into a
    /// change: on two broadcasts the last row's cumulative read on a handful
    /// of passes, the baseline settled on a misreading of it off two passes
    /// ten seconds apart, and the comparison time the row had shown all
    /// along was then recorded as a finished game the runner never played.
    #[serde(with = "pairs")]
    baseline_votes: HashMap<Option<i64>, Vote>,
    /// Readings of a cumulative that differs from the baseline: a completion
    /// in the making.
    #[serde(with = "pairs")]
    cumulative_votes: HashMap<i64, Vote>,
    /// Votes for the segment column, per cumulative it was read beside.
    #[serde(with = "pairs")]
    segment_votes: HashMap<(i64, i64), Vote>,
    /// Times the segment was asked for with a confirmed cumulative whose
    /// segment column will not agree with the previous game's: calls of
    /// `segment_for` on the row, which is not quite passes.
    segment_waits: u32,
    /// The cumulative this row was recorded with, once it has been.
    recorded: Option<i64>,
    /// When the recorded row ended, as near as the tracker knows: the pass
    /// that recorded it, or, for a row filed from below, the row below's end
    /// less the row below's segment. None on a recorded row means no end
    /// was known for it: a row found already in the database, or one filed
    /// without a pass to date it by. Read in two places: the backfill of a
    /// row's `ended_at_ms`, and `chained`, where it is one of two tests that
    /// say the same thing (a recorded row implies a tracker with something
    /// in `known`, which is what `taken_up_again` answers).
    recorded_at_ms: Option<i64>,
    /// Refused under the game's floor on some pass; counted once.
    implausible: bool,
    /// Passes on which a settled, coherent cumulative had nothing to vouch
    /// for it.
    unvouched: u32,
    /// Passes this slot's row has been on the board, legible or not.
    seen: u32,
    /// The delta cell as it last read, when the row had one: the row being
    /// run has a delta that moves from pass to pass, a finished row one that
    /// stands.
    last_delta: Option<String>,
    /// The segment column beside the baseline when it settled. A finish at
    /// the comparison's own cumulative to the second (Pac-Mania 5:50 at 8:22
    /// against 5:28 at 8:22, twenty-two seconds gained and lost) shows as a
    /// change in this column alone.
    baseline_segment_ms: Option<i64>,
    /// The segment column on the last pass this row gave no vote for being
    /// the row being run. The pass a game finishes on reads its final delta
    /// beside its times, which is a delta that moved; when the broadcast
    /// ends on that pass, this is the finish the close has to go on.
    held_segment_ms: Option<i64>,
    /// Passes in a row this slot's row came back with no cells while other
    /// rows had theirs: a split he skipped prints "-" for its times, which
    /// the reader returns as nothing. Such a row anchors no arithmetic; the
    /// row under it is measured from the row above it.
    blank_passes: u32,
    /// When the runner's row first moved below this one.
    passed_ms: Option<i64>,
    /// The row carried its time when this tracker first read it, and was
    /// taken for finished on the session's watch (`Marathon::watched_from`)
    /// rather than for a baseline.
    #[serde(default)]
    on_watch: bool,
    /// The last pass this row's cumulative column read at all, and the
    /// total as that pass had it: what `last_pass_finish` holds a single
    /// reading to. The total of a later pass will not do — by the close the
    /// timer may be another game's.
    #[serde(default)]
    last_cum_ms: Option<i64>,
    #[serde(default)]
    last_cum_total_ms: Option<i64>,
}

impl Slot {
    /// The name to file this row's run under.
    ///
    /// The spellings are grouped before they are counted. The pane's left
    /// border and the highlight bar's edge come through as a letter or two in
    /// front of the name, and they do it often: on one broadcast "a Batman:
    /// ROTJ" outnumbered "Batman: ROTJ" 62 readings to 49, with "s", "e",
    /// "es", "4" and "sa" in front of the rest. So a spelling that is another
    /// with a token or two ahead of it is the same name, and its readings
    /// count towards the shorter one — which "SMB3 (Warpless)" and
    /// "(Warpless)" are not, four characters apart being a lost word rather
    /// than a smudge.
    ///
    /// Then the most read wins; on a tie the longer spelling, so a truncated
    /// reading never beats the whole name, and then alphabetically so the
    /// choice does not depend on the order of a hash map.
    fn name(&self) -> Option<&str> {
        let mut tally: Vec<(&str, u32)> = Vec::new();
        for (spelling, count) in &self.names {
            let core = self
                .names
                .keys()
                .filter(|m| {
                    spelling.ends_with(m.as_str())
                        && spelling.chars().count() > m.chars().count()
                        && spelling.chars().count() - m.chars().count() <= 3
                })
                .min_by_key(|m| m.chars().count())
                .map_or(spelling.as_str(), String::as_str);
            match tally.iter_mut().find(|(t, _)| *t == core) {
                Some((_, votes)) => *votes += count,
                None => tally.push((core, *count)),
            }
        }
        tally
            .into_iter()
            .max_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.0.chars().count().cmp(&b.0.chars().count()))
                    .then_with(|| b.0.cmp(a.0))
            })
            .map(|(n, _)| n)
    }

    /// The cumulative this row ended at, if this tracker watched it end.
    /// Used only to derive the next row's segment, so it is deliberately not
    /// a baseline value: on a numbered board a baseline is a comparison time,
    /// and on a randomized one it is a game that finished before the bot
    /// looked, which is a time but not one this row was seen to reach.
    fn settled_cumulative(&self) -> Option<i64> {
        self.recorded
    }

    /// What the row showed when the tracker first looked, once that settled
    /// as a time: on an ordered board, a finished row's cumulative.
    fn baseline_value(&self) -> Option<i64> {
        match self.baseline {
            Baseline::Was(b) => Some(b),
            _ => None,
        }
    }

    /// Is this candidate the row's baseline with one digit read wrong? Two
    /// times printed the way the board prints them (h:mm:ss, m:ss), the
    /// same length, differing in exactly one character: "4:04:57" beside
    /// "5:04:57". A real completion differs from a comparison in several.
    fn one_digit_from_baseline(&self, cum: i64) -> bool {
        // The comparison the row showed, whether or not it settled as the
        // baseline: a row chained under a watched row is `Empty` by rule
        // and keeps its comparison only in the votes.
        let Some(b) = self.baseline_value().or_else(|| {
            self.baseline_votes
                .iter()
                .filter_map(|(k, v)| k.map(|b| (v.count, b)))
                .max()
                .map(|(_, b)| b)
        }) else {
            return false;
        };
        let (x, y) = (
            crate::timeparse::format_ms_seconds(b),
            crate::timeparse::format_ms_seconds(cum),
        );
        x.len() == y.len() && x.chars().zip(y.chars()).filter(|(p, q)| p != q).count() == 1
    }

    /// The row's segment column as most often read, whatever cumulative it
    /// was read beside: for a row whose cumulative column never settled, the
    /// segment column may well have, since it is the shorter number.
    fn best_segment(&self, cum: i64) -> Option<i64> {
        let mut tally: HashMap<i64, u32> = HashMap::new();
        for ((_, s), v) in &self.segment_votes {
            if *s <= cum {
                *tally.entry(*s).or_insert(0) += v.count;
            }
        }
        tally
            .into_iter()
            .filter(|(_, n)| *n >= AGREE)
            .max_by_key(|(s, n)| (*n, *s))
            .map(|(s, _)| s)
    }
}

/// What the board's own arithmetic says a candidate cumulative's segment
/// must be. The three answers are different evidence and are kept apart:
/// "the difference is this", "the previous game ended after this one, so the
/// candidate is not a reading of this row", and "there is no settled row
/// above to check against".
#[derive(Debug, Clone, Copy, PartialEq)]
enum Expect {
    Segment(i64),
    Impossible,
    Unanchored,
}

/// What a board is, as far as this configuration is concerned.
pub enum Verdict<'a> {
    /// The board named nothing this configuration knows — no title was read,
    /// or the title was one no `[[games]]` entry and no `game.name` claims.
    /// Not evidence that the board changed.
    Silent,
    /// A board tracked by completions.
    Board(&'a GameAlias),
    /// A board this configuration knows and tracks some other way: the
    /// configured game, or an alias left in the default "runs" mode.
    Other,
}

/// What kind of board this is, and which `[[games]]` entry it belongs to.
///
/// The **rows** decide what it is, not the title. A marathon board is
/// different games over a running total; a run board is one game's segments
/// counting up. That is what [`crate::signature::BoardSignature`] measures,
/// and it survives damage that destroys the title outright: a pass over a
/// real Arcathlon board came back titled "'King Kong", because the title
/// row went unread and the reader took the first game's name for it, and a
/// marathon must not end because one pass called the board by the name of
/// one of its rows.
///
/// The **title** only says which event it is, so the runs are filed under
/// the right category. When it names no configured entry — unread, or read
/// as a game's name — and exactly one entry tracks boards, that entry is
/// used anyway: there is nothing to be ambiguous about. It is also allowed
/// to START a marathon on its own, when the rows cannot yet speak: the
/// first game of a randomized day is on the board ALONE when it completes
/// (the board reader finds rows by their times, and the rest are "???"), so
/// there are not three names to measure, and a board that reads as nothing
/// while its title names the event is that event.
///
/// What the title names, it names for both sides. A title that names THIS
/// deployment's own game is the one thing that can outweigh a marathon
/// reading of the rows, because a run board really can measure like a
/// marathon: his six "Act" rows plus "Previous Segment" and "Sum of Best
/// Segments" come back with two or three of the labels damaged into words
/// of their own, the group of matching labels falls under two in three, and
/// the board reads as different games. Measured on the eight marathon
/// broadcasts: on two of them, passes of his NINJA GAIDEN board after the
/// event read as a marathon board, and one of them recorded "ct) A" — Act 1
/// — as a finished game of 47.4 s. So a marathon-shaped board whose title
/// names a game this configuration tracks some other way is that game's.
///
/// `current` is the marathon in force, and it is what a run-shaped reading
/// is checked against. Two of his games can be spelled close enough to
/// collapse into one label — "Ninja Gaiden III" and "Ninja Gaiden Il" on one
/// real board — and three named rows then measure as one game's segments,
/// for twenty passes running on the broadcast that has both. A board that
/// still names the event's own games cannot be somebody else's board,
/// whatever it measures like, so it is [`Verdict::Silent`] and the marathon
/// stands. Only a board that names none of them may end one.
///
/// An unreadable board is [`Verdict::Silent`] and changes nothing, which is
/// the safe answer: a marathon in force stays in force, and none is started
/// unless the title says which. Only a board that reads clearly as one
/// game's segments ends a marathon.
///
/// `at_ms` is when the board was read, and it matters to one thing. An entry
/// whose roster is a dated event that has been RUN (the Big 20's file is one
/// race, `date = "2026-10-10"`) claims a board by its title alone from the
/// day after: the rows of somebody else's board can no longer speak for it.
/// A month after the race his Arcathlon #10 board carried four of the
/// race's twenty games (Mini Putt, Monster Party, Moon Crystal, Uninvited),
/// two rows naming two of them was all the only board-mode entry asked, and
/// the race layout took the lock on Arcathlon boards 613 times in November
/// and filed "New Ghostbusters II" off a row reading "argoyle's Quest II".
/// A title that names the entry still starts it, so a practice run of the
/// race's board after the race is tracked as before.
pub fn classify_at<'a>(
    board: &Board,
    cfg: &'a Config,
    current: Option<&Marathon>,
    at_ms: i64,
) -> Verdict<'a> {
    let boards: Vec<&GameAlias> = cfg
        .games
        .iter()
        .filter(|a| a.mode == GameMode::Board)
        .collect();
    // What the title names, when it names anything this configuration knows:
    // `canonical_key` falls back to the title itself, which names nothing.
    let named = crate::board::canonical_key(board, cfg).map(|(n, _)| n);
    let titled = || -> Option<&'a GameAlias> {
        let name = named.as_deref()?;
        boards.iter().find(|a| a.name == name).copied()
    };
    // The title names a game this deployment tracks some other way: its own
    // game, or an alias left in the default "runs" mode.
    let titled_elsewhere = || -> bool {
        named.as_deref().is_some_and(|n| {
            n == cfg.game.name
                || cfg
                    .games
                    .iter()
                    .any(|a| a.name == n && a.mode != GameMode::Board)
        })
    };
    // Somebody else's board — unless the marathon in force still has its
    // rows on it, in which case this pass says nothing at all.
    let somebody_else = || match current {
        Some(m) if m.claims(board) => Verdict::Silent,
        _ => Verdict::Other,
    };
    let sig = BoardSignature::of(board);
    match sig.shape() {
        // A board whose rows read as ONE game's segments but whose title
        // names an event tracked by its rows, with the rows named as games:
        // that is the event's board early in the day, or read in part. The
        // signature calls a titled board with a small total column a run
        // because his Ninja Gaiden acts, damaged into words of their own,
        // read as different games — but that board's title is Ninja
        // Gaiden's, not an event's. The race board's total column is under
        // twenty minutes for its first two games, and a partial read of it
        // (the rows above the timer, cumulatives misread) is under it at any
        // time; without this the layout probe could not lock on it and a
        // marathon in force would be let go on three such passes.
        Shape::Run { .. } if matches!(sig.labels, Labels::Titles) && titled().is_some() => {
            Verdict::Board(titled().expect("titled"))
        }
        Shape::Marathon { .. } => {
            // Which event? The title, when it names one of them; else the
            // only entry that tracks boards, if there is exactly one.
            if let Some(a) = titled() {
                return Verdict::Board(a);
            }
            if titled_elsewhere() {
                return somebody_else();
            }
            // A pane titled with one of the event's own games is that game's
            // practice pane — its own split rows, marathon-shaped — and not
            // the event's board: locked on as the board, its timer crop
            // read nothing for an hour of attempts.
            let names_a_game = |a: &GameAlias| {
                board
                    .title
                    .as_deref()
                    .is_some_and(|t| a.rosters.identify(&[t]).is_some())
            };
            // And a pane whose rows name none of the event's games is not
            // its board, whatever its shape. With one board-mode alias
            // configured, every marathon-shaped pane with a title nothing
            // knew used to become it: on 2026-10-16 a Crystalis practice
            // pane (eight split rows, names damaged to "of Water" and
            // "tant", the title read as its category line) was locked on
            // as the race board, a race tracker started on it, and under a
            // board lock the timer feeds nothing, so a day of runs went
            // unrecorded. The rows have to say so: two rows naming two games
            // of the alias's rosters (any event of them: which event is the
            // tracker's question, not this one's). Two, because the roster
            // matcher forgives a fragment: Crystalis's "Bow of Moon" row read
            // as "Moon" and named Moon Crystal, and three-letter fragments of
            // its rows named two more on the same day ("ter" Monster Party,
            // "int" The Flintstones, "oon" Moon Crystal), on which a race
            // tracker started again and filed a Crystalis split as a race
            // run. The matcher's leniency is for a row of a board already
            // known to be the race's; to RECOGNISE the board a row has to
            // carry a name, five letters at least. An alias with no roster
            // has nothing to name and keeps the old answer.
            let rows_name_its_games = |a: &GameAlias| {
                if a.rosters.is_empty() {
                    return true;
                }
                let mut named: Vec<&str> = board
                    .rows
                    .iter()
                    .filter_map(|r| r.name.as_deref())
                    .filter(|n| n.chars().filter(|c| c.is_alphabetic()).count() >= 5)
                    .filter_map(|n| a.rosters.canonical(n))
                    .collect();
                named.sort_unstable();
                named.dedup();
                named.len() >= 2
            };
            // A board the tracker in force, or the one set aside for a drop,
            // recognises a row of is its board back whatever the rows name
            // this pass: after an eight-minute drop the title read nothing
            // and the rows too little, the tracker set aside was not taken
            // up, and the rows that finished meanwhile were lost.
            let claimed = || current.is_some_and(|m| m.claims(board));
            match boards.as_slice() {
                [only] if names_a_game(only) => somebody_else(),
                // Its event has been run: the title names it (above) or
                // nothing does. A tracker in force keeps its own board.
                [only] if only.rosters.over(at_ms) && !claimed() => Verdict::Silent,
                [only] if rows_name_its_games(only) || claimed() => Verdict::Board(only),
                _ => Verdict::Silent,
            }
        }
        // One game's segments: whatever this deployment tracks by its timer,
        // and the thing that ends a marathon when he goes back to it — but
        // never while the board still carries the marathon's own rows.
        Shape::Run { .. } => somebody_else(),
        // The rows cannot say what this is. The title still can, and it is
        // positive evidence: it may start a marathon, though it may never
        // end one — that is the rows' to say.
        Shape::Unknown => match titled() {
            Some(a) => Verdict::Board(a),
            None => Verdict::Silent,
        },
    }
}

/// [`classify_at`] with no date: no event is over. What the tests of
/// everything but the date ask.
#[cfg(test)]
pub fn classify<'a>(board: &Board, cfg: &'a Config, current: Option<&Marathon>) -> Verdict<'a> {
    classify_at(board, cfg, current, i64::MIN)
}

/// What one pane pass says about an event board NOBODY here tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sighting {
    /// One of the shipped events' boards (an Arcathlon), by its header or
    /// by its rows, that no board-mode entry of this configuration claims.
    Event,
    /// A pane that reads as something else.
    Other,
    /// Nothing either way.
    Silent,
}

/// How many DIFFERENT shipped games a board's rows must name for the rows
/// alone to make it an event board. A practice pane's rows are one game's
/// stages, and a stage name can fold onto a game ("Bow of Moon" read as
/// "Moon" was Moon Crystal to the matcher); three of them folding onto three
/// different games, each from a reading of five letters or more, is not
/// something his practice panes do. `sightings_over_board_logs` is how that
/// was counted: over the 20,849 passes of the 25 broadcasts from 2026-10-01
/// to 11-06, none of them a marathon, the three rules of [`sighting`]
/// together made one sighting, and never two running.
const EVENT_ROWS: usize = 3;

/// Is this pane an event board that this configuration does not track by
/// its rows?
///
/// The big timer on such a board is the event's running total. It starts
/// once, pauses between games and never resets, and the run state machine
/// reads that as one run that "finishes" at every pause: with the live
/// configuration's Arcathlon entry in runs mode and `follow_title = "any"`,
/// November's marathons went into the database as 605 finished runs of a
/// game called "Arcathlon" (344 of them on one day, all starting within the
/// same minute), and another 169 under whichever of the board's rows, or
/// whichever fragment of its header ("thion 2"), the pass took for the
/// title. Nothing on such a board is a timer run, whatever names it. The
/// rows are recorded by the nightly replay, which tracks the board
/// (`scripts/import-marathons.sh`).
///
/// It is known by any of three things, all from the rosters this build
/// ships and none from the configuration:
///
/// - the header carries the event's title (`roster::event_title`) — on the
///   title line or the line under it, since the live crops put "Arcathlon
///   #10" on the second as often as the first. The title has to be able to
///   speak alone: a randomized draw's board shows "???" for every game not
///   yet played, so for its first two games no rows can;
/// - [`EVENT_ROWS`] rows name different shipped games (`roster::row_game`);
/// - the header's two lines are two games (`roster::header_pair`). A layout
///   whose crops sit low on this pane reads its last two rows as the title
///   and the line under it and no rows at all: "Rygar" over "TMNT" for the
///   first fifty minutes of 2026-11-10, "Rockin' Kats" over "Strider",
///   "Tetris" over "Uninvited". A header is a game and its category, never
///   two games.
///
/// And it reads as something ELSE only where the pane says what else: a
/// header naming the tracked game, or, over two split rows or more, a header
/// with a shipped game on one of its lines or a category on one ("Kid
/// Icarus" over "Any%", "Quest It" over "Any%o"). A practice pane's header
/// is a game over its category, and an event board's is neither.
///
/// Everything else says nothing either way, and that has to include a header
/// nothing here can place over rows without names, because that is what an
/// event board reads as under a layout whose crops do not fit it: on
/// 2026-11-16 the `big20-race` crops read "Arcathlon #6" as "In #6 ee",
/// "ee) Ve", "in AG ee" over two or three unnamed rows, pass after pass, and
/// while any header over two rows counted as something else the board was
/// let go at 55 minutes and the total clock filed eight finishes in the
/// three and a half hours after. A header with no rows under it that names
/// no event (Mini Putt's one-row practice pane) and rows with no header
/// over them (the board for half an hour at a time on 2026-11-13 and 11-19)
/// say nothing for the same reason.
/// A board a board-mode entry claims is tracked, and [`classify_at`] is what
/// speaks for it.
pub fn sighting(board: &Board, cfg: &Config, at_ms: i64) -> Sighting {
    if matches!(classify_at(board, cfg, None, at_ms), Verdict::Board(_)) {
        return Sighting::Silent;
    }
    // The rows first: ten games on a board are an event whatever the pass
    // took for its title, and Arcathlon #1 has a row that reads as the
    // tracked game's own name.
    let mut games: Vec<String> = board
        .rows
        .iter()
        .filter_map(|r| r.name.as_deref())
        .filter_map(crate::roster::row_game)
        .collect();
    games.sort_unstable();
    games.dedup();
    if games.len() >= EVENT_ROWS {
        return Sighting::Event;
    }
    let tracked = board.title.as_deref().is_some_and(|t| {
        crate::board::game_matches(t, &cfg.game.name)
            || crate::board::title_is_fragment_of(t, &cfg.game.name)
    });
    if tracked {
        return Sighting::Other;
    }
    let headed = [board.title.as_deref(), board.subtitle.as_deref()]
        .into_iter()
        .flatten()
        .any(crate::roster::event_title);
    // Two games in the header only where no rows read under it: a title
    // that wraps ("me Kid" over "Icarus", "uble Dragon Il TheR" over
    // "evenge") is two lines of one game's name, over that game's rows.
    let pair = match (board.title.as_deref(), board.subtitle.as_deref()) {
        (Some(t), Some(s)) if board.rows.is_empty() => crate::roster::header_pair(t, s),
        _ => false,
    };
    if headed || pair {
        return Sighting::Event;
    }
    let lines = || {
        [board.title.as_deref(), board.subtitle.as_deref()]
            .into_iter()
            .flatten()
    };
    let practice = lines().any(|l| crate::roster::row_game(l).is_some())
        || lines().any(crate::board::reads_as_category);
    if board.title.is_some() && board.rows.len() >= 2 && practice {
        Sighting::Other
    } else {
        Sighting::Silent
    }
}

/// How far a pane's attempt counter may stand below the tracked game's latest
/// number and still be that game's own: a misread last digit, or a run he
/// deleted from the splits file.
pub const OWN_COUNTER_BELOW: i64 = 10;
/// And how far above it: the attempts made off stream between broadcasts.
/// Over the 61 sessions recorded to 2026-12-17 his counter moved a median of
/// 1 and at most 121 from one session's last attempt to the next's first.
pub const OWN_COUNTER_ABOVE: i64 = 500;
/// The smallest latest number the counter is a fingerprint at. Every splits
/// file starts from 1, an event board's own counter reads 4, 16, 222, and a
/// game seen a few hundred times cannot be told from one by its count.
pub const OWN_COUNTER_MIN: i64 = 1_000;

/// Whether the pane shows the tracked game's own LiveSplit attempt counter:
/// a number within [`OWN_COUNTER_BELOW`] under and [`OWN_COUNTER_ABOVE`]
/// over `latest`, the number that game last read (or the highest recorded
/// for it before the session). None says nothing, and so does a latest
/// number under [`OWN_COUNTER_MIN`].
pub fn own_counter(board: &Board, latest: Option<i64>) -> bool {
    let (Some(latest), Some(read)) = (latest, board.counter.as_deref()) else {
        return false;
    };
    let Ok(n) = read.trim().parse::<i64>() else {
        return false;
    };
    latest >= OWN_COUNTER_MIN
        && (latest - OWN_COUNTER_BELOW..=latest + OWN_COUNTER_ABOVE).contains(&n)
}

/// [`sighting`], with the tracked game's attempt counter heard: a pass that
/// says nothing either way but shows that counter ([`own_counter`]) reads as
/// something else. An event board never shows it: over the 226 board logs
/// on the reference box on 2026-12-18 (arcathlon-db, arcathlon-db2,
/// self-audit, reanalyse-db, race-audit; 201 with a number recorded before
/// the broadcast), no pass heard by the counter while a board stood had a
/// sighting of that board after it, and the board went earlier on 8, each
/// after its last sighting (`sightings_over_board_logs` with
/// `NG_COUNTER_FLOORS`). The tracked game's pane shows it on every pass,
/// including the ones whose header reads nothing.
///
/// On 2026-12-14 (VOD 2958712162) he ran Ninja Gaiden after Arcathlon #1.
/// Its pane came up at 20533 s with counter 97571; its header read nothing
/// on eleven of the next sixteen passes, a damaged "NES) é" over "Any%" on
/// the rest, and with a pass that says nothing counting for neither the
/// board stood until 21193 s, nine minutes into an 11:48.5 finish. The
/// three resets before that run fell inside it. Heard by its counter, the
/// pane lets the board go on its third pass, at 20593 s, before the first
/// of them.
pub fn sighting_with_counter(
    board: &Board,
    cfg: &Config,
    at_ms: i64,
    latest: Option<i64>,
) -> Sighting {
    match sighting(board, cfg, at_ms) {
        Sighting::Silent if own_counter(board, latest) => Sighting::Other,
        s => s,
    }
}

/// Whether an untracked event board is up, across pane passes: taken up on
/// [`UNTRACKED_TAKE_UP`] sightings running and let go on
/// [`UNTRACKED_LET_GO`] passes running that read as something else, the way
/// a tracked marathon is taken up and let go, and for the same reason — one
/// pass misread must neither suspend the timer nor hand it back. A pass that
/// says nothing (a camera scene, a blurred pane, a header alone) counts for
/// neither, however many of them there are.
///
/// Nothing else lets it go but the end of the broadcast ([`Self::clear`]).
/// Two things that look as if they should were measured over the eleven
/// marathons of November 2026 and do not:
///
/// - a time limit on passes that say nothing. It was twenty minutes, and on
///   2026-11-13 the board went half an hour with neither a title nor a row
///   name read, was let go at 1:27 and the total filed three finishes after
///   it. On 11-16 the longest such stretch is over two hours;
/// - the timer going back to zero. A marathon's total never does, but the
///   crop is not always on the total: under the live layouts it sits on the
///   game's own segment timer for whole stretches, and that goes back to
///   zero at every game. "Ten minutes or more, then under five for half a
///   minute" happened 48 times inside those marathons, on nine of the
///   eleven days.
///
/// What it costs: after a marathon, practice on a pane whose header reads as
/// neither a shipped game nor a category on three passes running, and that
/// does not show the tracked game's own attempt counter
/// ([`sighting_with_counter`]), is not recorded for the rest of that
/// broadcast. On the eleven days the board was
/// let go between 3 and 96 minutes after its last sighting, every time
/// before the first practice run after it finished (on 11-13 one attempt he
/// reset at five minutes had started 39 s earlier, and is not recorded).
#[derive(Debug, Default)]
pub struct Untracked {
    hits: u32,
    misses: u32,
    on: bool,
}

/// Two, not the three a tracked marathon asks: starting a tracker on a
/// wrong board files rows, and this files nothing. What a late take-up
/// costs is a run of the total opened and closed in the passes before it.
pub const UNTRACKED_TAKE_UP: u32 = 2;
pub const UNTRACKED_LET_GO: u32 = 3;

impl Untracked {
    /// One pass. Returns `Some(true)` on the pass the board is taken up,
    /// `Some(false)` on the pass it is let go, `None` otherwise.
    pub fn observe(&mut self, s: Sighting) -> Option<bool> {
        match s {
            Sighting::Event => {
                self.misses = 0;
                self.hits += 1;
                if !self.on && self.hits >= UNTRACKED_TAKE_UP {
                    self.on = true;
                    return Some(true);
                }
                return None;
            }
            Sighting::Other => {
                self.hits = 0;
                self.misses += 1;
            }
            Sighting::Silent => {}
        }
        if self.on && self.misses >= UNTRACKED_LET_GO {
            self.on = false;
            self.misses = 0;
            return Some(false);
        }
        None
    }

    pub fn in_force(&self) -> bool {
        self.on
    }

    /// The broadcast is over: the next one starts from nothing.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// One marathon in progress: the ten slots of a board and what each has shown.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Marathon {
    /// The event, and the category every run of it is filed under.
    category: String,
    slots: Vec<Slot>,
    /// Event numbers read out of the title ("Arcathlon #6"), by count.
    #[serde(with = "pairs")]
    numbers: HashMap<u32, u32>,
    /// Cumulative times already in the database for this event, so a restart
    /// mid-event does not record a completion twice.
    known: Vec<i64>,
    /// The game each of those was filed under, where it came from the
    /// database: a row is taken for one already filed only if it is the
    /// same game, or its game is not known yet (`already_filed`).
    #[serde(default)]
    filed: Vec<(i64, String)>,
    /// The marathon total as of the current pass, where it was read: what
    /// says whether a row's baseline is behind the clock (a finished row)
    /// or ahead of it (a comparison not yet reached).
    total_ms: Option<i64>,
    /// The total as last READ, over passes where the timer went unread: what
    /// a finish on the broadcast's last pass is checked against when the
    /// timer was gone by then.
    last_total_ms: Option<i64>,
    /// The total as read, and since when it has read that (within half a
    /// second): a race clock runs without pause from the start to the last
    /// split, so one standing still is a run that has ended.
    held_total: Option<(i64, i64)>,
    /// The total the run ended on, once it has stood still for
    /// `STOPPED_TOTAL_MS` away from zero.
    stopped_total_ms: Option<i64>,
    /// Carried on with after a drop or a restart (`resume`): the event began
    /// under this tracker's watch or an earlier one's, whatever has been
    /// filed of it yet.
    #[serde(default)]
    carried_on: bool,
    /// Pane passes seen, for the log.
    passes: u32,
    /// The events this board may be, and the ten games of each. Empty where
    /// none is configured, and then every row keeps the name as read.
    /// Attached again on a resume from a checkpoint: configuration, not state.
    #[serde(skip)]
    rosters: Arc<Rosters>,
    /// Which of them the rows say this board is.
    roster: Option<usize>,
    /// The roster's name for each slot's game, one entry per slot in slot
    /// order — the whole board assigned at once, because inside a roster no
    /// two slots may take the same game (see [`crate::roster::Rosters::assign`]).
    assigned: Vec<Option<String>>,
    /// The slot names `roster` and `assigned` were last worked out from.
    /// Kept because reading the board against the rosters is the expensive
    /// part and the names stop changing within a few passes of the event
    /// starting.
    identified_from: Vec<Option<String>>,
    /// Completed rows filed under the name as read because no roster name fit
    /// them. Reported: a roster gone stale must not fail silently.
    unmatched: u32,
    /// The least a completion of each game can plausibly take, by the
    /// roster's name for it: half his own best where he has one. A row
    /// whose segment comes in under it is a misread, not a run — the race
    /// board's first day filed "Faria 1:07" off a cumulative read short and
    /// "Moon Crystal 0:30" off a transition row's time landing on a stale
    /// slot — and is not filed. Empty where nothing is known: then every
    /// completion stands, as before.
    floors: HashMap<String, i64>,
    /// Completions refused under the floor, for the log.
    implausible: u32,
    /// The largest time any cell has shown, comparisons included: the bound
    /// on what the marathon total can read.
    board_max_ms: Option<i64>,
    /// Passes whose total was refused as beyond the board.
    total_refused: u32,
    /// On an ordered board, the runner's row or one above it: the lowest
    /// row seen with a delta beside its times (a finished row and the row
    /// being run print one; a comparison has nothing to differ from), or
    /// the game after the last row recorded, whichever is lower. Every row
    /// under it is unrun, whatever its columns show.
    runner: Option<usize>,
    /// The last two passes whose total was not behind what this tracker
    /// filed, as (when, total): the clock it was watching, and whether it
    /// was running.
    #[serde(default)]
    clock_seen: [Option<(i64, i64)>; 2],
    /// Consecutive passes whose total read behind what this tracker filed
    /// and kept time with each other: a new run of the event under it.
    #[serde(default)]
    behind: Vec<(i64, i64)>,
    /// The furthest cumulative this tracker itself filed: what a new run
    /// of the event is measured against (`new_run_under`).
    #[serde(default)]
    filed_max: Option<i64>,
    /// What the clock the session follows read when it began
    /// (`sanity::Monotone::since`), as the run loop last said. Not saved: it
    /// is the session's, and a restarted bot's clock begins where it starts.
    #[serde(skip)]
    watched_from_ms: Option<i64>,
    /// Started over completions already filed for this broadcast (`seed`):
    /// a tracker rebuilt mid-event, which did not see the board's first
    /// passes.
    #[serde(default)]
    seeded: bool,
    /// This pass: the session has watched the event from its start and no
    /// row on the board stands ahead of the total (`whole_event_watched`).
    #[serde(skip)]
    pass_on_watch: bool,
}

impl Marathon {
    pub fn new(category: String, rosters: Arc<Rosters>) -> Self {
        Marathon {
            category,
            slots: Vec::new(),
            numbers: HashMap::new(),
            known: Vec::new(),
            filed: Vec::new(),
            total_ms: None,
            last_total_ms: None,
            held_total: None,
            stopped_total_ms: None,
            carried_on: false,
            passes: 0,
            rosters,
            roster: None,
            assigned: Vec::new(),
            identified_from: Vec::new(),
            unmatched: 0,
            floors: HashMap::new(),
            implausible: 0,
            board_max_ms: None,
            total_refused: 0,
            runner: None,
            clock_seen: [None; 2],
            behind: Vec::new(),
            filed_max: None,
            watched_from_ms: None,
            seeded: false,
            pass_on_watch: false,
        }
    }

    pub fn category(&self) -> &str {
        &self.category
    }

    /// Completed rows no roster name fit, over the event so far.
    pub fn unmatched(&self) -> u32 {
        self.unmatched
    }

    /// The least each game can plausibly take (see `floors`), by name.
    pub fn set_floors(&mut self, floors: HashMap<String, i64>) {
        self.floors = floors;
    }

    /// Completions refused as implausibly short.
    pub fn implausible(&self) -> u32 {
        self.implausible
    }

    /// The cumulative times this event already has runs for. A completion
    /// whose cumulative is one of these was recorded by an earlier run of the
    /// bot over the same broadcast and is not recorded again: within one
    /// event the cumulative column is strictly increasing, so it identifies
    /// the completion exactly, where a name damaged differently by two OCR
    /// passes does not.
    pub fn seed(&mut self, cumulatives: &[i64]) {
        self.known = cumulatives.to_vec();
        self.seeded = !cumulatives.is_empty();
    }

    /// What the clock the session follows read when it began
    /// ([`crate::sanity::Monotone::since`]), told before each pass.
    ///
    /// A row already carrying its time when the board is first read was
    /// finished before the bot looked, and is not recorded: that rule is what
    /// keeps a tracker that comes to an event part-way from filing the games
    /// before it. But the board can be first read long after the session
    /// began. An Arcathlon board has no row until its first game is finished
    /// and nothing holds the layout lock while the total runs, so on
    /// 2926878392 and 2927773950 the first pane pass came 35 and 13 minutes
    /// after game 1 ended, with the total read off the timer crop every
    /// second since 0:03 — and game 1 was "finished before the bot looked".
    /// A session whose clock began at zero and has not been replaced since
    /// has watched the whole event: nothing on its board was finished before
    /// it looked, whenever it first reads the rows (`whole_event_watched`).
    pub fn watched_from(&mut self, since_ms: Option<i64>) {
        self.watched_from_ms = since_ms;
    }

    /// Has the session this tracker runs in watched the event from its
    /// start? Its clock began near zero (`watched_from`); the tracker is the
    /// first this broadcast has had for the event, not one rebuilt over
    /// completions already filed or carried across a restart, whose rows it
    /// does not file twice; and the board is not an ordered one (nor one
    /// that may yet be identified as one: no roster of this entry is), where
    /// every unrun row carries the previous run's time from the first pass
    /// and a time at or behind the clock is no finish.
    fn whole_event_watched(&self) -> bool {
        !self.rosters.any_ordered()
            && !self.seeded
            && !self.carried_on
            && self
                .watched_from_ms
                .is_some_and(|w| w <= WATCHED_FROM_START_MS)
    }

    /// Does the first row's own board speak for a finish the total has left
    /// far behind? For a row taken as finished on the session's watch, and
    /// only the first: its segment is its cumulative, the board prints both,
    /// and both read the same on passes far enough apart to settle. Every
    /// other row has the row above it to answer to (`board_vouches`); the
    /// first has only the total, which stood at it when it finished and may
    /// be an hour past it by the time the board is first read.
    fn first_row_watched(&self, i: usize, cum: i64, total_ms: Option<i64>) -> bool {
        i == 0
            && self.slots[0].on_watch
            && self.whole_event_watched()
            && total_ms.is_some_and(|t| cum <= t + FIRST_READING_AHEAD_MS)
            && self.slots[0]
                .segment_votes
                .iter()
                .any(|((c, s), v)| *c == cum && settled(v) && (s - cum).abs() <= 1_000)
    }

    /// The games the seeded cumulatives were filed under (`db::marathon_filed`).
    pub fn filed_as(&mut self, filed: &[(i64, String)]) {
        self.filed = filed.to_vec();
    }

    /// Was this cumulative, on this slot, filed already? Within `tol` of one
    /// this tracker or the database knows, and, where the database says what
    /// game that was, the same game as this slot's. Two runs of the race on
    /// one broadcast finished Faria and Monster Party on the same 1:54:17,
    /// and the second run's Monster Party was taken for the first's Faria
    /// and never filed.
    fn already_filed(&self, i: usize, cum: i64, tol: i64) -> bool {
        let game = self.canonical(i);
        self.known.iter().any(|k| {
            if (k - cum).abs() > tol {
                return false;
            }
            let mut games = self
                .filed
                .iter()
                .filter(|(f, _)| (f - k).abs() <= tol)
                .peekable();
            games.peek().is_none() || game.is_none_or(|g| games.any(|(_, n)| n == g))
        })
    }

    /// Is the row above this one, as the board's arithmetic measures from it,
    /// a finish recorded in this run rather than a comparison?
    fn anchored_by_a_finish(&self, i: usize) -> bool {
        i == 0
            || (0..i)
                .rev()
                .find(|j| self.slots[*j].blank_passes < SKIPPED_PASSES)
                .is_some_and(|j| self.slots[j].recorded.is_some())
    }

    /// The total the run ended on, where this cumulative is it: on the passes
    /// after the end the timer goes unread as the broadcast cuts away from
    /// the board, and the final split has nothing else to vouch for it. Only
    /// for that one value: a total standing still is also a stuck reader,
    /// and as the total for anything else it vetoed real completions.
    fn ended_on(&self, cum: i64) -> Option<i64> {
        self.stopped_total_ms.filter(|t| (cum - t).abs() <= 1_000)
    }

    /// A tracker with part of its event behind it: rebuilt over what the
    /// database has filed of it, carried on with after a drop or a restart,
    /// or, since `known` takes this tracker's own filings too, a fresh one
    /// from its first filing on. The name says less than that; its uses
    /// (the `chained`, `resumed_finish` and `run_ended_here` tests) mean the
    /// broad form, and where only a rebuilt or carried-on tracker will do,
    /// `whole_event_watched` asks `seeded` and `carried_on` directly.
    fn taken_up_again(&self) -> bool {
        self.carried_on || !self.known.is_empty()
    }

    /// Is this tracker, set aside or saved before a drop or a restart, the
    /// one to carry on with on this board? The same event, a board it does
    /// not disown, and a clock not behind what it has filed (a new run of
    /// the same event starts again from zero).
    pub fn resumable(&self, category: &str, board: &Board, total_ms: Option<i64>) -> bool {
        self.resume_verdict(category, board, total_ms) == Resume::Carry
    }

    /// The same, told apart: a board that is plainly not this event's (or a
    /// new run of it) ends it; one that only does not match this pass, its
    /// names damaged or the window mid-scroll, may on the next.
    pub fn resume_verdict(&self, category: &str, board: &Board, total_ms: Option<i64>) -> Resume {
        // Measured against what it filed, not the total it last read: one
        // misread total before a drop (5:13:31 with the clock at 3:14) made
        // the returning clock look like a new run, and the event was closed
        // and started again from nothing.
        let furthest = self.slots.iter().filter_map(|s| s.recorded).max();
        let new_run = match (total_ms, furthest) {
            (Some(t), Some(f)) => t + AHEAD_OF_TOTAL_MS < f,
            _ => false,
        };
        if self.category != category || new_run {
            Resume::Over
        } else if self.disowns(board) {
            Resume::NotYet
        } else {
            Resume::Carry
        }
    }

    /// Has a new run of the event started under this tracker? A tracker in
    /// force never let one go on its own: every row it filed keeps its
    /// time, so a second practice run in the same broadcast changed nothing
    /// it would file, and 2026-10-06's second run went unrecorded until a
    /// restart judged the saved tracker against the clock (`resume_verdict`).
    /// This is that judgement for a tracker still in force, made stricter
    /// because here it ends a live race: the total read behind everything
    /// filed on `NEW_RUN_PASSES` passes in a row, those readings keeping
    /// time with the wall clock as a fresh timer does (a misread does not,
    /// nor does a stopped total read wrong), and none of them the running
    /// clock with its hour lost ("5:00" for 1:05:00 keeps time too).
    pub fn new_run_under(&mut self, at_ms: i64, total_ms: Option<i64>) -> bool {
        // Only where the clock is the event's own total. An Arcathlon's
        // timer restarts within the event, and read against its filed
        // cumulatives it would end every one halfway.
        if !self.ordered() {
            return false;
        }
        let Some(t) = total_ms else { return false };
        // Only what this tracker FILED. A tracker taken up again marks the
        // rows the database already holds as recorded, and on a second run
        // the board shows the first run's times as its comparisons, which
        // are exactly those; a category row is recorded off whatever its
        // cells show. 2026-10-07's second run was taken for a new run of
        // itself every four minutes, against the first run's 3:47:35
        // inherited at each take-up, then against its 43:05 category row.
        let Some(furthest) = self.filed_max else {
            return false;
        };
        // And well behind: a new run is seen within minutes of its start,
        // while the furthest filed is a whole run or a good part of one.
        // A row filed AHEAD of the clock (2026-10-01 after an eight-minute
        // drop: Kid Klown at 1:05:48, the clock near 0:50) leaves a clock
        // that is behind it, keeps time, and is no new run.
        if t + AHEAD_OF_TOTAL_MS >= furthest || t * 2 >= furthest {
            self.clock_seen = [Some((at_ms, t)), self.clock_seen[0]];
            self.behind.clear();
            return false;
        }
        const HOUR: i64 = 3_600_000;
        if let [Some((a, ta)), Some((pa, pt))] = self.clock_seen {
            let running = ta > pt && ((ta - pt) - (a - pa)).abs() <= KEEPS_TIME_MS;
            let projected = ta + (at_ms - a);
            if running && (1..=9).any(|k| (t + k * HOUR - projected).abs() <= 120_000) {
                self.behind.clear();
                return false;
            }
        }
        if let Some(&(pa, pt)) = self.behind.last() {
            if t < pt || ((t - pt) - (at_ms - pa)).abs() > KEEPS_TIME_MS {
                self.behind.clear();
            }
        }
        self.behind.push((at_ms, t));
        // Passes a minute apart on the live bot; the span keeps three
        // passes close together (a replay's, ten seconds apart) from
        // deciding it on twenty seconds of readings.
        // And over the whole span the clock advanced as far as the wall
        // clock did: a total frozen on another timer's reading passes each
        // step of ten seconds within the tolerance, and fails this.
        // Readings from before it began to run (0.00 waiting for him, or
        // the frozen reading) are dropped from the front until the rest
        // keep time, so the new run is dated from its own first reading.
        while self.behind.len() >= NEW_RUN_PASSES {
            let (a0, t0) = self.behind[0];
            let span = at_ms - a0;
            if span < NEW_RUN_SPAN_MS {
                return false;
            }
            if ((t - t0) - span).abs() <= KEEPS_TIME_MS {
                return true;
            }
            self.behind.remove(0);
        }
        false
    }

    /// When the new run was first seen under this tracker: what it is
    /// closed at, so nothing of the new run is filed as the old one's.
    pub fn new_run_since(&self) -> Option<i64> {
        self.behind.first().map(|b| b.0)
    }

    /// Carry on with a tracker set aside or read back from a checkpoint:
    /// its configuration attached again, and whatever was filed for the
    /// event meanwhile added to what it knows is filed.
    pub fn resume(&mut self, rosters: Arc<Rosters>, filed: &[i64]) {
        self.rosters = rosters;
        self.carried_on = true;
        for c in filed {
            if !self.known.contains(c) {
                self.known.push(*c);
            }
        }
    }

    /// How the session is tagged: the event, with its number when the title
    /// prints one. The raw title is recorded as a `title` session event, so
    /// this is deliberately the stable key rather than whatever tesseract
    /// spelled "Arcathlon" this minute.
    pub fn tag(&self) -> String {
        match self
            .numbers
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)))
        {
            Some((n, _)) => format!("{} #{n}", self.category),
            None => self.category.clone(),
        }
    }

    /// How many rows this tracker has recorded as finished games.
    pub fn recorded_count(&self) -> usize {
        self.slots.iter().filter(|s| s.recorded.is_some()).count()
    }

    /// The board's rows as this tracker has settled them, for the log: the
    /// name of each slot, canonicalised where the roster knows it, and
    /// whether it has been recorded.
    pub fn describe(&self) -> String {
        let names: Vec<String> = self
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let n = self.canonical(i).or_else(|| s.name()).unwrap_or("?");
                match s.recorded {
                    Some(_) => format!("{n}*"),
                    None => n.to_string(),
                }
            })
            .collect();
        format!(
            "{} of {} rows recorded over {} passes{}{}{}{}{}: {}",
            self.slots.iter().filter(|s| s.recorded.is_some()).count(),
            self.slots.len(),
            self.passes,
            match self.runner {
                Some(r) => format!(", runner on row {}", r + 1),
                None => String::new(),
            },
            match self.roster {
                Some(i) => format!(", roster {}", self.rosters.event_name(i)),
                None if self.rosters.is_empty() => String::new(),
                None => ", no roster fits".to_string(),
            },
            match self.unmatched {
                0 => String::new(),
                n => format!(", {n} unmatched"),
            },
            match self.implausible() {
                0 => String::new(),
                n => format!(", {n} refused under the floor"),
            },
            match self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.recorded.is_none() && s.unvouched >= UNVOUCHED_PASSES)
                .map(|(i, s)| self.canonical(i).or_else(|| s.name()).unwrap_or("?"))
                .collect::<Vec<_>>()
            {
                v if v.is_empty() => String::new(),
                v => format!(", unvouched: {}", v.join(", ")),
            },
            names.join(", ")
        )
    }

    /// The roster's spelling of one slot's game, when a roster name fits it.
    ///
    /// The answer comes from the assignment over the WHOLE board rather than
    /// from this slot's name alone, because inside a roster the ten games are
    /// distinct and it is the slots contesting a game that settle which of
    /// them gets it. See [`crate::roster::Rosters::assign`].
    fn canonical(&self, slot: usize) -> Option<&str> {
        // On an ordered board the slot IS the game: the even slots are the
        // roster's games in order and the odd ones their category rows,
        // whatever the name read as. Hydlide's row read "4ydiide Aly?" on
        // the pass that filed it and went into the database under that.
        if let Some(event) = self.roster.filter(|e| self.rosters.ordered(*e)) {
            if slot % 2 == 1 {
                return None;
            }
            return self
                .rosters
                .lineup(event)
                .get(slot / 2)
                .map(|(name, _)| *name);
        }
        self.assigned.get(slot)?.as_deref()
    }

    /// What a completion off this slot is filed under, when the roster says:
    /// its [`canonical`](Self::canonical) name, or on an identified event
    /// whose leading spelling fits no game, the game one of the row's other
    /// spellings fits.
    ///
    /// The row being run is the highlighted one, and the highlight mangles
    /// its label: Arcathlon #9's first row read "sea" 22 times and
    /// "Adventure Island 4" 16 by the pass its 46:02 settled, was filed as
    /// "sea", and the import refused the whole day for it (2026-12-10). The
    /// name only took the lead fifteen passes later, after the next game had
    /// finished, so waiting for it would have held up the row below.
    ///
    /// A spelling counts when it was read [`AGREE`] times, the roster places
    /// it on a game, and with it in the lead's place no other slot's game
    /// moves: it takes a game nobody holds, never one from another row.
    /// Most read first. An ordered board never comes here, the slot being
    /// the game there.
    fn roster_game(&self, i: usize) -> Option<String> {
        if let Some(c) = self.canonical(i) {
            return Some(c.to_string());
        }
        let event = self.roster.filter(|e| !self.rosters.ordered(*e))?;
        let lead = self.slots[i].name()?;
        let names: Vec<Option<&str>> = self.slots.iter().map(Slot::name).collect();
        let mut others: Vec<(&str, u32)> = self.slots[i]
            .names
            .iter()
            .filter(|(s, n)| s.as_str() != lead && **n >= AGREE)
            .map(|(s, n)| (s.as_str(), *n))
            .collect();
        others.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        others.into_iter().find_map(|(spelling, _)| {
            let mut read = names.clone();
            read[i] = Some(spelling);
            let placed = self.rosters.assign(Some(event), &read);
            let undisturbed = (0..placed.len())
                .all(|j| j == i || placed[j] == self.assigned.get(j).and_then(|a| a.as_deref()));
            placed[i].filter(|_| undisturbed).map(str::to_string)
        })
    }

    /// Work out which roster this board is from the names its slots have
    /// settled on, and then which of that roster's games each slot holds.
    /// Recomputed only when those names change, which after the first few
    /// passes of an event they do not.
    fn identify(&mut self) {
        if self.rosters.is_empty() {
            return;
        }
        let names: Vec<Option<String>> = self
            .slots
            .iter()
            .map(|s| s.name().map(str::to_string))
            .collect();
        if names == self.identified_from {
            return;
        }
        let read: Vec<Option<&str>> = names.iter().map(Option::as_deref).collect();
        // Which event this is, from the names that are legible: a slot the
        // reader has never got a word out of says nothing about the board.
        let legible: Vec<&str> = read.iter().flatten().copied().collect();
        // An event, once identified, is not dropped by a pass with fewer
        // legible names: the board is the same board, and the slots its
        // rows were placed in depend on the roster staying in force.
        self.roster = self.rosters.identify(&legible).or(self.roster);
        // And then the board, all of it at once and in slot order, because
        // no two slots of one event may come out as the same game.
        self.assigned = self
            .rosters
            .assign(self.roster, &read)
            .into_iter()
            .map(|n| n.map(str::to_string))
            .collect();
        self.identified_from = names;
    }

    /// Does this board still carry rows of this marathon? One row named
    /// after a game the event is running is enough: the board reader damages
    /// a name or drops a row every pass or so, and a board that names one of
    /// these games is this board, whatever its rows measure like.
    ///
    /// This is what stops a run-shaped reading of the marathon's own board
    /// from ending the event. Only slots that have settled on a name can
    /// answer, which is right: a marathon with nothing read off it yet has
    /// nothing to be mistaken for.
    pub fn claims(&self, board: &Board) -> bool {
        board.rows.iter().any(|r| {
            let Some(read) = r.name.as_deref().and_then(clean_name) else {
                return false;
            };
            self.slots
                .iter()
                .filter_map(Slot::name)
                .any(|known| game_matches(&read, known))
        })
    }

    /// Have this board's rows nothing to do with this marathon?
    ///
    /// The mirror of [`Marathon::claims`], and deliberately not its
    /// negation: a pass that read no names claims nothing and disowns
    /// nothing either. What this is for is the board being REPLACED under a
    /// marathon in force — the runner loading his event's splits over the
    /// ones the tracker was built on. The event is the same event as far as
    /// the title and the configuration are concerned, so nothing else
    /// notices, and the new board's rows land on slots carrying another
    /// board's names and baselines: on one broadcast an event taken up from
    /// his Ninja Gaiden pane filed five acts as finished games and then read
    /// four of the real board's comparison times as four more, because every
    /// slot's baseline was an act's cumulative.
    ///
    /// Three names read off the board, three names the tracker has settled
    /// on, and not one of them shared, is a different board.
    pub fn disowns(&self, board: &Board) -> bool {
        let known: Vec<&str> = self.slots.iter().filter_map(Slot::name).collect();
        if known.len() < 3 {
            return false;
        }
        let read: Vec<String> = board
            .rows
            .iter()
            .filter_map(|r| r.name.as_deref().and_then(clean_name))
            .collect();
        read.len() >= 3
            && !read
                .iter()
                .any(|n| known.iter().any(|k| game_matches(n, k)))
    }

    /// One pane pass. `total_ms` is the marathon total as last read, when it
    /// was read recently; it decides whether a row that arrives with a time
    /// already in it has just been finished or was finished before the bot
    /// looked, and otherwise only ever rejects a candidate.
    /// Returns the completions the pass files.
    pub fn observe(&mut self, board: &Board, at_ms: i64, total_ms: Option<i64>) -> Vec<Completion> {
        let out = self.observe_pass(board, at_ms, total_ms);
        if let Some(c) = out.iter().map(|c| c.cumulative_ms).max() {
            self.filed_max = Some(self.filed_max.map_or(c, |m| m.max(c)));
        }
        out
    }

    fn observe_pass(
        &mut self,
        board: &Board,
        at_ms: i64,
        total_ms: Option<i64>,
    ) -> Vec<Completion> {
        self.passes += 1;
        // The largest time any cell has shown, comparisons included, bounds
        // the total: a reading more than an hour past it is not this clock.
        // Measured: "7 4:24:11" read as 74:24:11 on a quarter of the frames
        // for four hours, and the monotone clock followed it.
        for row in &board.rows {
            if let Some(c) = read_cells(row).cumulative_ms {
                self.board_max_ms = Some(self.board_max_ms.map_or(c, |m| m.max(c)));
            }
        }
        let total_ms = match (total_ms, self.board_max_ms) {
            (Some(t), Some(m)) if t > m + HOUR_MS => {
                self.total_refused += 1;
                if self.total_refused == 1
                    || self.total_refused == 5
                    || self.total_refused.is_multiple_of(30)
                {
                    warn!(
                        "marathon total {} is beyond anything the board shows ({}); ignored, {} pass(es) so far",
                        crate::timeparse::format_ms_seconds(t),
                        crate::timeparse::format_ms_seconds(m),
                        self.total_refused
                    );
                }
                None
            }
            (t, _) => t,
        };
        self.total_ms = total_ms;
        if total_ms.is_some() {
            self.last_total_ms = total_ms;
        }
        if let Some(t) = total_ms {
            if self.held_total.is_none_or(|(v, _)| (v - t).abs() > 500) {
                self.held_total = Some((t, at_ms));
            }
        }
        self.stopped_total_ms = self
            .held_total
            .filter(|(v, since)| *v >= STOPPED_TOTAL_MS && at_ms - since >= STOPPED_TOTAL_MS)
            .map(|(v, _)| v);
        if let Some(t) = board.title.as_deref() {
            if let Some(n) = event_number(t) {
                *self.numbers.entry(n).or_insert(0) += 1;
            }
        }
        // Which event this is, from this pass's own names when nothing has
        // been placed yet: an ordered event places its rows by the roster
        // from the first pass, and a first pass placed by position would
        // leave the pinned last row's name on a slot that is not its own.
        if self.roster.is_none() && !self.rosters.is_empty() {
            let legible: Vec<String> = board
                .rows
                .iter()
                .filter_map(|r| r.name.as_deref().and_then(clean_name))
                .collect();
            let legible: Vec<&str> = legible.iter().map(String::as_str).collect();
            self.roster = self.rosters.identify(&legible);
        }
        // A board without comparisons, read by a session that has watched the
        // event from its start: every time on it is a game finished on that
        // watch. A comparison board shows itself by the rows he has not
        // reached, whose times stand ahead of the total, and one such row —
        // or a total that did not read — leaves the pass to the rules below.
        self.pass_on_watch = self.whole_event_watched()
            && total_ms.is_some_and(|t| {
                board
                    .rows
                    .iter()
                    .filter_map(|r| read_cells(r).cumulative_ms)
                    .all(|c| c <= t + FIRST_READING_AHEAD_MS)
            });
        let (alignment, superseded) = self.align(&board.rows);
        // A slot a row has moved away from, never having had a time: the row
        // that stands there now takes it fresh.
        for j in superseded {
            if self.slots.get(j).is_some_and(|s| s.recorded.is_none()) {
                self.slots[j] = Slot::default();
            }
        }
        // The splits reset under the tracker: the run is over, and a finish
        // the pass before this one showed has had the only pass it will get.
        // Asked before this pass's rows are read, which would take the row's
        // comparison coming back for a misreading withdrawn.
        let mut at_reset = Vec::new();
        if self.board_reset(&board.rows, &alignment) {
            at_reset = self.last_pass_finish("the board has been reset");
        }
        // Rows this pass adds to the board that already carry a time. One is
        // a game that has just been finished; ten at once is a numbered
        // board arriving with its ten comparison times. Rows without a time
        // do not count either way: a randomized board's first real row comes
        // in alongside the nine "???" placeholders under it, and counting
        // those made the tracker read a finished game as a comparison and
        // lose it for the whole event.
        let arriving = board
            .rows
            .iter()
            .zip(alignment.iter())
            .filter(|(row, slot)| {
                slot.is_some_and(|i| i >= self.slots.len())
                    && read_cells(row).cumulative_ms.is_some()
            })
            .count()
            <= 1;
        // Where the runner is, before this pass's rows are judged by it.
        // The lowest row with a delta is the row being run whenever its
        // delta reads, and what its other two cells show is not a finish:
        // the comparison while he is behind it, the comparison less his
        // lead while he is ahead (Crisis Force 10:42 / 43:45 on the row
        // being run, filed as done with fourteen minutes to go). A finished
        // row keeps its delta too, so the row being run is told by its
        // delta MOVING from pass to pass: the lowest delta row gives no
        // vote on a pass its delta differs from the last one read on it.
        let mut live: Option<usize> = None;
        if self.ordered() {
            let lowest = board
                .rows
                .iter()
                .zip(alignment.iter())
                .filter_map(|(row, slot)| slot.map(|s| (s, row)).filter(|(_, r)| has_delta(r)))
                .max_by_key(|(s, _)| *s);
            live = lowest.map(|(s, _)| s);
            if let Some((s, row)) = lowest {
                let why = format!(
                    "a delta beside its times ({:?} {:?})",
                    row.name.as_deref().unwrap_or(""),
                    row.cells
                );
                self.advance_runner(Some(s), at_ms, &why);
            }
        }
        let any_cells = board.rows.iter().any(|r| !r.cells.is_empty());
        for (row, slot_idx) in board.rows.iter().zip(alignment.iter()) {
            let Some(i) = *slot_idx else { continue };
            while self.slots.len() <= i {
                self.slots.push(Slot::default());
            }
            if let Some(n) = clean_name(row.name.as_deref().unwrap_or_default()) {
                *self.slots[i].names.entry(n).or_insert(0) += 1;
            }
            let mut cells = read_cells(row);
            self.carry_hour(i, &mut cells);
            self.slots[i].seen += 1;
            if cells.cumulative_ms.is_some() {
                self.slots[i].last_cum_ms = Some(at_ms);
                self.slots[i].last_cum_total_ms = total_ms;
            }
            if row.cells.is_empty() {
                if any_cells {
                    self.slots[i].blank_passes += 1;
                }
            } else {
                self.slots[i].blank_passes = 0;
            }
            // Under the runner's row, and not a row the board has shown
            // without a time before: on a board without comparisons a time
            // appearing on such a row is a finish, and the only word on
            // where the runner is when no delta reads.
            let s = &self.slots[i];
            let first_time = cells.cumulative_ms.is_some()
                && s.seen > 2
                && !matches!(s.baseline, Baseline::Was(_))
                && !s.baseline_votes.keys().any(|k| k.is_some());
            let under = self.runner.is_some_and(|r| i > r) && !first_time;
            let delta = has_delta(row)
                .then(|| row.cells.first().map(|c| c.trim().to_string()))
                .flatten();
            let moved = delta.is_some() && delta != self.slots[i].last_delta;
            self.slots[i].last_delta = delta;
            if live == Some(i) && moved {
                debug!(
                    "marathon row {}: the row being run (delta {:?}); no vote this pass",
                    i + 1,
                    self.slots[i].last_delta.as_deref().unwrap_or("")
                );
                self.slots[i].held_segment_ms = cells.segment_ms;
                continue;
            }
            if cells.cumulative_ms.is_some() {
                self.slots[i].held_segment_ms = None;
            }
            self.vote(i, cells, arriving, total_ms, at_ms, under);
        }
        // Which of the configured events this board is, before anything is
        // filed under one of its games.
        self.identify();
        let mut out = at_reset;
        out.append(&mut self.harvest(at_ms, total_ms));
        // A row recorded puts the runner on the next game: past the category
        // row under it, whose cumulative often never reads and must not be
        // the row everything below waits on.
        if self.ordered() {
            let past = self
                .slots
                .iter()
                .rposition(|s| s.recorded.is_some())
                .map(|i| if i % 2 == 0 { i + 2 } else { i + 1 });
            self.advance_runner(past, at_ms, "the row above it recorded");
        }
        // A row said to be unvouched, now filed: said too, so the two lines
        // pair up in the log and a watcher can tell a row in limbo from one
        // that stayed lost.
        for (i, s) in self.slots.iter_mut().enumerate() {
            if s.recorded.is_some() && s.unvouched >= UNVOUCHED_PASSES {
                info!(
                    "marathon row {}: filed after {} unvouched passes",
                    i + 1,
                    s.unvouched
                );
                s.unvouched = 0;
            }
        }
        out
    }

    /// A row refused under its game's floor, counted once however many
    /// passes retry it.
    fn refuse(&mut self, i: usize) {
        if !self.slots[i].implausible {
            self.slots[i].implausible = true;
            self.implausible += 1;
        }
    }

    /// The runner's row moves down the board and never up: a delta read
    /// on a row, or a row recorded, puts him there or below.
    fn advance_runner(&mut self, to: Option<usize>, at_ms: i64, why: &str) {
        let Some(to) = to else { return };
        if self.runner.is_some_and(|r| r >= to) {
            return;
        }
        self.runner = Some(to);
        for slot in self.slots.iter_mut().take(to) {
            slot.passed_ms.get_or_insert(at_ms);
        }
        if to < self.slots.len() {
            info!(
                "marathon: runner on row {} ({}): {why}",
                to + 1,
                self.canonical(to)
                    .or_else(|| self.slots[to].name())
                    .unwrap_or("?")
            );
        }
    }

    /// A cumulative that reads as minutes and seconds under a row recorded
    /// at an hour or more has lost its hour digit: the column is monotone
    /// down the board, so it cannot be under the row above ("33:41" under a
    /// recorded 4:33:06 is 4:33:41; at 480p the thin hour digit goes on most
    /// passes late in a run). The hour is the nearest recorded row's, or one
    /// more where that still leaves it short; with nothing recorded above,
    /// the hour that puts the reading nearest the row's own comparison or
    /// the row above's. A repaired value is a vote like any other and faces
    /// the same guards.
    fn carry_hour(&self, i: usize, cells: &mut Cells) {
        let Some(c) = cells.cumulative_ms else { return };
        if c >= HOUR_MS {
            return;
        }
        let hours = |ms: i64| (ms / HOUR_MS) * HOUR_MS;
        // A row this tracker watched finish above is a floor: this row's
        // cumulative is past it, so the hour is that row's or the next.
        if let Some(prev) = self.slots[..i].iter().rev().find_map(|s| s.recorded) {
            if prev < HOUR_MS {
                return;
            }
            let mut fixed = c + hours(prev);
            if fixed < prev {
                fixed += HOUR_MS;
            }
            debug!(
                "marathon row {}: {} read without its hour; {} after row {}'s {}",
                i + 1,
                crate::timeparse::format_ms_seconds(c),
                crate::timeparse::format_ms_seconds(fixed),
                self.slots[..i]
                    .iter()
                    .rposition(|s| s.recorded.is_some())
                    .map_or(0, |j| j + 1),
                crate::timeparse::format_ms_seconds(prev)
            );
            cells.cumulative_ms = Some(fixed);
            return;
        }
        // Nothing watched above (a tracker started mid-run): the nearest
        // comparison, this row's own or the row above's, is the previous
        // run's time here — minutes from this one, not an hour. The hour that
        // puts the reading nearest it, the reading itself included: a
        // reading within the hour of a comparison of 1:05 is as read.
        let Some(near) = self.slots[..=i]
            .iter()
            .rev()
            .find_map(|s| s.baseline_value())
        else {
            return;
        };
        if near < HOUR_MS {
            return;
        }
        let fixed = [0, hours(near) - HOUR_MS, hours(near), hours(near) + HOUR_MS]
            .into_iter()
            .map(|h| c + h)
            .min_by_key(|f| (f - near).abs())
            .unwrap_or(c);
        cells.cumulative_ms = Some(fixed);
    }

    /// File one pass's reading of a row: first settle what the row showed
    /// before anything happened to it, then watch for that to change.
    ///
    /// `alone` says this pass brought at most one row the board did not have,
    /// which is what tells a game just finished from a board that arrived
    /// with its times already on it.
    fn vote(
        &mut self,
        i: usize,
        cells: Cells,
        alone: bool,
        total_ms: Option<i64>,
        at_ms: i64,
        under: bool,
    ) {
        if self.slots[i].recorded.is_some() {
            return;
        }
        // A row that read one cell alone gave us the segment, not the
        // cumulative, and a row whose cells did not parse gave us nothing.
        // Neither is evidence about the row's state.
        let Some(observed) = cells.state() else {
            return;
        };
        // A row already carrying a time an earlier run of the bot recorded.
        // Nothing else identifies it: the row shows what it always showed
        // from the moment this tracker starts, so it never reaches
        // `harvest`, where `known` is otherwise applied.
        // Within a second: the close at a drop or a shutdown files what it
        // last settled, which can be a second off what the board prints, and
        // an exact match then met the same game as new and filed it twice.
        let already = observed.is_some_and(|c| self.already_filed(i, c, 1_000));
        // A row whose first time comes under a row this tracker watched
        // finish, and exceeds it, finished on the tracker's watch: its time
        // is a completion to judge, not a baseline. The race board's "-"
        // cells often do not read at 480p, so a row can carry no vote until
        // its time appears, and that time was taken for a baseline ("11:30 /
        // 51:59" under a recorded 40:28, never filed). Never the first row,
        // where the arithmetic holds of any number. Under a row recorded
        // from the database after a restart too: that row is this run's,
        // a row under it whose time continues it to the second is this run's
        // as well, and if it is not among the times already filed it is a
        // finish this tracker missed while it was down, not a comparison (a
        // comparison continues the previous run's chain, not this one's).
        // Taken for a baseline it was never filed, and on a board whose run
        // had ended in the gap — no deltas left to place the runner — every
        // game finished in the gap went with it, the final among them.
        let chained = i > 0
            && (self.slots[i - 1].recorded_at_ms.is_some()
                || (self.taken_up_again() && self.slots[i - 1].recorded.is_some()))
            && observed.is_some_and(|c| self.arithmetic_backs(i, c));
        // On an ordered board the unrun rows carry the previous run's times
        // as comparisons from the first pass, and a comparison the total
        // happens to stand near while the row's baseline is still unsettled
        // is not a game that just finished: it was on the board before. So
        // there "just now" speaks only for a row that has never yet shown a
        // time (a tracker started with the total at 51:00 otherwise files a
        // 51:59 comparison on its second pass).
        let ordered = self.roster.is_some_and(|e| self.rosters.ordered(e));
        // A tracker taken up again in the middle of an event — the bot
        // restarted, or the stream came back after a drop — starts with the
        // event's filed times and nothing else. On an ordered board every
        // row above the runner's has finished in this run, and the runner's
        // own row shows a time at or behind the clock only once he has
        // finished it: a time there that is not one already filed is a
        // finish this tracker did not see happen, and is judged as one.
        // Taken for a baseline, it was never filed: a game finished in the
        // minutes of the gap, or still settling when the drop came, and
        // every row under it then waited behind it; and the game being run,
        // whose one comparison vote from before the runner reached it made
        // the finish a second baseline vote, which settled (2026-10-01: a
        // two-minute drop in Moon Crystal's last minutes lost the final).
        // Every guard `harvest` applies still applies.
        let resumed_finish = ordered
            && !under
            && self.taken_up_again()
            && !already
            && self.runner.is_some_and(|r| i <= r)
            && observed.is_some_and(|c| total_ms.is_some_and(|t| c <= t + FIRST_READING_AHEAD_MS));
        // A cumulative equal to the comparison's with a different segment
        // beside it is a finish that landed on the comparison's time — or
        // the comparison's own segment column misread. The finish has a
        // segment the board's arithmetic backs; the misread has not
        // (2026-09-28: comparison 12:59 / 1:26:37, read "12:39 1:26:37" on
        // two passes five minutes apart as the total approached 1:26:37,
        // filed as the finish a minute before the real one, 12:57 / 1:26:33).
        // With nothing above to anchor the arithmetic the segment is taken
        // at its word, as before.
        let backed = match (observed, cells.segment_ms) {
            (Some(c), Some(s)) => {
                let e = self.expectations(i, c);
                e.is_empty() || e.iter().any(|x| (s - x).abs() <= DENY_SLACK_MS)
            }
            _ => true,
        };
        // The run is over and this row reads the time it ended on: the final
        // split, whatever the tracker thought of where the runner was. Only
        // in a tracker taken up again mid-event, whose filed times say the
        // run is today's; a fresh one may be looking at a board left on
        // yesterday's finished run, whose total stands still at its final.
        // A drop in the last game's last minutes, with the broadcast ending
        // a few passes after the bot came back, showed the top of the board
        // and the pinned final row and nothing to anchor it (2026-10-01).
        let run_ended_here = self.taken_up_again()
            && !already
            && observed.is_some_and(|c| {
                self.stopped_total_ms
                    .is_some_and(|t| (c - t).abs() <= 1_000)
            });
        let under = under && !run_ended_here;
        // Carrying its time at first sight, in a session that has watched the
        // event since the total stood at zero, on a board with nothing ahead
        // of the clock: finished on this session's watch, however long ago
        // (`watched_from`). Judged as a completion like any other; what
        // vouches for it is the row above once that is filed, and for the
        // first row its own two columns (`first_row_watched`).
        let on_watch = self.pass_on_watch
            && !already
            && observed.is_some_and(|c| total_ms.is_some_and(|t| c <= t + FIRST_READING_AHEAD_MS));
        let watched_from = self.watched_from_ms;
        let slot = &mut self.slots[i];
        // A row under the runner's shows its comparison, however it reads
        // this pass: the reading feeds the baseline and nothing else, and
        // whatever votes the row gathered go. The comparison read wrong on
        // its first passes ("92:16" for 1:52:16) settled as the baseline
        // and made the right reading look like a change; read on under the
        // runner, the right reading outvotes it, and when he reaches the
        // row the comparison is what the baseline says it is. A row coming
        // into view down there with a time in it — the window scrolled —
        // brought its comparison, wherever the total stands.
        if under {
            slot.cumulative_votes.clear();
            slot.segment_votes.clear();
            slot.segment_waits = 0;
        }
        let fresh = !ordered || slot.baseline_votes.keys().all(|k| k.is_none());
        if under || slot.baseline == Baseline::Unknown {
            // A randomized event's row does not exist until it has a time:
            // the board reader finds rows from their times, so the first game
            // of the day appears out of nothing with its result already in
            // it, and waiting for a row that "had no time and now has one"
            // would wait for ever. What says it just finished is the marathon
            // total standing at that very cumulative — a comparison time the
            // runner has not reached is minutes ahead of the total, and a
            // game finished before the bot looked is minutes behind it. Only
            // for a row that arrived on its own: a numbered board arrives all
            // at once, ten comparison times together, and those are baselines.
            //
            // Any reading while the baseline is still unsettled, not just the
            // row's first: a baseline is what the row showed BEFORE anything
            // happened to it, and a reading standing where the total stands is
            // not that. One real row's 15:52 came back "18:52" on every other
            // pass, and taking the first sighting alone let the misreading
            // settle as the baseline and held the game up for eighteen
            // minutes — the misreading is minutes ahead of the total, and this
            // is exactly the test that tells them apart.
            let just_finished = |c: i64| {
                just_now(c, total_ms) && total_ms.is_some_and(|t| c <= t + FIRST_READING_AHEAD_MS)
            };
            if !under
                && ((alone && fresh && observed.is_some_and(just_finished))
                    || chained
                    || resumed_finish
                    || run_ended_here
                    || on_watch)
            {
                if on_watch && !(alone && fresh && observed.is_some_and(just_finished)) {
                    slot.on_watch = true;
                    info!(
                        "marathon row {}: carrying {} when first read, the total at {}; this session has watched the total since {}, so it finished on its watch",
                        i + 1,
                        observed.map_or("?".to_string(), crate::timeparse::format_ms_seconds),
                        total_ms.map_or("?".to_string(), crate::timeparse::format_ms_seconds),
                        watched_from.map_or("?".to_string(), crate::timeparse::format_ms_seconds),
                    );
                }
                slot.baseline = Baseline::Empty;
            } else {
                // The same time read with and without its hour digit is one
                // baseline, kept under the reading that has the hour: a
                // comparison of 1:12:28 that comes back "12:28" on half the
                // passes would otherwise split its votes, settle on
                // whichever pair came first, and then meet its other half as
                // a change — a comparison time taken for a completion.
                let observed = match observed {
                    Some(c) => {
                        let twin = slot
                            .baseline_votes
                            .keys()
                            .find_map(|k| k.filter(|b| *b != c && same_time(*b, c)));
                        match twin {
                            Some(b) if b > c => Some(b),
                            Some(b) => {
                                if let Some(v) = slot.baseline_votes.remove(&Some(b)) {
                                    slot.baseline_votes.insert(Some(c), v);
                                }
                                Some(c)
                            }
                            None => Some(c),
                        }
                    }
                    None => None,
                };
                let v = slot.baseline_votes.entry(observed).or_insert(Vote {
                    count: 0,
                    first_ms: at_ms,
                    last_ms: at_ms,
                });
                v.count += 1;
                v.last_ms = at_ms;
                // Settled only by the reading with the most votes so far: a
                // comparison read two ways ("9:31" twice, "9:11" four times)
                // otherwise settled on whichever pair came first, and the
                // right reading then looked like a change — a comparison
                // filed as a finish, vouched for by the row above's own
                // comparison (Pac-Mania 2026-10-01).
                let plurality = {
                    let mine = v.count;
                    slot.baseline_votes.values().all(|o| o.count <= mine)
                };
                let v = slot.baseline_votes.get(&observed).expect("just inserted");
                if settled(v) && plurality {
                    slot.baseline = match observed {
                        Some(ms) => Baseline::Was(ms),
                        None => Baseline::Empty,
                    };
                    slot.baseline_segment_ms = observed.and(cells.segment_ms);
                    // A baseline that is a cumulative already in the
                    // database is a row this bot finished watching before it
                    // restarted. Marking it recorded here is the only chance
                    // there is: a completed row keeps its time, so the
                    // baseline is all this tracker will ever see of it, and
                    // the only reading that could reach `harvest` is a
                    // MISREADING of it — which is how a restart mid-event
                    // recorded a second run of a finished game. It also puts
                    // the recorded prefix back, which is what the segment
                    // and coherence cross-checks are made of.
                    if already {
                        slot.recorded = observed;
                    }
                }
                return;
            }
        }
        let Some(cum) = observed else { return };
        // The row is showing what it always showed. A real completion is
        // permanent — a completed row keeps its time for the rest of the
        // event — so whatever else this row read in between was the number
        // being misread, and none of it counts towards a change.
        // The same cumulative with a different segment beside it is a
        // finish that landed on the comparison's time: what changed is the
        // other column.
        let same_segment = match (slot.baseline_segment_ms, cells.segment_ms) {
            (Some(b), Some(s)) => b == s || !backed,
            _ => true,
        };
        if matches!(slot.baseline, Baseline::Was(b) if same_time(b, cum)) && same_segment {
            slot.cumulative_votes.clear();
            slot.segment_votes.clear();
            slot.segment_waits = 0;
            return;
        }
        let v = slot.cumulative_votes.entry(cum).or_insert(Vote {
            count: 0,
            first_ms: at_ms,
            last_ms: at_ms,
        });
        v.count += 1;
        v.last_ms = at_ms;
        if let Some(seg) = cells.segment_ms {
            let v = slot.segment_votes.entry((cum, seg)).or_insert(Vote {
                count: 0,
                first_ms: at_ms,
                last_ms: at_ms,
            });
            v.count += 1;
            v.last_ms = at_ms;
        }
    }

    /// Every slot whose new cumulative is now believed, turned into a run.
    fn harvest(&mut self, at_ms: i64, total_ms: Option<i64>) -> Vec<Completion> {
        let mut out = Vec::new();
        for i in 0..self.slots.len() {
            if self.slots[i].recorded.is_some() {
                continue;
            }
            self.trace(i, at_ms, total_ms);
            // A row under the runner's that carries a comparison is not
            // finished, whatever its columns read and wherever the total
            // stands. Behind the previous run's pace the total sweeps past
            // the comparisons of rows not yet reached, the arithmetic among
            // comparisons agrees with itself, and a comparison read wrong
            // on its first passes looks like a change when it reads right;
            // nothing below can tell those from completions, and this can.
            // Its votes keep: once the runner is past the row, a stale
            // comparison is out of order with the rows recorded above it
            // and the guards below refuse it, and the row's real time is
            // what remains.
            if self.runner.is_some_and(|r| i > r)
                && matches!(self.slots[i].baseline, Baseline::Was(_))
            {
                continue;
            }
            // The best of the readings this row could be finished at — not
            // simply the most-voted one, which the guards would then throw
            // away, taking the row's real completion down with it: a row
            // still being played read its segment column as a cumulative
            // three times before its real cumulative appeared twice.
            let mut cands: Vec<(i64, Vote)> = self.slots[i]
                .cumulative_votes
                .iter()
                .map(|(c, v)| (*c, *v))
                .filter(|(c, v)| {
                    settled(v)
                        // The board's own arithmetic has to hold: the rows run
                        // in order down the board and each cumulative includes
                        // every row above it.
                        && self.coherent(i, *c)
                        // And the row's other column must not say otherwise.
                        && !self.segment_denies(i, *c)
                        // And something has to say the runner is HERE, at this
                        // cumulative, rather than somewhere else on the board:
                        // either the marathon total, or the row's own two
                        // columns against the row above it.
                        && (self.total_agrees(i, *c, total_ms.or(self.ended_on(*c)))
                            || self.board_vouches(i, *c)
                            || self.first_row_watched(i, *c, total_ms))
                        // And no finish stands ahead of the clock where the row
                        // above anchors it with its comparison. The board's own
                        // arithmetic vouches for a comparison as readily as for a
                        // finish: with the transition row above still unrecorded
                        // (its passes lost, or its delta moving), the row above's
                        // baseline anchors it, the comparison's segment is the
                        // comparison minus the comparison, and the previous run's
                        // time was filed minutes before the clock reached it
                        // (2026-09-29 with three passes lost: Parallel World at
                        // 2:17:45 on a clock at 2:10:55, and Mega Man 6 lost).
                        // Under a row recorded in this run the arithmetic is this
                        // run's, and the total has no veto: a dead timer read
                        // hours wrong refused real finishes (VOD 2839800169).
                        && (self.anchored_by_a_finish(i)
                            || total_ms.is_none_or(|t| *c <= t + AHEAD_OF_TOTAL_MS))
                        // A row the total alone vouches for — nothing recorded
                        // above it to check the arithmetic against — must not
                        // be within a digit of its own comparison: the pinned
                        // last row's comparison 5:04:57 read "4:04:57" on two
                        // passes with its neighbour still unrun, the clock
                        // passed 4:05, and the previous run's time was filed
                        // as this run's, whose real completion was then
                        // refused as already recorded.
                        && (self.board_vouches(i, *c)
                            || self.arithmetic_backs(i, *c)
                            || !self.slots[i].one_digit_from_baseline(*c))
                })
                .collect();
            // Most voted first, and between candidates tied on votes the one
            // the board's own arithmetic vouches for (a transition row read
            // 14:12 and 14:30 twice each; 14:12 is the row above plus its
            // thirty seconds). A candidate the floor refuses gives way to
            // the next: a misreading read once more than the real completion
            // must not hold the row.
            cands.sort_by_key(|(c, v)| std::cmp::Reverse((v.count, self.board_vouches(i, *c), *c)));
            if cands.is_empty() {
                // A settled, coherent cumulative the segment column does not
                // deny, with nothing to vouch for it: the board says he is
                // past this row and neither the total nor the row above
                // confirms it. Passes of that are a lost anchor or a wrong
                // total, and the log says so once per row.
                let unvouched = self.slots[i]
                    .cumulative_votes
                    .iter()
                    .filter(|(c, v)| {
                        settled(v) && self.coherent(i, **c) && !self.segment_denies(i, **c)
                    })
                    .max_by_key(|(c, v)| (v.count, **c))
                    .map(|(c, _)| *c);
                if let Some(c) = unvouched {
                    self.slots[i].unvouched += 1;
                    if self.slots[i].unvouched == UNVOUCHED_PASSES {
                        let name = self
                            .canonical(i)
                            .or_else(|| self.slots[i].name())
                            .unwrap_or("?")
                            .to_string();
                        warn!(
                            "marathon row {}: {} settled at {} on {} passes and nothing vouches for it (total {})",
                            i + 1,
                            name,
                            crate::timeparse::format_ms_seconds(c),
                            UNVOUCHED_PASSES,
                            total_ms.map_or("none".to_string(), crate::timeparse::format_ms_seconds)
                        );
                    }
                }
                continue;
            }
            for (cum, _) in cands {
                // Recorded already, by an earlier run of the bot over this
                // broadcast. Within the second, as for a baseline: a close
                // files what it last settled, a second off what the board
                // then prints, and the exact match let 2026-10-07's
                // Uninvited in twice (1:25:50 at a hand-over, 1:25:51 after).
                if self.already_filed(i, cum, 1_000) {
                    // Recorded, but not WATCHED: the row was finished by the time
                    // an earlier run of the bot recorded it, so it stands for
                    // nothing about the rows under it (no `recorded_at_ms`).
                    self.slots[i].recorded = Some(cum);
                    break;
                }
                // On an ordered board the odd slots are the category rows by
                // construction, whatever their name came back as ("au" for
                // "(Any%)", which the bracket rule cannot see) or whether it came
                // back at all: a category row whose name never reads still ends
                // at the cumulative the row under it is measured from, and left
                // unrecorded it breaks the chain for every row below.
                if self.ordered() && i % 2 == 1 {
                    self.slots[i].recorded = Some(cum);
                    self.slots[i].recorded_at_ms = Some(at_ms);
                    self.known.push(cum);
                    break;
                }
                // A run has to be filed under a name. A completed row keeps its
                // name for the rest of the event, so waiting costs a pass.
                let Some(read) = self.slots[i].name().map(str::to_string) else {
                    break;
                };
                // The race board prints each game as two rows: the game, and its
                // category in brackets under it, which is the transition into
                // the next game. The bracketed row fits no roster name and is
                // not a game, so nothing is filed under it — but its cumulative
                // stands, because the row under it derives its segment from it
                // (Pac-Mania's 7:26 is 10:18 less the 2:52 the bracketed row
                // reached). OCR loses the opening bracket far more often than
                // the closing one, so a name that ends in one with no opening
                // bracket anywhere is the mark too; a game with brackets in its
                // name ("SMB3 (Warpless)") carries its own and is not caught,
                // and a roster match keeps a row whatever it looks like.
                if self.canonical(i).is_none() && bracketed(&read) {
                    self.slots[i].recorded = Some(cum);
                    self.slots[i].recorded_at_ms = Some(at_ms);
                    self.known.push(cum);
                    break;
                }
                let Some((segment_ms, derived)) = self.segment_for(i, cum) else {
                    continue;
                };
                // The roster's spelling of the game, so a reading missing its
                // first letter is the same game's history as a clean one. Where
                // no roster name fits — or where another slot of this event took
                // the game this one's reading fits best, and nothing acceptable
                // was left — the reading stands and is counted.
                let canonical = self.roster_game(i);
                let unmatched = canonical.is_none();
                let game = canonical.unwrap_or_else(|| read.clone());
                // Under half his own best for the game this is a misread, not a
                // completion: left unrecorded, so a later pass reading the row
                // right can still file it.
                if self
                    .floors
                    .get(&game)
                    .is_some_and(|floor| segment_ms < *floor)
                {
                    self.refuse(i);
                    continue;
                }
                if unmatched {
                    self.unmatched += 1;
                }
                let as_read = (game != read).then_some(read);
                // A row read late and filed on the session's watch ended
                // when the total stood at it, not on this pass: dated back
                // by as far as the total has run since. The pauses between
                // games are not in that, so it is the latest the game can
                // have ended, and minutes nearer than the pass.
                let ended_at_ms = match total_ms {
                    Some(t) if self.slots[i].on_watch => at_ms - (t - cum).max(0),
                    _ => at_ms,
                };
                self.slots[i].recorded = Some(cum);
                self.slots[i].recorded_at_ms = Some(at_ms);
                self.known.push(cum);
                out.push(Completion {
                    slot: i,
                    game,
                    as_read,
                    unmatched,
                    category: self.category.clone(),
                    segment_ms,
                    cumulative_ms: cum,
                    started_at_ms: ended_at_ms - segment_ms,
                    ended_at_ms,
                    segment_derived: derived,
                    backfilled: false,
                });
                break;
            }
        }
        out.append(&mut self.backfill(at_ms));
        out
    }

    /// The broadcast ended. A finish in its last minute has had one pass on
    /// the board and no second one is coming, so the row the runner was on
    /// is filed from that pass alone when its segment column, the row
    /// recorded above it and the total as last read say the same thing:
    /// the row above's cumulative plus the segment is where the total
    /// stands, a few seconds either way. A row still being run shows its
    /// comparison, and that sum lands well ahead of the total or on it
    /// only in the last seconds of a game run to the second. That is the
    /// ordered board's rule: the runner's row is what says which row it
    /// could be. A board without an order (an Arcathlon) has its own,
    /// `last_pass_finish`.
    ///
    /// At a hand-over to a new run of the race this files nothing: by then
    /// the tracker has watched passes of the new run's low clock, and every
    /// row's sum stands far ahead of that total.
    pub fn close(&mut self, at_ms: i64) -> Vec<Completion> {
        let mut out = Vec::new();
        if !self.ordered() {
            return self.last_pass_finish("the broadcast has ended");
        }
        let Some(total) = self.total_ms.or(self.last_total_ms) else {
            return out;
        };
        for i in 0..self.slots.len() {
            if self.slots[i].recorded.is_some() || i % 2 == 1 || self.runner.is_some_and(|r| i > r)
            {
                continue;
            }
            let Some(prev) = self.slots[..i].iter().rev().find_map(|s| s.recorded) else {
                continue;
            };
            // The segment held from the last pass, where the row gave no vote
            // for being the row being run (the pass a game finishes on reads
            // its final delta, which moved), or else the row's latest segment
            // reading that is not beside its comparison.
            let baseline = self.slots[i].baseline_value();
            let latest = self.slots[i]
                .segment_votes
                .iter()
                .filter(|((c, _), _)| !baseline.is_some_and(|b| same_time(b, *c)))
                .max_by_key(|(_, v)| v.last_ms)
                .map(|((_, s), _)| *s);
            let Some(seg) = self.slots[i].held_segment_ms.or(latest) else {
                continue;
            };
            let sum = prev + seg;
            if sum > total + CLOSE_AHEAD_MS || sum + AHEAD_OF_TOTAL_MS < total {
                continue;
            }
            // The board's last row ends the event and the total stops on it,
            // so the total is that row's cumulative when it stands past the
            // sum (the transition row above may have gone unrecorded); any
            // other row's total goes on running and the sum is the better
            // word.
            let cum = if i + 1 == self.slots.len() {
                total.max(sum)
            } else {
                sum
            };
            let Some(read) = self.slots[i].name().map(str::to_string) else {
                continue;
            };
            let canonical = self.roster_game(i);
            let unmatched = canonical.is_none();
            let game = canonical.unwrap_or_else(|| read.clone());
            if self.floors.get(&game).is_some_and(|floor| seg < *floor) {
                continue;
            }
            if unmatched {
                self.unmatched += 1;
            }
            let as_read = (game != read).then_some(read);
            self.slots[i].recorded = Some(cum);
            self.slots[i].recorded_at_ms = Some(at_ms);
            self.known.push(cum);
            info!(
                "marathon row {}: {} finished in {} on the board's last pass; filed at the broadcast's end (total {})",
                i + 1,
                game,
                crate::timeparse::format_ms_seconds(seg),
                crate::timeparse::format_ms_seconds(total)
            );
            out.push(Completion {
                slot: i,
                game,
                as_read,
                unmatched,
                category: self.category.clone(),
                segment_ms: seg,
                cumulative_ms: cum,
                started_at_ms: at_ms - seg,
                ended_at_ms: at_ms,
                segment_derived: false,
                backfilled: false,
            });
        }
        out
    }

    /// Has the board been put back to its comparisons? When a run is over
    /// he resets the splits, and every row he played shows the time to beat
    /// again. Told by the rows this tracker filed: at least [`RESET_ROWS`]
    /// of them, each filed at a time that is not its comparison, read
    /// exactly their comparison on this pass, and not one still reads what
    /// it was filed at. One row doing that is a digit slipped; a finished
    /// row keeps its time, so two at once with none holding is the board
    /// itself. Never on an ordered board, whose rows are placed and judged
    /// by where the runner is.
    fn board_reset(&self, rows: &[BoardRow], alignment: &[Option<usize>]) -> bool {
        if self.rosters.any_ordered() {
            return false;
        }
        let (mut back, mut still) = (0, 0);
        for (row, slot) in rows.iter().zip(alignment.iter()) {
            let Some(s) = slot.and_then(|i| self.slots.get(i)) else {
                continue;
            };
            let (Some(filed), Baseline::Was(was)) = (s.recorded, s.baseline) else {
                continue;
            };
            if (filed - was).abs() <= SEGMENT_SLACK_MS {
                continue;
            }
            match read_cells(row).cumulative_ms {
                Some(c) if c == was => back += 1,
                Some(c) if (c - filed).abs() <= SEGMENT_SLACK_MS => still += 1,
                _ => {}
            }
        }
        back >= RESET_ROWS && still == 0
    }

    /// A finish the board showed on its last pass and never again: filed
    /// from that one pass, when three readings that have nothing to do with
    /// each other say the same thing.
    ///
    /// Every completion is held to two passes a good minute apart, because
    /// one pass in a few damages a digit. The event's last game cannot
    /// always meet that. He finishes, and within the minute the splits are
    /// reset or the scene changes: on 2946322488 TMNT read 22:48 / 4:30:42
    /// on one pass and the next showed the comparisons again; on
    /// 2925072423 it read 24:45 / 4:30:23 on one pass and the next was
    /// another game's pane. Nine rows recorded of ten, both days, with the
    /// tenth on the board.
    ///
    /// So when the board is gone (reset: `board_reset`; let go for another
    /// board; the broadcast over: `close`), a row not yet filed is filed
    /// from its last reading where all of this holds:
    ///
    /// - that reading is the last the row's cumulative column gave, and the
    ///   row above has not been read since either: the board's last pass,
    ///   not a reading it later took back;
    /// - the row above is filed, and the row's segment column on that pass
    ///   is its cumulative less the row above's, to the second: the board's
    ///   own equation, which a digit slipped in either column breaks, and a
    ///   row still being run does not satisfy (it shows its comparison,
    ///   measured from the comparison above, or nothing);
    /// - the marathon total as read on that pass stands at the cumulative:
    ///   not more than a few seconds short of it, and not three minutes
    ///   past it.
    ///
    /// One misread pass cannot mint a row this way: it would have to
    /// misread two columns so that they cancel, on the pass the timer says
    /// a game ended. The first row has no row above and is never filed
    /// here. Ordered boards (the race) have their own rule in `close`, and
    /// an entry that may be one is left to it.
    pub fn last_pass_finish(&mut self, why: &str) -> Vec<Completion> {
        let mut out = Vec::new();
        if self.rosters.any_ordered() {
            return out;
        }
        for i in 1..self.slots.len() {
            let slot = &self.slots[i];
            if slot.recorded.is_some() {
                continue;
            }
            let Some(read_at) = slot.last_cum_ms else {
                continue;
            };
            if self.slots[i - 1].last_cum_ms.is_some_and(|t| t > read_at) {
                continue;
            }
            let Some(cum) = slot
                .cumulative_votes
                .iter()
                .filter(|(_, v)| v.last_ms == read_at)
                .map(|(c, _)| *c)
                .max()
            else {
                continue;
            };
            let Some(seg) = slot
                .segment_votes
                .iter()
                .filter(|((c, _), v)| *c == cum && v.last_ms == read_at)
                .map(|((_, s), _)| *s)
                .max()
            else {
                continue;
            };
            let (Some(above), Some(total)) = (self.slots[i - 1].recorded, slot.last_cum_total_ms)
            else {
                continue;
            };
            if cum <= above
                || (cum - above - seg).abs() > LAST_PASS_SLACK_MS
                || cum > total + CLOSE_AHEAD_MS
                || cum + JUST_NOW_MS < total
                || !self.coherent(i, cum)
                || self.already_filed(i, cum, 1_000)
            {
                continue;
            }
            let Some(read) = self.slots[i].name().map(str::to_string) else {
                continue;
            };
            let canonical = self.roster_game(i);
            let unmatched = canonical.is_none();
            let game = canonical.unwrap_or_else(|| read.clone());
            if self.floors.get(&game).is_some_and(|floor| seg < *floor) {
                self.refuse(i);
                continue;
            }
            if unmatched {
                self.unmatched += 1;
            }
            let as_read = (game != read).then_some(read);
            self.slots[i].recorded = Some(cum);
            self.slots[i].recorded_at_ms = Some(read_at);
            self.known.push(cum);
            self.filed_max = Some(self.filed_max.map_or(cum, |m| m.max(cum)));
            info!(
                "marathon row {}: {} finished in {} at {} on the board's last pass (row above {}, total {}); filed from that pass: {why}",
                i + 1,
                game,
                crate::timeparse::format_ms_seconds(seg),
                crate::timeparse::format_ms_seconds(cum),
                crate::timeparse::format_ms_seconds(above),
                crate::timeparse::format_ms_seconds(total)
            );
            out.push(Completion {
                slot: i,
                game,
                as_read,
                unmatched,
                category: self.category.clone(),
                segment_ms: seg,
                cumulative_ms: cum,
                started_at_ms: read_at - seg,
                ended_at_ms: read_at,
                segment_derived: false,
                backfilled: false,
            });
        }
        out
    }

    /// Why a row is or is not filed, pass by pass, for a row named by
    /// `NG_MARATHON_TRACE` (a substring of the row's name as read, or "all"):
    /// every cumulative the row has voted for and each guard's answer. For
    /// the audit harness over a board log — the questions "why was this
    /// game never filed" and "which guard refused it" have no other answer.
    /// Every guard [`harvest`](Self::harvest) holds a candidate to is here,
    /// asked the way harvest asks it (the total a stopped clock ended on
    /// standing in for a missing one), and nothing here changes the
    /// tracker: `segment_for` counts its own calls and is not asked.
    fn trace(&self, i: usize, at_ms: i64, total_ms: Option<i64>) {
        static WANT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let Some(want) = WANT.get_or_init(|| std::env::var("NG_MARATHON_TRACE").ok()) else {
            return;
        };
        let name = self.slots[i].name().unwrap_or("?");
        let by_index = want.parse::<usize>().ok() == Some(i);
        if want != "all" && !by_index && !name.contains(want.as_str()) {
            return;
        }
        if !by_index
            && self.slots[i].cumulative_votes.is_empty()
            && self.slots[i].baseline_votes.is_empty()
        {
            return;
        }
        let mut basis: Vec<(Option<i64>, u32)> = self.slots[i]
            .baseline_votes
            .iter()
            .map(|(b, v)| (b.map(|x| x / 1000), v.count))
            .collect();
        basis.sort();
        eprintln!(
            "trace slot {i} {name:?} at {} runner {:?} recorded {:?} baseline {:?} baseline_votes {:?} under_runner={}",
            at_ms / 1000,
            self.runner,
            self.slots[i].recorded.map(|r| r / 1000),
            self.slots[i].baseline,
            basis,
            // Harvest's first refusal: a row under the runner's that still
            // carries a comparison is not looked at, whatever follows says.
            self.runner.is_some_and(|r| i > r) && matches!(self.slots[i].baseline, Baseline::Was(_))
        );
        let mut votes: Vec<(&i64, &Vote)> = self.slots[i].cumulative_votes.iter().collect();
        votes.sort_by_key(|(c, _)| **c);
        for (c, v) in votes {
            eprintln!(
                "trace slot {i} {name:?} at {} total {:?} baseline {:?}: cum {} x{} spread {}s settled={} coherent={} denies={} total_agrees={} vouches={} first_row={} anchored={} ahead_of_total={} arithmetic={} one_digit={} segs={:?}",
                at_ms / 1000,
                total_ms.map(|t| t / 1000),
                self.slots[i].baseline,
                c / 1000,
                v.count,
                v.spread_ms() / 1000,
                settled(v),
                self.coherent(i, *c),
                self.segment_denies(i, *c),
                self.total_agrees(i, *c, total_ms.or(self.ended_on(*c))),
                self.board_vouches(i, *c),
                self.first_row_watched(i, *c, total_ms),
                self.anchored_by_a_finish(i),
                total_ms.is_some_and(|t| *c > t + AHEAD_OF_TOTAL_MS),
                self.arithmetic_backs(i, *c),
                self.slots[i].one_digit_from_baseline(*c),
                self.slots[i]
                    .segment_votes
                    .iter()
                    .filter(|((cc, _), _)| cc == c)
                    .map(|((_, s), sv)| (s / 1000, sv.count))
                    .collect::<Vec<_>>(),
            );
        }
    }

    /// Rows the board has already answered for. A recorded row with a
    /// settled segment beside it fixes the row above it: that row ended at
    /// the recorded cumulative less the segment. So a game whose own
    /// cumulative column never reads twice the same way ("1:38:25",
    /// "1:35:28", "1:35:25" on successive passes at 480p) is filed from the
    /// row under it, whose "0:41 / 1:36:07" read the same on every pass.
    ///
    /// Bottom up, so one well-read row low on the board answers for every
    /// unrecorded row above it in turn. A derived cumulative is held to the
    /// same order as any other, between the rows recorded either side; the
    /// segment is the row's own column where that agrees with the arithmetic
    /// to within `DERIVED_SLACK_MS`, and the arithmetic where it does not
    /// and the row above is recorded too.
    fn backfill(&mut self, at_ms: i64) -> Vec<Completion> {
        let mut out = Vec::new();
        for i in (0..self.slots.len().saturating_sub(1)).rev() {
            // A row this tracker first saw EMPTY, or one that arrived with
            // its comparison and that the runner has since gone past. A row
            // already carrying a time when the board first appeared was
            // finished before the bot looked, and is not recorded (the rule
            // every replay starts at second 0 for); on a comparison board
            // every row arrives carrying the previous run's time, and the
            // one he has played since is told from the comparison by the
            // runner's row having moved below it — and, below, by the row
            // under it saying it ended somewhere other than that comparison
            // (Jaws 2026-09-29: its cumulative read seven ways and never
            // right, 11:38 in its segment column on every pass, and the
            // transition under it 0:30 / 3:51:41 on ten).
            if self.slots[i].recorded.is_some() {
                continue;
            }
            let passed = self.slots[i]
                .passed_ms
                .is_some_and(|p| at_ms - p >= BACKFILL_PATIENCE_MS);
            let arrived = match self.slots[i].baseline {
                Baseline::Empty => false,
                Baseline::Was(_) if passed => true,
                _ => continue,
            };
            let Some(below_cum) = self.slots[i + 1].recorded else {
                continue;
            };
            // The row below's segment column, whatever cumulative it was read
            // beside: a row filed from below itself carries a derived
            // cumulative no vote was cast for. A category row's column, when
            // its votes went with the runner standing on the row above it
            // (`under`), is the fixed transition its comparison showed.
            let below_seg = self.slots[i + 1].best_segment(below_cum).or_else(|| {
                (self.ordered() && (i + 1) % 2 == 1)
                    .then_some(self.slots[i + 1].baseline_segment_ms)
                    .flatten()
            });
            let Some(below_seg) = below_seg else {
                continue;
            };
            let derived = below_cum - below_seg;
            // A row that arrived with its comparison and has since settled on
            // the very cumulative the row below derives is `harvest`'s to
            // file, with the segment column read beside it (Double Dragon II
            // at 34:40, its column split 24:31 / 24:11 / 24:21: the reading
            // the arithmetic agrees with is the one to file, and the guards
            // are still weighing it). One settled somewhere else is the
            // misreading the row below has just given the lie to.
            // A category row carries no completion, so filing it by
            // derivation costs nothing even where harvest could have: its
            // arithmetic may be impossible while the game row above still
            // shows a comparison ahead of the clock.
            let category = self.ordered() && i % 2 == 1;
            if arrived
                && !category
                && self.slots[i]
                    .cumulative_votes
                    .iter()
                    .any(|(c, v)| settled(v) && (c - derived).abs() <= 1000)
            {
                continue;
            }
            // The row's own column, where it read within a second of the
            // arithmetic: the board prints each time rounded, so a difference
            // of two of them is out by a second half the time, and a row
            // whose own cumulative was read is filed at what it read (Pac-Mania
            // 11:29 on 44 passes, 11:30 by the row below less its 0:30).
            let cum = self.slots[i]
                .cumulative_votes
                .keys()
                .copied()
                .chain(self.slots[i].baseline_value())
                .filter(|c| (c - derived).abs() <= 1000)
                .min_by_key(|c| ((c - derived).abs(), *c))
                .unwrap_or(derived);
            if cum <= 0 || !self.coherent(i, cum) {
                continue;
            }
            // A split he skipped keeps its comparison and then prints
            // nothing: there is no time to file, and the row under it spans
            // both games.
            if self.slots[i].blank_passes >= SKIPPED_PASSES {
                continue;
            }
            let ended_at_ms = self.slots[i + 1].recorded_at_ms.unwrap_or(at_ms) - below_seg;
            // Within the second: a row this bot recorded before it restarted,
            // derived here from the row below rather than read.
            if self.already_filed(i, cum, 1000) {
                self.slots[i].recorded = Some(cum);
                self.slots[i].recorded_at_ms = Some(ended_at_ms);
                continue;
            }
            // On an ordered board the odd slots are the category rows by
            // construction, named or not (as in `harvest`).
            if self.ordered() && i % 2 == 1 {
                self.slots[i].recorded = Some(cum);
                self.slots[i].recorded_at_ms = Some(ended_at_ms);
                self.known.push(cum);
                continue;
            }
            let Some(read) = self.slots[i].name().map(str::to_string) else {
                continue;
            };
            if self.canonical(i).is_none() && bracketed(&read) {
                self.slots[i].recorded = Some(cum);
                self.slots[i].recorded_at_ms = Some(ended_at_ms);
                self.known.push(cum);
                continue;
            }
            let column = self.slots[i].best_segment(cum);
            let (segment_ms, derived) = match (column, self.expected_segment(i, cum)) {
                (_, Expect::Impossible) => continue,
                (Some(s), Expect::Segment(exp)) if (s - exp).abs() <= DERIVED_SLACK_MS => {
                    (s, false)
                }
                (_, Expect::Segment(exp)) => (exp, true),
                (Some(s), Expect::Unanchored) => (s, false),
                (None, Expect::Unanchored) => continue,
            };
            let canonical = self.roster_game(i);
            let unmatched = canonical.is_none();
            let game = canonical.unwrap_or_else(|| read.clone());
            if self
                .floors
                .get(&game)
                .is_some_and(|floor| segment_ms < *floor)
            {
                self.refuse(i);
                continue;
            }
            if unmatched {
                self.unmatched += 1;
            }
            let as_read = (game != read).then_some(read);
            self.slots[i].recorded = Some(cum);
            self.slots[i].recorded_at_ms = Some(ended_at_ms);
            self.known.push(cum);
            out.push(Completion {
                slot: i,
                game,
                as_read,
                unmatched,
                category: self.category.clone(),
                segment_ms,
                cumulative_ms: cum,
                started_at_ms: ended_at_ms - segment_ms,
                ended_at_ms,
                segment_derived: derived,
                backfilled: true,
            });
        }
        out
    }

    /// What the segment column may read for a candidate and still agree
    /// with the board's arithmetic: the difference from the row above (see
    /// `expected_segment`), and the difference from the last row this
    /// tracker RECORDED above it when that is another number. The second is
    /// a split he skipped: the row keeps its comparison and then shows
    /// nothing, and the next row's segment spans both games (Monster Party
    /// skipped, Parallel World's row reading 27:10 at 2:17:45, which is
    /// 1:50:34 plus 27:11).
    fn expectations(&self, i: usize, cum: i64) -> Vec<i64> {
        let mut out = Vec::new();
        if let Expect::Segment(e) = self.expected_segment(i, cum) {
            out.push(e);
        }
        if let Some(rec) = self.slots[..i].iter().rev().find_map(|s| s.recorded) {
            let span = cum - rec;
            if span > 0 && !out.iter().any(|e| (e - span).abs() <= SEGMENT_SLACK_MS) {
                out.push(span);
            }
        }
        out
    }

    fn agrees(&self, i: usize, cum: i64, seg: i64) -> bool {
        self.agrees_within(i, cum, seg, SEGMENT_SLACK_MS)
    }

    fn agrees_within(&self, i: usize, cum: i64, seg: i64, slack: i64) -> bool {
        self.expectations(i, cum)
            .iter()
            .any(|e| (seg - e).abs() <= slack)
    }

    /// The run's time. The row's own segment column says it; the difference
    /// between this row's cumulative and the previous game's says it too,
    /// because the marathon total pauses between games and so the columns are
    /// exactly consistent. Where they agree there is nothing to decide; where
    /// they do not, the segment column is being misread ("0:30" for "50:30"
    /// was measured on a live board) and another pass usually settles it.
    /// Returns None while it is worth waiting, and the difference with
    /// `derived` set once it is not.
    fn segment_for(&mut self, i: usize, cum: i64) -> Option<(i64, bool)> {
        // A segment longer than the cumulative it is part of is not a
        // reading of this row at all — a real board came back with 46:44
        // beside a cumulative of 12:45.
        let expected = self.expected_segment(i, cum);
        let exp = match expected {
            Expect::Segment(e) => Some(e),
            _ => None,
        };
        let votes = || {
            self.slots[i]
                .segment_votes
                .iter()
                .filter(|((c, s), _)| *c == cum && *s <= cum)
        };
        // The reading the arithmetic agrees with, before the most voted: at
        // 480p a "13:14" reads "13:24" and "13:34" as often as itself, and
        // between readings tied on votes the row above says which is right.
        let voted = votes()
            .filter(|((_, s), _)| exp.is_some() && self.agrees(i, cum, *s))
            // Ties on votes go to the larger reading, so two replays of one
            // log agree to the second (a HashMap order decided them).
            .max_by_key(|((_, s), v)| (v.count, *s))
            .or_else(|| votes().max_by_key(|((_, s), v)| (v.count, *s)))
            .map(|((_, s), v)| (*s, *v));
        match (voted, expected) {
            // The board's arithmetic ruled the candidate out. Never take the
            // segment column for it: "no previous game to check against" and
            // "the previous game ended after this one" are opposite answers,
            // and reading them as one is what let a segment column be
            // recorded as a cumulative.
            (_, Expect::Impossible) => None,
            (Some((seg, v)), Expect::Segment(exp)) => {
                if self.agrees(i, cum, seg) {
                    Some((seg, false))
                } else {
                    self.slots[i].segment_waits += 1;
                    (self.slots[i].segment_waits >= SEGMENT_PATIENCE && v.count >= AGREE)
                        .then_some((exp, true))
                }
            }
            // No previous game to check against: take the column as read,
            // once two passes agree on it.
            (Some((seg, v)), Expect::Unanchored) => (v.count >= AGREE).then_some((seg, false)),
            // The segment column never read; the cumulatives still say what
            // the run took.
            (None, Expect::Segment(exp)) => {
                self.slots[i].segment_waits += 1;
                (self.slots[i].segment_waits >= SEGMENT_PATIENCE).then_some((exp, true))
            }
            (None, Expect::Unanchored) => None,
        }
    }

    /// Is this board an event run in a fixed order (see `align_ordered`)?
    fn ordered(&self) -> bool {
        self.roster.is_some_and(|e| self.rosters.ordered(e))
    }

    /// Does the board's own arithmetic vouch for a candidate the marathon
    /// total has left far behind? It does when the row above this one is one
    /// THIS tracker watched finish and the candidate comes after it: the
    /// completion continues a chain the tracker built, which is what a game
    /// confirmed a few passes late looks like — the pane can go unreadable
    /// for minutes, and the fixtures hold completions recorded 490 s after
    /// the fact. A number read off the wrong column has no such chain: on a
    /// mid-event join nothing above the row is recorded, and that is exactly
    /// where a segment column was taken for a cumulative.
    fn arithmetic_backs(&self, i: usize, cum: i64) -> bool {
        matches!(self.expected_segment(i, cum), Expect::Segment(_))
    }

    /// Does the marathon total put the runner at this cumulative?
    ///
    /// At the moment a game ends the two are the same number, and the total
    /// then sits there while he draws and sets up the next one. A comparison
    /// time he has not reached is minutes AHEAD of it; a game that ended
    /// before the bot looked is minutes BEHIND it — the case that needs the
    /// lower bound is joining an event mid-way, where nothing above the row is
    /// recorded and so nothing else constrains a number read off the wrong
    /// column: VOD 2827296024's Cowboy Kid row prints "-2.35", "28:03",
    /// "1:38:23", the pane loses the minus on many passes, and 28:03 — the
    /// SEGMENT column — was recorded as a cumulative with 2.35 s as the game's
    /// time while the total stood at 3:57:30. Where the tracker has watched
    /// the row above finish, that chain constrains it instead.
    ///
    /// No total, no opinion. The total is the only witness that can speak for
    /// a row the board's arithmetic cannot reach, and an unread one says
    /// nothing rather than yes: measured on the one broadcast whose timer read
    /// on 8% of frames, where an unchecked candidate recorded a row's
    /// comparison time (2:42:48) eight minutes into the day.
    fn total_agrees(&self, i: usize, cum: i64, total_ms: Option<i64>) -> bool {
        let Some(total) = total_ms else {
            return false;
        };
        cum <= total + AHEAD_OF_TOTAL_MS
            && (cum + JUST_NOW_MS >= total || self.arithmetic_backs(i, cum))
    }

    /// Does the board speak for a candidate on its own, with the marathon
    /// total left out of it?
    ///
    /// A cumulative board is one equation per row: this row's cumulative is
    /// the row above's plus this row's segment, and the board prints both
    /// sides. So when the row above is anchored — a cumulative THIS tracker
    /// watched it reach, or on an ordered board the settled comparison of a
    /// row that never changed, behind the clock (`expected_segment`) — and
    /// the candidate's own segment column is that difference to
    /// the second, the candidate is not a number read off the wrong column or
    /// a digit slipped in the cumulative: it continues a chain the tracker
    /// built, and the row's other column agrees. Both columns would have to be
    /// damaged in exactly compensating ways to fake it, on two passes a minute
    /// apart, which is not what OCR damage looks like.
    ///
    /// That matters because the marathon total is a reading too, and it fails
    /// the way readings fail. When the big timer goes illegible tesseract does
    /// not stop answering — it parses the wreckage into numbers, minutes or
    /// hours from the truth and different every frame — and a total like that
    /// vetoes every completion of the rest of the day. The board is the better
    /// witness there: it is static text, cumulative, and it keeps a finished
    /// row's time for the rest of the event.
    ///
    /// The first row is deliberately not covered. `expected_segment` answers
    /// `cum` for it, since the marathon starts at zero, and the segment column
    /// of a first row prints exactly that — so the equation is vacuously true
    /// and says nothing. There the total is the only witness there is.
    fn board_vouches(&self, i: usize, cum: i64) -> bool {
        if i == 0 {
            return false;
        }
        if !matches!(self.expected_segment(i, cum), Expect::Segment(_)) {
            return false;
        }
        // Two readings of the segment column, the same standard the cumulative
        // itself is held to. `segment_for` will take a single reading that
        // agrees with the arithmetic, because by then the completion is
        // already believed and only its time is in question; here the
        // completion is what is in question, so one reading is not enough.
        self.slots[i]
            .segment_votes
            .iter()
            .any(|((c, s), v)| *c == cum && settled(v) && self.agrees(i, cum, *s))
    }

    /// Does the row's own segment column rule a candidate out?
    ///
    /// The mirror of [`Marathon::board_vouches`], and the reason that one can
    /// be trusted: where the tracker has watched the row above finish, this
    /// row's two columns are one equation, and a candidate that fails it is
    /// wrong in one column or the other. Which one is decided the way
    /// everything else here is decided — by what the board has said over
    /// minutes. A segment column read the same way [`AGREE`] times over
    /// [`AGREE_SPREAD_MS`] is not the one being misread, so the cumulative
    /// beside it is, and the candidate is refused; a segment column that has
    /// not settled is left to [`Marathon::segment_for`], which waits for it
    /// and then takes the arithmetic's answer.
    ///
    /// Measured: one row's comparison time 3:29:00 came back "3:20:00" on
    /// odd passes all day, and two of them fell a minute apart while the
    /// marathon total was sweeping through 3:20 — enough for every other
    /// guard. Its segment column read 20:34 throughout, where the arithmetic
    /// wanted 16:16. The row really finished two hours later at 3:24:57, and
    /// printed the 21:12 the arithmetic wanted then.
    fn segment_denies(&self, i: usize, cum: i64) -> bool {
        // The first row is left out, exactly as `board_vouches` leaves it
        // out: there the arithmetic says only that the segment is the
        // cumulative, which is true of a board whose top row is the event's
        // first game and false of one whose top row is not — a pane crop
        // that starts a row down, an alignment that has slipped. The
        // equation is too weak to vouch with and too weak to refuse with.
        if i == 0 {
            return false;
        }
        if !matches!(self.expected_segment(i, cum), Expect::Segment(_)) {
            return false;
        }
        // Refused only by a column no settled reading of which agrees with
        // the arithmetic — the comparison-time case, "20:34 throughout"
        // where 16:16 was wanted. At 480p the column splits ("13:14" on four
        // passes, "12:14" on five, "11:14" on twelve; "13:16" on six against
        // "11:16" on two), and a settled minority, or even a majority, that
        // disagrees does not refuse a row whose cumulative is right:
        // `segment_for` waits its patience out and files the arithmetic's
        // value.
        let mut agrees = false;
        let mut disagrees = false;
        for ((c, s), v) in &self.slots[i].segment_votes {
            if *c == cum && *s <= cum && settled(v) {
                if self.agrees_within(i, cum, *s, DENY_SLACK_MS) {
                    agrees = true;
                } else {
                    disagrees = true;
                }
            }
        }
        disagrees && !agrees
    }

    /// Does a candidate cumulative sit where the board says it must? The
    /// games run in order down the board and each row's cumulative includes
    /// every row above it, so a candidate has to fall between the rows
    /// already recorded either side of it. A reading that does not is cells
    /// read off the wrong row, or a number damaged past recognition.
    ///
    /// With one asymmetry, which is what stops a completion recorded in
    /// error from taking a real one down with it. A row recorded BELOW this
    /// one, at a time earlier than this candidate, contradicts it — and one
    /// of the two is wrong. Where the board's own arithmetic vouches for the
    /// candidate, the row below is the one to doubt: the chain is the row
    /// above's anchor (`board_vouches`), plus this row's own segment
    /// column, two columns of static text agreeing to the second. Nothing
    /// checked the row below in the same way.
    ///
    /// Measured: one board's last row printed a comparison time of 3:24:31
    /// for a game the runner never played, it was recorded, and Rockin'
    /// Kats' genuine 3:29:56 on the row ABOVE it was then refused for the
    /// rest of the event — nine games played, one fabricated, one lost, and
    /// a count of nine hiding both.
    fn coherent(&self, i: usize, cum: i64) -> bool {
        let vouched = self.board_vouches(i, cum);
        !self
            .slots
            .iter()
            .enumerate()
            .any(|(j, s)| match s.recorded {
                Some(other) if j < i => other >= cum,
                Some(other) if j > i => other <= cum && !vouched,
                _ => false,
            })
    }

    /// What the row's segment must be if the previous game's cumulative is
    /// settled: the first row's segment is its cumulative, since the marathon
    /// total starts at zero.
    fn expected_segment(&self, i: usize, cum: i64) -> Expect {
        // On an ordered board the row above a row that has changed is a
        // finished row (the games run in order), so its settled baseline is
        // a real cumulative and anchors the arithmetic where nothing
        // recorded does. A candidate is always a change from its own row's
        // baseline, so the row above is never the unrun comparison of an
        // unrun row. After a restart every row above the runner is such a
        // baseline, and without this the next completion has only the
        // total's three-minute window, which a cumulative read three ways in
        // three minutes misses.
        // The row above, past any row the board has shown blank for three
        // passes: a split he skipped keeps its comparison and prints
        // nothing, and the row under it is measured from the row above it.
        let above = (0..i)
            .rev()
            .find(|j| self.slots[*j].blank_passes < SKIPPED_PASSES);
        let prev = match (i, above) {
            (0, _) => 0,
            (_, None) => return Expect::Unanchored,
            (_, Some(j)) => match self.slots[j].settled_cumulative().or_else(|| {
                // Only a row that has never CHANGED since (a row that has
                // shown another time since its baseline finished after the
                // tracker looked, and its baseline was its comparison), and
                // only a baseline BEHIND the clock (the caller's monotone
                // clock, extrapolated over a pass the timer did not read):
                // one ahead of it is the comparison of a row not yet
                // reached, and vouches for the previous run's time on the
                // row below (Faria's 2:01:38 with the clock at 1:50 for
                // Monster Party's 2:15:10).
                (self.ordered() && !self.slots[j].cumulative_votes.values().any(settled))
                    .then(|| self.slots[j].baseline_value())
                    .flatten()
                    .filter(|b| {
                        self.total_ms
                            .is_some_and(|total| *b <= total + AHEAD_OF_TOTAL_MS)
                    })
                    // And past every row recorded above it: the board's
                    // cumulatives only grow, so a baseline under a recorded
                    // cumulative is a misreading that settled, not a time.
                    .filter(|b| {
                        self.slots[..j]
                            .iter()
                            .rev()
                            .find_map(|s| s.recorded)
                            .is_none_or(|r| *b > r)
                    })
            }) {
                Some(p) => p,
                None => return Expect::Unanchored,
            },
        };
        match cum > prev {
            true => Expect::Segment(cum - prev),
            false => Expect::Impossible,
        }
    }

    /// Which slot each row of this pass belongs to.
    ///
    /// A board is not scrolled — the ten rows are all on screen — so position
    /// from the top is the answer whenever the names bear it out, and the
    /// names are what catch a row that went unread in the MIDDLE, since every
    /// row under it has moved up one and lands on somebody else's game.
    ///
    /// A pass with fewer rows than the board has is therefore not
    /// automatically a shift: the pane's bottom edge picks up a line of the
    /// text under it now and then (one pass of a real broadcast returned
    /// eleven rows, the last of them "all"), and after that every honest
    /// ten-row pass is one short of the slots. Reading those as name-anchors
    /// only cost that broadcast six games for two hours, because the "???"
    /// rows carry no name to anchor. So position is tried either way, and
    /// where the pass is short it has to be positively supported by a row
    /// whose name is the game its slot has been carrying.
    ///
    /// Returns the placing, and the slots a row has MOVED away from (see
    /// `by_name`): those are cleared before the pass is filed.
    fn align(&self, rows: &[BoardRow]) -> (Vec<Option<usize>>, Vec<usize>) {
        if rows.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if let Some(event) = self.roster.filter(|e| self.rosters.ordered(*e)) {
            return (self.align_ordered(rows, event), Vec::new());
        }
        // A board that may yet turn out to be an ordered event is not placed
        // by position while it is unidentified: a first pass that put the
        // pinned last row on the window's tenth slot left its name there,
        // and a category row later placed on that slot by the roster was
        // filed under it. The names take a pass or two to identify the
        // event, and a row loses nothing by waiting for them.
        if self.roster.is_none() && self.rosters.any_ordered() {
            return (vec![None; rows.len()], Vec::new());
        }
        let positional: Vec<Option<usize>> = (0..rows.len()).map(Some).collect();
        let ok = !self.shifted(rows)
            && (rows.len() >= self.slots.len() || self.supports(rows, &positional));
        if ok {
            return (positional, Vec::new());
        }
        self.by_name(rows)
    }

    /// The race board: the event's games in the roster's own order, two rows
    /// each, in a window that scrolls with the last row pinned under it. A
    /// row's slot is its game's place in that order — the game's row at 2k,
    /// the bracketed category row under it at 2k + 1 — worked out from the
    /// names on THIS pass, one game per row, and never from where the row
    /// sits in the window. No scroll to follow and no stale slot to clear:
    /// the pinned last row is the last game and sits at 2(n − 1) from the
    /// first pass to the last. Placed by the window instead, the pinned row
    /// moved slots each time the board scrolled and left its name on a slot
    /// a nameless transition row was then filed under, and a transition row
    /// that never got a slot put the arithmetic of the rows either side off
    /// by exactly its length.
    ///
    /// Rows the names do not place — a bracketed row, a row whose name did
    /// not read — take the slot between the placed rows either side where
    /// those sit as far apart as the rows between them say; the rows above
    /// the first placed one count back from it; and a bracketed row directly
    /// under a placed game is its category row.
    fn align_ordered(&self, rows: &[BoardRow], event: usize) -> Vec<Option<usize>> {
        let names: Vec<Option<String>> = rows
            .iter()
            .map(|r| r.name.as_deref().and_then(clean_name))
            .collect();
        let reads: Vec<Option<&str>> = names.iter().map(Option::as_deref).collect();
        let mut out: Vec<Option<usize>> = self
            .rosters
            .assign(Some(event), &reads)
            .into_iter()
            .map(|n| {
                n.and_then(|n| self.rosters.position(event, n))
                    .map(|k| 2 * k)
            })
            .collect();
        let bracketed = |i: usize| names[i].as_deref().is_some_and(bracketed);
        let placed: Vec<(usize, usize)> = out
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.map(|j| (i, j)))
            .collect();
        if let Some(&(a, ja)) = placed.first() {
            for i in (0..a).rev() {
                let back = a - i;
                if back > ja {
                    break;
                }
                out[i] = Some(ja - back);
            }
        }
        for w in placed.windows(2) {
            let ((a, ja), (b, jb)) = (w[0], w[1]);
            // Checked: a garbled bracketed row placed on a distant game slot
            // can sit out of order, and the difference underflowed (a panic in
            // a debug build on 2026-09-24-live).
            if jb.checked_sub(ja) == Some(b - a) {
                for (k, slot) in out[a + 1..b].iter_mut().enumerate() {
                    *slot = Some(ja + 1 + k);
                }
            }
        }
        for i in 1..rows.len() {
            if out[i].is_none() && bracketed(i) {
                if let Some(j) = out[i - 1] {
                    if j % 2 == 0 {
                        out[i] = Some(j + 1);
                    }
                }
            }
        }
        out
    }

    /// Have the rows moved up — a row unread higher in the pane pushing every
    /// one under it onto the next game — or is a row simply sitting on a slot
    /// whose name was never read properly?
    ///
    /// A shift says so itself: the row that does not match its own slot
    /// matches one FURTHER DOWN, because that is where its game sits. A slot
    /// that took a bad name off one early pass ("Previous Segment" and worse
    /// come through where the pane's footer meets the last row) also fails to
    /// match, and vetoing the whole pass for it is a trap with no way out —
    /// the row is never placed, so the slot never learns the real name, so
    /// the row is never placed. That cost one broadcast its last three games.
    fn shifted(&self, rows: &[BoardRow]) -> bool {
        rows.iter().enumerate().any(|(i, row)| {
            let Some(read) = row.name.as_deref().and_then(clean_name) else {
                return false;
            };
            let mismatched = self
                .slots
                .get(i)
                .and_then(Slot::name)
                .is_some_and(|here| !game_matches(&read, here));
            mismatched
                && self
                    .slots
                    .iter()
                    .skip(i + 1)
                    .filter_map(Slot::name)
                    .any(|below| game_matches(&read, below))
        })
    }

    /// Does a mapping have at least one row on the slot that has been
    /// carrying that game? Without one, a short pass of unreadable rows would
    /// be laid over the board on nothing but hope.
    ///
    /// Unless no slot has a name at all, which is where a randomized day
    /// starts: he opens one broadcast with the previous event's splits still
    /// loaded, ten rows of "???" over last week's times, and the pane then
    /// shows only the row he is playing. There is nothing to support a
    /// placing with and nothing to contradict it either, and the rows a
    /// short pass does return are the ones that have times, which on this
    /// board are the ones at the top.
    fn supports(&self, rows: &[BoardRow], mapping: &[Option<usize>]) -> bool {
        if self.slots.iter().all(|s| s.name().is_none()) {
            return true;
        }
        rows.iter().zip(mapping).any(|(row, slot)| {
            let Some(i) = slot else { return false };
            let (Some(read), Some(known)) = (
                row.name.as_deref().and_then(clean_name),
                self.slots.get(*i).and_then(Slot::name),
            ) else {
                return false;
            };
            game_matches(&read, known)
        })
    }

    /// Place only the rows whose name names exactly one slot, keeping the
    /// order of the board: an anchor that would put a row above one already
    /// placed higher up is not an anchor at all.
    ///
    /// A board that SCROLLS — the race board shows a window of its forty
    /// rows, two per game, and moves it down as he plays — brings rows into
    /// view the tracker has never seen, and a name that names no slot is
    /// exactly what a new game looks like. They sit under the rows it knows,
    /// in board order, so they continue positionally from the last anchor:
    /// the row under it is the next slot, and the next the one after, new
    /// slots being made where the board has grown. Only where the board HAS
    /// scrolled: the first anchored row sits at least two slots below its
    /// position, one game of this board, which a fixed board never shows. A
    /// row unread in the middle of a fixed board puts the rows under it one
    /// slot down, not two, and continuing under those would give the pane's
    /// footer — read as an eleventh row now and then — a slot of its own,
    /// and a game never played on the record.
    ///
    /// An anchor has to keep the board's spacing: a row anchored to a slot
    /// no further below the previous anchor's than the rows between them
    /// allow is not an anchor. That is the race board's PINNED last row —
    /// "20 - Moon Crystal" sits at the foot of the window whatever scrolls
    /// above it, and the slot it took early and low would otherwise anchor
    /// the bottom of every pass and leave the games scrolling in above it
    /// between anchors, unplaced. It is a row that has moved: it takes the
    /// next slot in the continuation like a new row, and the slot it left,
    /// a placeholder that never had a time, is cleared (`superseded`) so
    /// the row now standing there can take it and the board stays in order.
    /// Continued without that, its stale slot took a bracketed row's
    /// transition time as "Moon Crystal finished in 0:30". Rows with no
    /// legible name end the continuation: nothing is made for them to
    /// inherit later.
    fn by_name(&self, rows: &[BoardRow]) -> (Vec<Option<usize>>, Vec<usize>) {
        let mut out = vec![None; rows.len()];
        let mut superseded: Vec<usize> = Vec::new();
        let claims: Vec<Option<usize>> = rows
            .iter()
            .map(|row| {
                row.name
                    .as_deref()
                    .and_then(clean_name)
                    .and_then(|n| self.unique_slot(&n))
            })
            .collect();
        // A first anchor two slots or more below its row says the board has
        // scrolled, and the rows under it are continued from it below. A row
        // under it that names a slot ABOVE the one it was anchored to says
        // it has not: those slots are still on screen, and the anchor is a
        // row whose name read as part of another game's. 2026-12-18's first
        // row, "Castlevania III" clipped to its numeral and read "Ili", is in
        // "Journey to Silius" two slots down; "Duck Tales" under it named
        // slot 1, and the continuation still put all ten rows two slots
        // down, then four, then six, on slots made for them: three of the
        // ten games were never filed. Such an anchor is set aside and the
        // rows are anchored again without it.
        let mut refused: Vec<usize> = Vec::new();
        let (last, first_offset) = loop {
            out.iter_mut().for_each(|o| *o = None);
            // A slot claimed by two rows identifies neither.
            let mut last: Option<(usize, usize)> = None; // (row, slot)
            let mut first: Option<(usize, usize)> = None;
            for (i, claim) in claims.iter().enumerate() {
                let Some(j) = *claim else { continue };
                if refused.contains(&i) {
                    continue;
                }
                if claims.iter().filter(|c| **c == Some(j)).count() > 1 {
                    continue;
                }
                if let Some((lr, ls)) = last {
                    if j <= ls || j - ls < i - lr {
                        continue;
                    }
                }
                out[i] = Some(j);
                first.get_or_insert((i, j));
                last = Some((i, j));
            }
            let contradicted = first.filter(|(fr, fs)| {
                fs.saturating_sub(*fr) >= 2
                    && claims
                        .iter()
                        .enumerate()
                        .skip(fr + 1)
                        .any(|(i, c)| !refused.contains(&i) && c.is_some_and(|j| j < *fs))
            });
            match contradicted {
                Some((fr, _)) => refused.push(fr),
                None => break (last, first.map(|(i, j)| j.saturating_sub(i))),
            }
        };
        if let (Some((lr, ls)), Some(off)) = (last, first_offset) {
            if off < 2 {
                return (out, superseded);
            }
            for (k, i) in (lr + 1..rows.len()).enumerate() {
                let Some(name) = rows[i].name.as_deref().and_then(clean_name) else {
                    break;
                };
                let slot = ls + 1 + k;
                if let Some(j) = self
                    .slots
                    .iter()
                    .position(|s| s.name().is_some_and(|n| game_matches(&name, n)))
                {
                    if j != slot {
                        superseded.push(j);
                    }
                }
                out[i] = Some(slot);
            }
        }
        (out, superseded)
    }
    /// The one slot whose settled name is this name. An exact reading wins
    /// outright: "Batman" and "Batman: ROTJ" were two of the ten games of one
    /// real event, and fuzzily each name matches both rows.
    fn unique_slot(&self, name: &str) -> Option<usize> {
        let key = |s: &str| crate::board::normalise_title(s);
        let exact: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.name().is_some_and(|n| key(n) == key(name)))
            .map(|(i, _)| i)
            .collect();
        if exact.len() == 1 {
            return Some(exact[0]);
        }
        if !exact.is_empty() {
            return None;
        }
        let close: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.name().is_some_and(|n| game_matches(name, n)))
            .map(|(i, _)| i)
            .collect();
        (close.len() == 1).then(|| close[0])
    }
}

impl Cells {
    /// What this reading says about the row's state: `Some(None)` for a row
    /// with no time of its own, `Some(Some(ms))` for one with a cumulative,
    /// and None when the reading is no evidence either way.
    fn state(&self) -> Option<Option<i64>> {
        match (self.segment_ms, self.cumulative_ms) {
            (_, Some(c)) => Some(Some(c)),
            // A row that read exactly one time gave us the segment column,
            // never the cumulative — assuming otherwise files a game's
            // segment as its total.
            (Some(_), None) => None,
            // Nothing in the columns. That is only "this row has no time"
            // where the columns were actually read: LiveSplit's "-", or a
            // "???" slot not yet drawn. A row that came back with no cells
            // is a row nothing was read off, and the pane's footer leaking
            // in as an extra row is exactly that — "al", "a", "Previous
            // Segment", no cells, landing on the board's last row. Two of
            // those a minute apart settled one real board's last row as
            // having no time, and its comparison time was then recorded as
            // a finished game the runner never played.
            (None, None) => self.blank.then_some(None),
        }
    }
}

/// The row's segment and cumulative: the last two cells, whatever else is in
/// front of them. A completed row of a numbered event prints a signed delta
/// first, and whether the delta clears the threshold varies from pass to
/// pass, so counting from the left is not stable. "-" is LiveSplit's
/// placeholder for a time it has not got and parses as nothing.
/// A row printing a delta beside its times: three cells, or a signed first
/// one. A finished row and the row being run have one; a comparison has
/// nothing to differ from.
fn has_delta(row: &BoardRow) -> bool {
    row.cells.len() >= 3 || row.cells.first().is_some_and(|c| is_signed(c))
}

fn read_cells(row: &BoardRow) -> Cells {
    // A row printing "???" for a game not yet drawn has no time and is not
    // hiding one, whether or not its columns came back. OCR returns the
    // placeholder as "22?", "229", "0?" — never as letters.
    let undrawn = row
        .name
        .as_deref()
        .is_some_and(|n| !n.trim().is_empty() && !n.chars().any(char::is_alphabetic));
    // A signed cell is the delta and never a time column. Taking the last
    // two cells regardless files the SEGMENT as the cumulative whenever the
    // delta reads and the cumulative does not — on one broadcast the last
    // row read "+2:23", "25:16" for three passes running while the game was
    // still going, and 25:16 outvoted the real cumulative when it came.
    let cells: Vec<&String> = row.cells.iter().skip_while(|c| is_delta_cell(c)).collect();
    let n = cells.len();
    if n == 0 {
        return Cells {
            segment_ms: None,
            cumulative_ms: None,
            blank: undrawn,
        };
    }
    if n == 1 {
        return Cells {
            segment_ms: parse_time(cells[0]),
            cumulative_ms: None,
            blank: undrawn,
        };
    }
    Cells {
        segment_ms: parse_time(cells[n - 2]),
        cumulative_ms: parse_time(cells[n - 1]),
        // The columns read, and hold LiveSplit's placeholder rather than a
        // time.
        blank: undrawn || cells.iter().all(|c| parse_time(c).is_none()),
    }
}

/// A cell carrying a sign: "+1:23", "-21.2". LiveSplit's bare "-" placeholder
/// is not one — it stands for a time the board has not got.
fn is_signed(cell: &str) -> bool {
    let t = cell.trim();
    t.len() > 1
        && (t.starts_with('+') || t.starts_with('-'))
        && t[1..].chars().any(|c| c.is_ascii_digit())
}

/// A cell that is the delta and never a time: signed, or a decimal with no
/// colon ("5.4", "21.8", "2.34"), which is the delta with its sign lost —
/// the time columns print whole seconds and never a fraction. Taken for a
/// time, such a cell put a transition's "0:30" in the cumulative column,
/// where the hour carry made it 4:00:30 and it was filed. Only the time
/// columns are read past it; where the runner is (`has_delta`) still asks
/// for a sign, since a stray decimal reads on rows he is nowhere near.
fn is_delta_cell(cell: &str) -> bool {
    let t = cell.trim();
    is_signed(t)
        || (t.len() > 1
            && t.contains('.')
            && !t.contains(':')
            && t.chars().any(|c| c.is_ascii_digit()))
}

/// A row's name with the time column's leftovers taken off it. The delta is
/// coloured and sits between the name and the segment, so when it reads it
/// often lands in the name ("Felix the Cat -21.2", "Ts Blaster Master +6 55")
/// and when the name and a time merge into one word it lands there too. The
/// name is returned as the board prints it — casing, apostrophes and all —
/// because it is what the run is filed under. None when what is left is not
/// a name: "???" reads "22?", "229", "a 22?", and a highlighted row often
/// loses its label to the highlight bar.
pub fn clean_name(raw: &str) -> Option<String> {
    let mut tokens: Vec<&str> = raw.split_whitespace().collect();
    // Junk the transparent background leaves in front of the name is a token
    // with no letter in it ("4 Batman: ROTJ", "| Jackal").
    while tokens
        .first()
        .is_some_and(|t| !t.chars().any(char::is_alphabetic))
        && tokens.len() > 1
    {
        tokens.remove(0);
    }
    while let Some(last) = tokens.last() {
        if is_delta_or_time(last) {
            tokens.pop();
            continue;
        }
        // A game's name may end in a number ("Gremlins 2", "TMNT 2"), so a
        // trailing number comes off only when it is the tail of a delta the
        // OCR split in two ("Jackal -36 1" is "Jackal", "-36.1").
        if tokens.len() >= 2
            && last.chars().all(|c| c.is_ascii_digit())
            && is_delta_or_time(tokens[tokens.len() - 2])
        {
            tokens.pop();
            tokens.pop();
            continue;
        }
        break;
    }
    // The pane's left border and the highlight bar's edge come through as a
    // stray mark on the first letter ("'King Kong 2"); no game's name opens
    // with punctuation, and leaving it there splits the row's votes between
    // two spellings of one name.
    let name = tokens
        .join(" ")
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_string();
    (name.chars().filter(|c| c.is_alphabetic()).count() >= 3).then_some(name)
}

/// The cumulative time one row of a board showed, for a reader outside this
/// module. [`crate::audit`] derives its answer key off the same columns the
/// tracker reads and must not hold a second opinion about which cell is
/// which: the pane leaves junk in front of the columns and a completed row
/// prints a signed delta before them, so which cell is the cumulative is a
/// decision, and it is made here.
pub fn row_cumulative_ms(row: &BoardRow) -> Option<i64> {
    read_cells(row).cumulative_ms
}

/// The segment beside it, by the same decision.
pub fn row_segment_ms(row: &BoardRow) -> Option<i64> {
    read_cells(row).segment_ms
}

/// A name that is a bracketed category row: it opens with a bracket, or
/// closes with one and opens with none (OCR loses the opening bracket far
/// more often than the closing one). A game with brackets in its name
/// ("SMB3 (Warpless)") carries both and is not caught.
fn bracketed(name: &str) -> bool {
    let t = name.trim();
    t.starts_with('(') || (t.ends_with(')') && !t.contains('('))
}

/// Is this cumulative where the marathon total stands right now? At the
/// moment a game ends the two are the same number, and the total then sits
/// there while the runner draws and sets up the next game, so a pane pass a
/// minute later still finds them together. A comparison time still to be run
/// is ahead of the total; a game finished before the bot looked is behind it.
/// Without a total there is no opinion, and the caller keeps waiting.
fn just_now(cumulative_ms: i64, total_ms: Option<i64>) -> bool {
    total_ms
        .is_some_and(|t| cumulative_ms <= t + AHEAD_OF_TOTAL_MS && cumulative_ms + JUST_NOW_MS >= t)
}

/// A signed delta ("+6:55", "-21.2", "-212") or a time ("31:24").
fn is_delta_or_time(t: &str) -> bool {
    let signed = t.starts_with('+') || t.starts_with('-');
    if signed
        && t.len() > 1
        && t[1..]
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':' || c == '.')
    {
        return true;
    }
    time_shaped(t)
}

/// The event's number, from a title that prints one ("Arcathlon #6" -> 6).
fn event_number(title: &str) -> Option<u32> {
    let (_, rest) = title.split_once('#')?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

// ---- replaying a broadcast off its logs ---------------------------------

/// One pane pass, as the run loop hands it over: the board the reader
/// returned, when it did, and the marathon total the timer had.
#[derive(Debug, Clone)]
pub struct Pass {
    pub at_ms: i64,
    pub total_ms: Option<i64>,
    /// What the session's clock read when it began, as of this pass
    /// (`Marathon::watched_from`); None where no timer log says.
    pub watched_from_ms: Option<i64>,
    pub board: Board,
}

/// Drive passes through the whole decision sequence `app::track_marathon`
/// runs — [`classify`], the take-up and let-go counts, the reconcile against
/// what is already recorded, then [`Marathon::observe`] — and return the
/// completions and a line describing the board at the end.
///
/// Feeding `observe` directly validates a path the bot does not run: it
/// cannot see a marathon that is never started, or one torn down mid-event.
/// No database is needed; a `Vec<i64>` of the cumulatives recorded so far is
/// exactly what `db::marathon_filed` returns, game and all.
///
/// `restart_at` drops everything the tracker has learned at that pass and
/// picks the event up again from the database alone, which is what a crash
/// restart, a rollout or a stream reconnect does to the live bot mid-event.
///
/// This is what both the fixtures in this module and `crate::audit` replay
/// through, so that what they measure is the path the bot takes.
pub fn replay(
    cfg: &Config,
    passes: &[Pass],
    restart_at: Option<usize>,
) -> (Vec<Completion>, String) {
    let r = replay_disrupted(
        cfg,
        passes,
        restart_at.map(|at_pass| Disruption {
            at_pass,
            gap_ms: 0,
            kind: DisruptKind::Crash,
        }),
    );
    let summary = match r.new_runs {
        0 => r.summary,
        n => format!("{}; {n} new run(s) of the event taken up", r.summary),
    };
    (r.out, summary)
}

/// What can happen to the bot in the middle of a broadcast, as the run loop
/// meets it. `audit --disrupt` replays every captured day with one of these
/// at every pass and compares what is filed with the undisturbed replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisruptKind {
    /// The stream blips and ffmpeg reconnects: the tracker is kept and
    /// only the passes in the gap go unseen.
    Reconnect,
    /// Twitch reports the channel offline (`CaptureEvent::StreamOffline`):
    /// the marathon is closed, what the close returns is filed, and the
    /// event is taken up again from the database when the board returns.
    Offline,
    /// The process dies (a panic, an OOM, `kill -9`): nothing is closed and
    /// the restarted bot takes the event up from the database.
    Crash,
    /// SIGTERM (a rollout, a plain `kill`): on a live stream nothing is
    /// closed. The tracker is left to its checkpoint and the restarted bot
    /// carries on from it, so the sweep models it as it does a crash.
    Sigterm,
}

impl DisruptKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "reconnect" => Some(Self::Reconnect),
            "offline" => Some(Self::Offline),
            "crash" => Some(Self::Crash),
            "sigterm" => Some(Self::Sigterm),
            _ => None,
        }
    }
}

/// One disruption: at pass `at_pass`, lasting `gap_ms` of broadcast time
/// in which no pass is seen.
#[derive(Debug, Clone, Copy)]
pub struct Disruption {
    pub at_pass: usize,
    pub gap_ms: i64,
    pub kind: DisruptKind,
}

/// What a replay filed. `at_disruption` is the range of `out` the close at
/// the disruption filed (empty unless the kind closes the marathon).
pub struct Replayed {
    pub out: Vec<Completion>,
    pub at_disruption: std::ops::Range<usize>,
    pub summary: String,
    /// How often a new run of the event was taken to begin under the
    /// tracker in force (`Marathon::new_run_under`).
    pub new_runs: usize,
}

/// Whether a tracker kept across a drop or a restart is this board's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    Carry,
    NotYet,
    Over,
}

/// How long a tracker set aside when the stream went offline waits for the
/// board to come back before its event is closed: longer than any drop
/// measured (2026-09-22: eight minutes).
pub const ASIDE_GRACE_MS: i64 = 15 * 60 * 1000;

/// How old a saved tracker may be and still be carried on with after a
/// restart.
pub const CHECKPOINT_RESUME_MS: i64 = 30 * 60 * 1000;

/// How far apart the starts implied by one run's completions may sit (each
/// completion's end less its cumulative): a completion filed a few passes
/// late, or derived from the row below, dates its run minutes late. Two
/// runs of the race are hours apart.
const RUN_START_SLACK_MS: i64 = 30 * 60 * 1000;

/// What a tracker taken up is seeded with: the completions of the run on
/// screen, so a restart does not file its finished games again, and not an
/// earlier run's. On 2026-10-07 the second run's board showed the first run
/// (a new best) as its comparisons; seeded with both runs, every row of the
/// second matched a filed completion and it filed nothing after Die Hard.
///
/// On an ordered board every completion of one run implies the same start
/// (its end less its cumulative), so the run on screen is the group with
/// the latest one. `floor_ms` drops what ended before a hand-over this bot
/// saw, whose new run may have filed nothing yet. An unordered board (an
/// Arcathlon) pauses its total between games and its starts drift: there
/// everything is kept.
pub fn this_run(filed: &[(i64, String, i64)], floor_ms: i64, ordered: bool) -> Vec<(i64, String)> {
    let after: Vec<&(i64, String, i64)> = filed.iter().filter(|f| f.2 >= floor_ms).collect();
    if !ordered {
        return after.into_iter().map(|f| (f.0, f.1.clone())).collect();
    }
    let latest = after.iter().map(|f| f.2 - f.0).max();
    // Not the clock: a clock misread low at a take-up made a run's own
    // completions look like an earlier run's, and the tracker filed them
    // again (the disruption audit, VOD 2876668056: duplicates after a drop).
    after
        .into_iter()
        .filter(|f| latest.is_some_and(|s| f.2 - f.0 >= s - RUN_START_SLACK_MS))
        .map(|f| (f.0, f.1.clone()))
        .collect()
}

/// The cumulatives of filed completions, as `seed` and `resume` take them.
fn cums(filed: &[(i64, String)]) -> Vec<i64> {
    filed.iter().map(|f| f.0).collect()
}

/// [`replay`] with a disruption, modelled the way the run loop meets it.
pub fn replay_disrupted(cfg: &Config, passes: &[Pass], disrupt: Option<Disruption>) -> Replayed {
    let mut state: Option<Marathon> = None;
    // What the run loop keeps across a drop or a restart: the tracker set
    // aside when the stream went offline, and the checkpoint written after
    // every pass — which, whenever it is read back, is the tracker as it was
    // dropped, so the model moves the tracker there as it drops it rather
    // than copying it every pass.
    let mut aside: Option<(Marathon, i64)> = None;
    let mut checkpoint: Option<(Marathon, i64)> = None;
    let mut last_at: i64 = 0;
    let mut aside_refused: u32 = 0;
    let mut misses: u32 = 0;
    let mut hits: u32 = 0;
    // The database: every cumulative recorded for this event so far.
    let mut recorded: Vec<(i64, String, i64)> = Vec::new();
    let mut out = Vec::new();
    let mut at_disruption = 0..0;
    let mut verdicts = [0u32; 3];
    let mut new_runs = 0usize;
    let mut floor_ms = i64::MIN;
    // The session's clock goes with the process, and with the broadcast:
    // after anything but a reconnect the bot's clock begins where it comes
    // back, and what the log's one clock began at is not its to claim.
    let mut clock_kept = true;
    let resume_ms = disrupt.and_then(|d| passes.get(d.at_pass).map(|p| p.at_ms + d.gap_ms));
    for (n, p) in passes.iter().enumerate() {
        if let Some(d) = disrupt.filter(|d| d.at_pass == n) {
            // Offline sets the tracker aside rather than closing it; a
            // shutdown leaves the checkpoint; a crash loses what it had not
            // saved, which the checkpoint after the last pass holds.
            if d.kind == DisruptKind::Offline {
                if let Some(m) = state.take() {
                    aside = Some((m, p.at_ms));
                }
            }
            if d.kind != DisruptKind::Reconnect {
                clock_kept = false;
                // The process goes down and comes back, or the stream does.
                // What it had in memory goes with it; the checkpoint and the
                // database stay.
                if let Some(m) = state.take() {
                    checkpoint = Some((m, last_at));
                }
                misses = 0;
                hits = 0;
            }
        }
        if disrupt.is_some_and(|d| n >= d.at_pass) && resume_ms.is_some_and(|r| p.at_ms < r) {
            continue;
        }
        // The board stayed away past the grace: the event set aside is
        // closed as the broadcast's end, when the grace ran out.
        if aside
            .as_ref()
            .is_some_and(|(_, since)| p.at_ms - since > ASIDE_GRACE_MS)
        {
            let (mut m, since) = aside.take().expect("checked");
            let from = out.len();
            for c in m.close(since + ASIDE_GRACE_MS) {
                recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
                out.push(c);
            }
            at_disruption = from..out.len();
        }
        // As `app::track_marathon`: the tracker set aside for the drop counts
        // as the one in force for recognising its board back.
        let held = state.as_ref().or_else(|| aside.as_ref().map(|(m, _)| m));
        match classify_at(&p.board, cfg, held, p.at_ms) {
            // Not evidence of anything: a marathon in force keeps reading the
            // board, and none is started.
            Verdict::Silent => verdicts[0] += 1,
            Verdict::Other => {
                verdicts[1] += 1;
                misses += 1;
                hits = 0;
                // Somebody else's board — but the rows are left alone until
                // enough passes agree, and then the event is over.
                if misses >= crate::app::MARATHON_LET_GO {
                    if let Some(m) = state.take() {
                        // Let go for another board: a finish on the last
                        // pass of its own is filed, as the run loop files
                        // it. The checkpoint is the tracker as it was last
                        // saved, which is before that.
                        for c in m
                            .clone()
                            .last_pass_finish("another board has taken its place")
                        {
                            recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
                            out.push(c);
                        }
                        checkpoint = Some((m, last_at));
                    }
                }
                continue;
            }
            Verdict::Board(alias) => {
                verdicts[2] += 1;
                misses = 0;
                // A new run of the event under the tracker in force, as the
                // run loop meets it: closed as of when it was first seen.
                if let Some(m) = state.as_mut().filter(|m| m.category() == alias.name) {
                    if m.new_run_under(p.at_ms, p.total_ms) {
                        new_runs += 1;
                        let mut m = state.take().expect("checked");
                        let since = m.new_run_since().unwrap_or(p.at_ms);
                        floor_ms = since;
                        for c in m.close(since) {
                            recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
                            out.push(c);
                        }
                        hits = 0;
                    }
                }
                let mut waiting = false;
                if state.is_none() {
                    let verdict = aside
                        .as_ref()
                        .map(|(m, _)| m.resume_verdict(&alias.name, &p.board, p.total_ms));
                    if verdict == Some(Resume::NotYet) {
                        aside_refused += 1;
                    }
                    let give_up = verdict == Some(Resume::Over)
                        || (verdict == Some(Resume::NotYet)
                            && aside_refused >= crate::app::MARATHON_TAKE_UP);
                    waiting = verdict == Some(Resume::NotYet) && !give_up;
                    let resumed = match aside.take() {
                        Some((m, _)) if verdict == Some(Resume::Carry) => Some(m),
                        Some(a) if waiting => {
                            aside = Some(a);
                            None
                        }
                        Some((mut m, since)) => {
                            // Another board, or a new run: the event set
                            // aside is over, and closed as it ended.
                            let from = out.len();
                            for c in m.close(since) {
                                recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
                                out.push(c);
                            }
                            at_disruption = from..out.len();
                            None
                        }
                        None => match checkpoint.take() {
                            Some((m, at))
                                if p.at_ms - at <= CHECKPOINT_RESUME_MS
                                    && m.resumable(&alias.name, &p.board, p.total_ms) =>
                            {
                                Some(m)
                            }
                            other => {
                                checkpoint = other;
                                None
                            }
                        },
                    };
                    if let Some(mut m) = resumed {
                        let seed = this_run(&recorded, floor_ms, alias.rosters.any_ordered());
                        m.resume(alias.rosters.clone(), &cums(&seed));
                        m.filed_as(&seed);
                        state = Some(m);
                        hits = 0;
                        aside_refused = 0;
                    }
                }
                if waiting {
                    continue;
                }
                if state
                    .as_ref()
                    .is_none_or(|m| m.category() != alias.name || m.disowns(&p.board))
                {
                    // And an event is taken up on several passes agreeing,
                    // the way it is let go.
                    hits += 1;
                    if hits < crate::app::MARATHON_TAKE_UP {
                        continue;
                    }
                    let mut m = Marathon::new(alias.name.clone(), alias.rosters.clone());
                    let seed = this_run(&recorded, floor_ms, alias.rosters.any_ordered());
                    m.seed(&cums(&seed));
                    m.filed_as(&seed);
                    state = Some(m);
                } else {
                    // The board the tracker holds, read again: a pass that
                    // disowned it is not carried forward. Without this a
                    // garbled pass and a later scroll to the top of the
                    // window each counted as one of the three, and the
                    // harness rebuilt a tracker the run loop kept.
                    hits = 0;
                }
            }
        }
        let Some(m) = state.as_mut() else { continue };
        m.watched_from(p.watched_from_ms.filter(|_| clock_kept));
        for c in m.observe(&p.board, p.at_ms, p.total_ms) {
            recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
            out.push(c);
        }
        last_at = p.at_ms;
    }
    // The broadcast ended: a finish on its last pass is filed at the close,
    // and so is one on the last pass before a drop it never came back from.
    if let Some((mut m, since)) = aside.take() {
        for c in m.close(since) {
            recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
            out.push(c);
        }
    }
    if let (Some(m), Some(p)) = (state.as_mut(), passes.last()) {
        for c in m.close(p.at_ms) {
            recorded.push((c.cumulative_ms, c.game.clone(), c.ended_at_ms));
            out.push(c);
        }
    }
    let summary = format!(
        "{} passes ({} board, {} silent, {} other){} — {}",
        passes.len(),
        verdicts[2],
        verdicts[0],
        verdicts[1],
        match disrupt {
            Some(d) if d.kind == DisruptKind::Crash && d.gap_ms == 0 => {
                format!(", restarted at pass {}", d.at_pass)
            }
            Some(d) => format!(
                ", {:?} at pass {} for {} s",
                d.kind,
                d.at_pass,
                d.gap_ms / 1000
            ),
            None => String::new(),
        },
        match &state {
            Some(m) => m.describe(),
            None => "no marathon in force at the end".to_string(),
        }
    );
    Replayed {
        out,
        new_runs,
        at_disruption,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GameAlias;

    fn row(name: &str, cells: &[&str]) -> BoardRow {
        BoardRow {
            name: (!name.is_empty()).then(|| name.to_string()),
            cells: cells.iter().map(|c| c.to_string()).collect(),
            y: 0,
        }
    }

    fn board(title: Option<&str>, rows: Vec<BoardRow>) -> Board {
        Board {
            title: title.map(str::to_string),
            subtitle: None,
            counter: None,
            rows,
        }
    }

    /// A tracker with no rosters, so a completion is filed under the row's
    /// own name. These cases are about what the BOARD says is finished, off
    /// rows written for the purpose; what a name is folded onto is measured
    /// on real broadcasts, in the fixtures below and in [`crate::roster`].
    fn tracker() -> Marathon {
        Marathon::new("Arcathlon".into(), Arc::default())
    }

    /// 2026-12-18's board as three passes a minute apart read it, forty
    /// minutes in and nothing finished yet: the first row's name clipped to
    /// its numeral, read "Ill" and then, once, "Ili", which is in "Journey
    /// to Silius" two rows down. The rows stay on the ten slots they had.
    #[test]
    fn a_first_row_read_as_part_of_a_lower_game_does_not_scroll_the_board() {
        let pass = |first: &str, third: &str| {
            board(
                Some("Arcathlon #5"),
                vec![
                    row(first, &["36:03", "36:03"]),
                    row("Duck Tales", &["8:03"]),
                    row(third, &["18:26", "1:02:33"]),
                    row("Kabuki Quantum Fighter", &["14:04", "1:16:37"]),
                    row("Kirby's Adventure", &["1:07:38", "2:24:16"]),
                    row("Metroid", &["27:29", "2:51:45"]),
                    row("Power Blade", &["21:24", "3:13:10"]),
                    row("Shadow of the Ninja", &["17:05", "3:30:16"]),
                    row("Shatterhand", &["30:42", "4:00:58"]),
                    row("Vice: Project Doom", &["20:17", "4:21:16"]),
                ],
            )
        };
        let mut m = tracker();
        let min = |x: i64| x * 60_000;
        for k in 0..4 {
            m.observe(
                &pass("Ill", "Journey to Silius"),
                min(34 + k),
                Some(min(32 + k)),
            );
        }
        assert_eq!(m.slots.len(), 10);
        let odd = pass("Ili", "Journey to Sillus");
        // The reading that did it: not the name its own slot carries, and
        // one a slot further down answers to.
        assert!(m.shifted(&odd.rows));
        let (placing, superseded) = m.align(&odd.rows);
        assert!(
            placing
                .iter()
                .enumerate()
                .all(|(i, s)| s.is_none_or(|j| j == i)),
            "{placing:?}"
        );
        assert_eq!(placing[1], Some(1), "Duck Tales is on its own slot");
        assert!(superseded.is_empty());
        m.observe(&odd, min(38), Some(min(36)));
        m.observe(&pass("Ill", "Journey to Silius"), min(39), Some(min(37)));
        assert_eq!(
            m.slots.len(),
            10,
            "no slot was made for a row that moved nowhere"
        );
    }

    /// A tracker on the Big 20 roster: the race board, ordered, with the
    /// board's own spellings.
    fn race_tracker() -> Marathon {
        let rosters = crate::roster::Rosters::parse(include_str!("../assets/big20-roster.toml"))
            .expect("the shipped Big 20 roster parses");
        Marathon::new("Big 20 #23 run".into(), Arc::new(rosters))
    }

    /// A numbered board of four games, played down to the last: three filed
    /// on two passes each, and the fourth finished at 39:00 (10:30 after
    /// the third's 28:30) with one pass of the board read since. Returns
    /// the tracker as that pass leaves it, and when the pass was.
    fn the_last_game_read_once(last: &[&str], total: Option<i64>) -> (Marathon, i64) {
        let mut m = tracker();
        let min = |x: i64| x * 60_000;
        let pass = |a: &[&str], b: &[&str], c: &[&str], d: &[&str]| {
            board(
                Some("Arcathlon #2"),
                vec![
                    row("Battletoads", a),
                    row("Contra", b),
                    row("Rygar", c),
                    row("TMNT 1", d),
                ],
            )
        };
        let (a, b, c, d) = (
            ["10:00", "10:00"],
            ["10:00", "20:00"],
            ["10:00", "30:00"],
            ["10:00", "40:00"],
        );
        let (ra, rb, rc) = (
            ["-1:00", "9:00", "9:00"],
            ["-30.0", "10:30", "19:30"],
            ["-1:30", "9:00", "28:30"],
        );
        // The board as it opens, with the times to beat.
        for t in 0..3 {
            assert!(m
                .observe(&pass(&a, &b, &c, &d), min(t), Some(min(t)))
                .is_empty());
        }
        let mut filed = Vec::new();
        for (t, total) in [(9, 540_000), (10, 570_000)] {
            filed.extend(m.observe(&pass(&ra, &b, &c, &d), min(t), Some(total)));
        }
        for (t, total) in [(20, 1_170_000), (21, 1_200_000)] {
            filed.extend(m.observe(&pass(&ra, &rb, &c, &d), min(t), Some(total)));
        }
        for (t, total) in [(29, 1_710_000), (30, 1_740_000)] {
            filed.extend(m.observe(&pass(&ra, &rb, &rc, &d), min(t), Some(total)));
        }
        let got: Vec<(usize, i64, i64)> = filed
            .iter()
            .map(|c| (c.slot, c.segment_ms, c.cumulative_ms))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, 540_000, 540_000),
                (1, 630_000, 1_170_000),
                (2, 540_000, 1_710_000)
            ]
        );
        // The last game, on the one pass the board gives it.
        let at = min(40);
        assert!(
            m.observe(&pass(&ra, &rb, &rc, last), at, total).is_empty(),
            "one pass is not two"
        );
        (m, at)
    }

    /// The board's comparisons, as it reads once the splits are reset.
    fn reset_board() -> Board {
        board(
            Some("Arcathlon #2"),
            vec![
                row("Battletoads", &["10:00", "10:00"]),
                row("Contra", &["10:00", "20:00"]),
                row("Rygar", &["10:00", "30:00"]),
                row("TMNT 1", &["10:00", "40:00"]),
            ],
        )
    }

    /// The event's last game is on the board for one pass, and the next
    /// shows the comparisons again: he reset the splits. Arcathlon #2 on
    /// 2026-12-01 (VOD 2946322488), TMNT 22:48 / 4:30:42 under Rygar's
    /// 4:07:54 with the total at 4:30:42, nine rows recorded of ten. The
    /// row's two columns, the row above and the total say one thing, and
    /// the row is filed from that pass, dated to it.
    #[test]
    fn a_finish_read_once_before_the_board_resets_is_filed() {
        let finish = ["+1:00", "10:30", "39:00"];
        let (mut m, at) = the_last_game_read_once(&finish, Some(2_340_500));
        let out = m.observe(&reset_board(), at + 60_000, Some(2_340_500));
        assert_eq!(out.len(), 1, "{out:?}");
        let c = &out[0];
        assert_eq!(
            (c.slot, c.game.as_str(), c.segment_ms, c.cumulative_ms),
            (3, "TMNT 1", 630_000, 2_340_000)
        );
        assert_eq!((c.started_at_ms, c.ended_at_ms), (at - 630_000, at));
        // Once, however long the reset board stands.
        assert!(m
            .observe(&reset_board(), at + 120_000, Some(2_340_500))
            .is_empty());
        assert!(m.close(at + 180_000).is_empty());
    }

    /// The same finish with the broadcast ending on it, or the board let go
    /// for another: no pass ever shows the reset, and the close files it.
    /// Arcathlon #2 on 2026-11-10 (VOD 2925072423): TMNT 24:45 / 4:30:23 on
    /// the last pass before the scene changed.
    #[test]
    fn a_finish_read_once_before_the_broadcast_ends_is_filed() {
        let finish = ["+1:00", "10:30", "39:00"];
        let (mut m, at) = the_last_game_read_once(&finish, Some(2_340_500));
        let out = m.close(at + 3_600_000);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(
            (out[0].slot, out[0].segment_ms, out[0].cumulative_ms),
            (3, 630_000, 2_340_000)
        );
        assert_eq!(out[0].ended_at_ms, at);
        assert!(m.close(at + 3_660_000).is_empty(), "filed once");

        // Each column rounded on its own: a second between them is the
        // board's, as 24:45 beside 4:30:23 less 4:05:37 was.
        let (mut m, _) = the_last_game_read_once(&["10:29", "39:00"], Some(2_340_500));
        assert_eq!(m.close(0).len(), 1);
    }

    /// What one pass cannot do alone. A digit slipped in either column
    /// breaks the board's equation; a total that did not read, or stands
    /// somewhere else, is no witness; and a row still being run shows its
    /// comparison. None of them is filed, at a reset or at the close.
    #[test]
    fn a_single_pass_the_board_does_not_bear_out_is_not_filed() {
        let total = Some(2_340_500);
        let cases: [(&[&str], Option<i64>, &str); 6] = [
            (&["10:30", "39:08"], total, "the cumulative a digit off"),
            (&["10:38", "39:00"], total, "the segment a digit off"),
            (&["10:30", "39:00"], None, "no total read on the pass"),
            (
                &["10:30", "39:00"],
                Some(2_040_000),
                "five minutes ahead of the total",
            ),
            (
                &["10:30", "39:00"],
                Some(2_640_000),
                "five minutes behind the total",
            ),
            (
                &["+0.5", "10:00", "40:00"],
                Some(2_300_000),
                "the comparison of a game still being run",
            ),
        ];
        for (last, total, why) in cases {
            let (mut m, at) = the_last_game_read_once(last, total);
            assert!(m.clone().close(at + 60_000).is_empty(), "close: {why}");
            assert!(
                m.observe(&reset_board(), at + 60_000, total).is_empty(),
                "reset: {why}"
            );
        }
        // One segment cell alone is no cumulative, and no finish.
        let (mut m, at) = the_last_game_read_once(&["10:30"], total);
        assert!(m.close(at + 60_000).is_empty());
    }

    /// A reading the board took back is not its last word, and one row
    /// showing its comparison again is not a reset. The pass after the
    /// finish reads the last row at its comparison with the rows above
    /// still at their results: the single reading was a misreading
    /// withdrawn, and nothing is filed for it then or at the close. And a
    /// finished row misread as its comparison, alone, files nothing early:
    /// the second pass of the finish does, the ordinary way.
    #[test]
    fn a_reading_the_board_took_back_is_not_a_finish() {
        let (ra, rb, rc) = (
            row("Battletoads", &["-1:00", "9:00", "9:00"]),
            row("Contra", &["-30.0", "10:30", "19:30"]),
            row("Rygar", &["-1:30", "9:00", "28:30"]),
        );
        let total = Some(2_340_500);
        let finish = ["10:30", "39:00"];
        let (mut m, at) = the_last_game_read_once(&finish, total);
        let back = board(
            Some("Arcathlon #2"),
            vec![
                ra.clone(),
                rb.clone(),
                rc.clone(),
                row("TMNT 1", &["10:00", "40:00"]),
            ],
        );
        assert!(m.observe(&back, at + 60_000, total).is_empty());
        assert!(m.close(at + 120_000).is_empty());

        let (mut m, at) = the_last_game_read_once(&finish, total);
        let one_back = board(
            Some("Arcathlon #2"),
            vec![
                row("Battletoads", &["10:00", "10:00"]),
                rb.clone(),
                rc.clone(),
                row("TMNT 1", &[]),
            ],
        );
        assert!(m.observe(&one_back, at + 60_000, total).is_empty());
        let again = board(
            Some("Arcathlon #2"),
            vec![ra, rb, rc, row("TMNT 1", &finish)],
        );
        let out = m.observe(&again, at + 120_000, total);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].cumulative_ms, 2_340_000);
        assert_eq!(out[0].ended_at_ms, at + 120_000);
    }

    /// The race board keeps its own rule for the broadcast's last pass
    /// (`close`): this one never files a row of an ordered event.
    #[test]
    fn the_last_pass_rule_is_not_the_race_boards() {
        let mut m = race_tracker();
        assert!(m.last_pass_finish("test").is_empty());
        assert!(!m.board_reset(&[], &[]));
    }

    /// A randomized event: undrawn rows print nothing, and a row that gains
    /// times is a finished game. Two passes have to agree before it counts.
    #[test]
    fn randomized_row_gaining_times_is_a_completion() {
        let mut m = tracker();
        let undrawn = || row("22?", &[]);
        let pass = |first: &[&str]| {
            board(
                Some("Randomized Arcathlon"),
                vec![
                    row("Astyanax", first),
                    row("King Kong 2", &[]),
                    undrawn(),
                    undrawn(),
                ],
            )
        };
        assert!(m.observe(&pass(&[]), 1_000, Some(0)).is_empty());
        assert!(m.observe(&pass(&[]), 61_000, Some(60_000)).is_empty());
        // One pass with the time is not enough.
        let seen = m.observe(&pass(&["21:48", "21:48"]), 121_000, Some(1_308_000));
        assert!(seen.is_empty(), "one reading is not a completion");
        let seen = m.observe(&pass(&["21:48", "21:48"]), 181_000, Some(1_308_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Astyanax");
        assert_eq!(seen[0].category, "Arcathlon");
        assert_eq!(seen[0].segment_ms, 1_308_000);
        assert_eq!(seen[0].cumulative_ms, 1_308_000);
        assert_eq!(seen[0].ended_at_ms, 181_000);
        assert_eq!(seen[0].started_at_ms, 181_000 - 1_308_000);
        assert!(!seen[0].segment_derived);
        // And never again, however long the row keeps its time.
        for t in 1..20 {
            assert!(m
                .observe(
                    &pass(&["21:48", "21:48"]),
                    181_000 + t * 60_000,
                    Some(2_000_000)
                )
                .is_empty());
        }
    }

    /// The race board prints each game twice: the game's row, and its
    /// category in brackets under it, which is the transition into the next
    /// game. The bracketed row is filed under nothing — it is not a game —
    /// but the row under it takes its segment from the bracketed row's
    /// cumulative: Pac-Mania's 7:26 is 10:18 less 2:52.
    #[test]
    fn a_bracketed_row_is_a_segment_of_the_board_and_not_a_game() {
        let mut m = tracker();
        let pass = |die: &[&str], any: &[&str], pac: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", die),
                    row("(Any% Beginner)", any),
                    row("Pac-Mania", pac),
                    row("(Sandbox)", &[]),
                ],
            )
        };
        assert!(m.observe(&pass(&[], &[], &[]), 1_000, Some(0)).is_empty());
        assert!(m
            .observe(&pass(&[], &[], &[]), 61_000, Some(60_000))
            .is_empty());
        let p = pass(&["2:22", "2:22"], &[], &[]);
        assert!(m.observe(&p, 121_000, Some(142_000)).is_empty());
        let seen = m.observe(&p, 181_000, Some(142_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Die Hard");
        assert_eq!(seen[0].segment_ms, 142_000);
        // The transition row gains its time: nothing is filed.
        let p = pass(&["2:22", "2:22"], &["0:30", "2:52"], &[]);
        assert!(m.observe(&p, 241_000, Some(172_000)).is_empty());
        assert!(m.observe(&p, 301_000, Some(172_000)).is_empty());
        // Pac-Mania's segment is measured from the bracketed row above it.
        let p = pass(&["2:22", "2:22"], &["0:30", "2:52"], &["7:26", "10:18"]);
        assert!(m.observe(&p, 361_000, Some(618_000)).is_empty());
        let seen = m.observe(&p, 421_000, Some(618_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Pac-Mania");
        assert_eq!(seen[0].segment_ms, 446_000);
        assert_eq!(seen[0].cumulative_ms, 618_000);
    }

    /// A game whose cumulative column never reads twice the same way — the
    /// race board at 480p trades 5, 6 and 8 for each other on most passes —
    /// is filed from the row under it: the transition row, half a minute
    /// long and read the same on every pass, ended at a cumulative that
    /// includes the game. The game's own segment column, read consistently
    /// beside its wrong cumulatives, is its time; the derived cumulative
    /// agrees with it to the second.
    #[test]
    fn a_game_whose_cumulative_never_settles_is_filed_from_the_row_below() {
        let mut m = tracker();
        let pass = |die: &[&str], any: &[&str], pac: &[&str], sand: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", die),
                    row("(Any% Beginner)", any),
                    row("Pac-Mania", pac),
                    row("(Sandbox)", sand),
                    row("Double Dragon II", &[]),
                ],
            )
        };
        let none: &[&str] = &[];
        assert!(m
            .observe(&pass(none, none, none, none), 1_000, Some(0))
            .is_empty());
        assert!(m
            .observe(&pass(none, none, none, none), 61_000, Some(60_000))
            .is_empty());
        let die = ["2:22", "2:22"];
        let p = pass(&die, none, none, none);
        assert!(m.observe(&p, 121_000, Some(142_000)).is_empty());
        assert_eq!(m.observe(&p, 181_000, Some(142_000)).len(), 1);
        let any = ["0:30", "2:52"];
        let p = pass(&die, &any, none, none);
        assert!(m.observe(&p, 241_000, Some(172_000)).is_empty());
        assert!(m.observe(&p, 301_000, Some(172_000)).is_empty());
        // Pac-Mania done at 10:18, its transition done at 10:48. The game's
        // cumulative reads 10:16 and 10:13 by turns; its segment reads 7:26
        // every time, and so does the transition row.
        let sand = ["0:30", "10:48"];
        let p = pass(&die, &any, &["7:26", "10:16"], &sand);
        assert!(m.observe(&p, 361_000, Some(660_000)).is_empty());
        let p = pass(&die, &any, &["7:26", "10:13"], &sand);
        let seen = m.observe(&p, 421_000, Some(720_000));
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Pac-Mania");
        assert_eq!(
            seen[0].cumulative_ms, 618_000,
            "10:48 less the 0:30 under it"
        );
        assert_eq!(
            seen[0].segment_ms, 446_000,
            "its own column, which the arithmetic agrees with"
        );
        assert!(seen[0].backfilled);
        assert!(!seen[0].segment_derived);
        // The wrong cumulatives settle on later passes and are not filed
        // over it: the row is recorded.
        let p = pass(&die, &any, &["7:26", "10:16"], &sand);
        assert!(m.observe(&p, 481_000, Some(780_000)).is_empty());
        assert!(m.observe(&p, 541_000, Some(840_000)).is_empty());
    }

    /// The race board scrolls: two rows per game, a window of nine or so
    /// with the last pinned, moved down as he plays. Rows he has finished
    /// leave the top and games still to come arrive at the bottom. The
    /// arriving rows are tracked from the pass they appear on, the departed
    /// ones keep what was recorded, and every segment is measured from the
    /// bracketed row above it.
    #[test]
    fn a_scrolling_board_keeps_tracking_the_rows_that_come_into_view() {
        let mut m = tracker();
        let b = |rows: Vec<BoardRow>| board(Some("Practice Run"), rows);
        // Die Hard done, its bracket done, Pac-Mania under way.
        let p1 = || {
            b(vec![
                row("Die Hard", &["2:22", "2:22"]),
                row("(Any% Beginner)", &["0:30", "2:52"]),
                row("Pac-Mania", &[]),
                row("(Sandbox)", &[]),
                row("Double Dragon II", &[]),
            ])
        };
        // The total is well past the rows already done: they were finished
        // before the bot looked, and are baselines.
        assert!(m.observe(&p1(), 1_000, Some(500_000)).is_empty());
        assert!(m.observe(&p1(), 61_000, Some(560_000)).is_empty());
        // Pac-Mania finishes.
        let p2 = || {
            b(vec![
                row("Die Hard", &["2:22", "2:22"]),
                row("(Any% Beginner)", &["0:30", "2:52"]),
                row("Pac-Mania", &["7:26", "10:18"]),
                row("(Sandbox)", &[]),
                row("Double Dragon II", &[]),
            ])
        };
        let first = m.observe(&p2(), 121_000, Some(618_000));
        assert!(first.is_empty(), "first reading recorded: {first:?}");
        let seen = m.observe(&p2(), 181_000, Some(618_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Pac-Mania");
        assert_eq!(seen[0].segment_ms, 446_000);
        // The board scrolls two rows: Die Hard is gone, Crisis Force arrives.
        let p3 = || {
            b(vec![
                row("Pac-Mania", &["7:26", "10:18"]),
                row("(Sandbox)", &["0:30", "10:48"]),
                row("Double Dragon II", &[]),
                row("(Beat Game Normal)", &[]),
                row("Crisis Force", &[]),
            ])
        };
        assert!(m.observe(&p3(), 241_000, Some(700_000)).is_empty());
        assert!(m.observe(&p3(), 301_000, Some(760_000)).is_empty());
        // Double Dragon II finishes: its segment is from the bracket above.
        let p4 = || {
            b(vec![
                row("Pac-Mania", &["7:26", "10:18"]),
                row("(Sandbox)", &["0:30", "10:48"]),
                row("Double Dragon II", &["29:09", "39:57"]),
                row("(Beat Game Normal)", &[]),
                row("Crisis Force", &[]),
            ])
        };
        assert!(m.observe(&p4(), 361_000, Some(2_397_000)).is_empty());
        let seen = m.observe(&p4(), 421_000, Some(2_397_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Double Dragon II");
        assert_eq!(seen[0].segment_ms, 1_749_000);
        // Scrolls again; Crisis Force, a row that arrived by scrolling,
        // finishes, measured from its bracket above.
        let p5 = || {
            b(vec![
                row("Double Dragon II", &["29:09", "39:57"]),
                row("(Beat Game Normal)", &["0:30", "40:28"]),
                row("Crisis Force", &[]),
                row("(3 Stages)", &[]),
                row("Kid Klown", &[]),
            ])
        };
        assert!(m.observe(&p5(), 481_000, Some(2_500_000)).is_empty());
        assert!(m.observe(&p5(), 541_000, Some(2_560_000)).is_empty());
        let p6 = || {
            b(vec![
                row("Double Dragon II", &["29:09", "39:57"]),
                row("(Beat Game Normal)", &["0:30", "40:28"]),
                row("Crisis Force", &["11:31", "51:59"]),
                row("(3 Stages)", &[]),
                row("Kid Klown", &[]),
            ])
        };
        assert!(m.observe(&p6(), 601_000, Some(3_119_000)).is_empty());
        let seen = m.observe(&p6(), 661_000, Some(3_119_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Crisis Force");
        assert_eq!(seen[0].segment_ms, 691_000);
        assert_eq!(seen[0].cumulative_ms, 3_119_000);
    }

    /// The race board pins its last row under the window: "20 - Moon Crystal"
    /// is on every pass, at the bottom, whatever scrolls above it. It takes
    /// one slot, early, and keeps it; the rows scrolling in above it take new
    /// slots, and its times — none, until he reaches it — never land on
    /// anybody else's slot.
    #[test]
    fn the_pinned_last_row_keeps_its_slot_as_the_board_scrolls() {
        let mut m = tracker();
        let b = |rows: Vec<BoardRow>| board(Some("Practice Run"), rows);
        let p1 = || {
            b(vec![
                row("Die Hard", &["2:22", "2:22"]),
                row("(Any% Beginner)", &["0:30", "2:52"]),
                row("Pac-Mania", &[]),
                row("(Sandbox)", &[]),
                row("20 - Moon Crystal", &[]),
            ])
        };
        assert!(m.observe(&p1(), 1_000, Some(500_000)).is_empty());
        assert!(m.observe(&p1(), 61_000, Some(560_000)).is_empty());
        // Scrolled two rows: Pac-Mania done, its bracket done, two games in
        // view under it, and the pinned row still last.
        let p2 = || {
            b(vec![
                row("Pac-Mania", &["7:26", "10:18"]),
                row("(Sandbox)", &["0:30", "10:48"]),
                row("Double Dragon II", &[]),
                row("(Beat Game Normal)", &[]),
                row("20 - Moon Crystal", &[]),
            ])
        };
        assert!(m.observe(&p2(), 121_000, Some(700_000)).is_empty());
        // Pac-Mania finished between the boards, and is filed as itself.
        let seen = m.observe(&p2(), 181_000, Some(760_000));
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Pac-Mania");
        // Double Dragon II finishes; then its bracket row does. Neither may
        // be filed as Moon Crystal, and the pinned row has one slot only.
        let p3 = || {
            b(vec![
                row("Pac-Mania", &["7:26", "10:18"]),
                row("(Sandbox)", &["0:30", "10:48"]),
                row("Double Dragon II", &["29:09", "39:57"]),
                row("(Beat Game Normal)", &["0:30", "40:28"]),
                row("20 - Moon Crystal", &[]),
            ])
        };
        assert!(m.observe(&p3(), 241_000, Some(2_428_000)).is_empty());
        let seen = m.observe(&p3(), 301_000, Some(2_428_000));
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Double Dragon II");
        assert_eq!(seen[0].segment_ms, 1_749_000);
        let moon: Vec<usize> = m
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.name().is_some_and(|n| n.contains("Moon")))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(moon.len(), 1, "one slot for the pinned row: {moon:?}");
        for t in 1..4 {
            assert!(m
                .observe(&p3(), 301_000 + t * 60_000, Some(2_500_000))
                .is_empty());
        }
    }

    /// A completion under half his own best for the game is a misread, not a
    /// run, and is not filed; the row stays open for a pass that reads it
    /// right. The floors are his: nothing is refused for a game without one.
    #[test]
    fn a_completion_under_the_games_floor_is_not_filed() {
        let mut m = tracker();
        m.set_floors(HashMap::from([("Faria".to_string(), 240_000)]));
        let pass = |faria: &[&str]| {
            board(
                Some("Practice Run"),
                vec![row("Faria", faria), row("Monster Party", &[])],
            )
        };
        assert!(m.observe(&pass(&[]), 1_000, Some(0)).is_empty());
        assert!(m.observe(&pass(&[]), 61_000, Some(60_000)).is_empty());
        // The cumulative read short: 1:07 for a game he finishes in eight
        // minutes. Two passes agree, and it is still not a completion.
        assert!(m
            .observe(&pass(&["1:07", "1:07"]), 121_000, Some(67_000))
            .is_empty());
        assert!(m
            .observe(&pass(&["1:07", "1:07"]), 181_000, Some(67_000))
            .is_empty());
        assert_eq!(m.implausible(), 1);
        // Retried on a third pass: still one row refused, and a refused row
        // is not an unmatched one.
        assert!(m
            .observe(&pass(&["1:07", "1:07"]), 201_000, Some(67_000))
            .is_empty());
        assert_eq!(m.implausible(), 1);
        assert_eq!(m.unmatched(), 0);
        // Read right, the row files on the second reading, though the refused
        // one was read three times: a refused candidate gives way to the next.
        assert!(m
            .observe(&pass(&["8:14", "8:14"]), 241_000, Some(494_000))
            .is_empty());
        let seen = m.observe(&pass(&["8:14", "8:14"]), 301_000, Some(494_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Faria");
        assert_eq!(seen[0].segment_ms, 494_000);
        assert_eq!(m.unmatched(), 1, "counted when filed, once");
    }

    /// The row being run is highlighted and its label mangled: where the
    /// mangled reading leads when the time settles and fits no game of the
    /// identified roster, the row is filed under the game its other reading
    /// fits (Arcathlon #9's "sea" was Adventure Island 4). A reading seen
    /// once is not enough to go on.
    #[test]
    fn a_row_whose_leading_name_fits_no_game_is_filed_by_its_other_reading() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        let rosters = Arc::new(crate::roster::Rosters::load(&path).expect("the shipped rosters"));
        let pass = |first: &str, astyanax: &[&str]| {
            board(
                Some("Arcathlon #4"),
                vec![
                    row(first, astyanax),
                    row("stievania Il", &["46:59", "1:12:45"]),
                    row("y Kid", &["28:03", "1:40:58"]),
                    row("oonies Il", &["20:28", "2:01:26"]),
                    row("Hebereke", &["28:33", "2:29:59"]),
                    row("tie Samson", &["12:47", "2:42:46"]),
                    row("anic Restaurant", &["16:49", "2:59:35"]),
                    row("hadowgate", &["15:02", "3:14:37"]),
                    row("olstice", &["10:20", "3:24:57"]),
                    row("Zapper Zone", &["48:54", "4:13:51"]),
                ],
            )
        };
        // How many passes read the row's real name before the highlight
        // took it: two is a reading, one is a smudge.
        let run = |clean: usize| {
            let mut m = Marathon::new("Arcathlon".into(), rosters.clone());
            let mut at = 1_000;
            for k in 0..5 {
                let name = if k < clean { "Astyanax" } else { "sea" };
                assert!(m
                    .observe(&pass(name, &["23:19", "23:19"]), at, Some(at - 1_000))
                    .is_empty());
                at += 60_000;
            }
            assert!(m
                .observe(&pass("sea", &["23:20", "23:20"]), at, Some(1_400_000))
                .is_empty());
            let seen = m.observe(
                &pass("sea", &["23:20", "23:20"]),
                at + 60_000,
                Some(1_400_000),
            );
            assert_eq!(seen.len(), 1, "{clean} clean pass(es)");
            (seen[0].clone(), m.unmatched())
        };
        let (filed, unmatched) = run(2);
        assert_eq!(filed.game, "Astyanax");
        assert_eq!(filed.as_read.as_deref(), Some("sea"));
        assert!(!filed.unmatched);
        assert_eq!(unmatched, 0);
        let (filed, unmatched) = run(1);
        assert_eq!(filed.game, "sea");
        assert!(filed.unmatched);
        assert_eq!(unmatched, 1);
    }

    /// A completion is filed under the roster's name for the game, whatever
    /// the row's own spelling settled on — and a row the roster does not know
    /// keeps its reading, says so, and is counted.
    ///
    /// The board here is his event #4 as OCR left it: three rows short of
    /// their first letters, one numeral written `Il`, and a fourth row that
    /// is nothing the rosters have ever seen.
    #[test]
    fn a_completion_is_filed_under_the_rosters_name_for_the_game() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        let mut m = Marathon::new(
            "Arcathlon".into(),
            Arc::new(crate::roster::Rosters::load(&path).expect("the shipped rosters")),
        );
        let pass = |astyanax: &[&str]| {
            board(
                Some("Arcathlon #4"),
                vec![
                    row("nax", astyanax),
                    row("stievania Il", &["46:59", "1:12:45"]),
                    row("y Kid", &["28:03", "1:40:58"]),
                    row("oonies Il", &["20:28", "2:01:26"]),
                    row("Hebereke", &["28:33", "2:29:59"]),
                    row("tie Samson", &["12:47", "2:42:46"]),
                    row("anic Restaurant", &["16:49", "2:59:35"]),
                    row("hadowgate", &["15:02", "3:14:37"]),
                    row("olstice", &["10:20", "3:24:57"]),
                    row("Zapper Zone", &["48:54", "4:13:51"]),
                ],
            )
        };
        assert!(m
            .observe(&pass(&["23:19", "23:19"]), 1_000, Some(0))
            .is_empty());
        assert!(m
            .observe(&pass(&["23:19", "23:19"]), 61_000, Some(60_000))
            .is_empty());
        // Astyanax finishes a second off its comparison time.
        assert!(m
            .observe(&pass(&["23:20", "23:20"]), 121_000, Some(1_400_000))
            .is_empty());
        let seen = m.observe(&pass(&["23:20", "23:20"]), 181_000, Some(1_400_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Astyanax");
        assert_eq!(seen[0].as_read.as_deref(), Some("nax"));
        assert!(!seen[0].unmatched);
        assert_eq!(m.unmatched(), 0);
        // The board describes itself by the roster it turned out to be, and
        // in that roster's spelling.
        let said = m.describe();
        assert!(said.contains("roster #4"), "{said}");
        assert!(
            said.contains("Astyanax*, Castlevania II, Cowboy Kid"),
            "{said}"
        );
        // And the row nothing knows is named in it as the board printed it.
        assert!(said.contains("Zapper Zone"), "{said}");
    }

    /// A row no roster name fits is still recorded — under the name as read,
    /// flagged, and counted, so a roster gone stale is visible.
    #[test]
    fn a_row_no_roster_knows_is_recorded_as_read_and_counted() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        let mut m = Marathon::new(
            "Arcathlon".into(),
            Arc::new(crate::roster::Rosters::load(&path).expect("the shipped rosters")),
        );
        let pass = |cells: &[&str]| {
            board(
                Some("Randomized Arcathlon"),
                vec![row("Zapper Zone", cells), row("22?", &[])],
            )
        };
        assert!(m.observe(&pass(&[]), 1_000, Some(0)).is_empty());
        assert!(m.observe(&pass(&[]), 61_000, Some(60_000)).is_empty());
        assert!(m
            .observe(&pass(&["21:48", "21:48"]), 121_000, Some(1_308_000))
            .is_empty());
        let seen = m.observe(&pass(&["21:48", "21:48"]), 181_000, Some(1_308_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Zapper Zone");
        assert_eq!(seen[0].as_read, None);
        assert!(seen[0].unmatched);
        assert_eq!(m.unmatched(), 1);
        assert!(m.describe().contains("1 unmatched"), "{}", m.describe());
    }

    /// A numbered event prints comparison times from the first frame; only a
    /// CHANGE is a completion, and it can be five seconds.
    #[test]
    fn numbered_event_records_the_change_not_the_comparison() {
        let mut m = tracker();
        let pass = |first: &[&str]| {
            board(
                Some("Arcathlon #6"),
                vec![
                    row("Felix the Cat", first),
                    row("Gremlins 2", &["11:12", "42:36"]),
                ],
            )
        };
        // The comparison, settled over two passes.
        assert!(m.observe(&pass(&["31:37", "31:37"]), 0, Some(0)).is_empty());
        assert!(m
            .observe(&pass(&["31:37", "31:37"]), 60_000, Some(60_000))
            .is_empty());
        // Comparison times of rows still to be run are never completions.
        assert!(m
            .observe(&pass(&["31:37", "31:37"]), 120_000, Some(120_000))
            .is_empty());
        let total = Some(31 * 60_000 + 42_000);
        assert!(m
            .observe(&pass(&["31:42", "31:42"]), 1_880_000, total)
            .is_empty());
        let seen = m.observe(&pass(&["31:42", "31:42"]), 1_940_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Felix the Cat");
        assert_eq!(seen[0].cumulative_ms, 31 * 60_000 + 42_000);
        assert_eq!(seen[0].segment_ms, 31 * 60_000 + 42_000);
    }

    /// The comparison time of a game not yet run is minutes ahead of the
    /// marathon total; a completion is at it.
    #[test]
    fn a_cumulative_far_ahead_of_the_total_is_not_a_completion() {
        let mut m = tracker();
        let pass = |second: &[&str]| {
            board(
                Some("Arcathlon #6"),
                vec![
                    row("Felix the Cat", &["31:24", "31:24"]),
                    row("Gremlins 2", second),
                ],
            )
        };
        m.observe(&pass(&["11:12", "42:36"]), 0, Some(0));
        m.observe(&pass(&["11:12", "42:36"]), 60_000, Some(60_000));
        // The row changes to another comparison-shaped value while the
        // marathon total is still half an hour behind it.
        let total = Some(31 * 60_000);
        assert!(m
            .observe(&pass(&["11:20", "42:44"]), 120_000, total)
            .is_empty());
        assert!(m
            .observe(&pass(&["11:20", "42:44"]), 180_000, total)
            .is_empty());
        // Once the total reaches it, the same reading is a completion.
        let total = Some(42 * 60_000 + 44_000);
        let seen = m.observe(&pass(&["11:20", "42:44"]), 240_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Gremlins 2");
    }

    /// A row that goes unread shifts the rows below it; the names put them
    /// back. Nothing is filed against the wrong game.
    #[test]
    fn a_dropped_row_does_not_shift_the_rest() {
        let mut m = tracker();
        let full = board(
            Some("Arcathlon #3"),
            vec![
                row("Arkista's Ring", &["15:02", "15:02"]),
                row("Batman: ROTJ", &["17:07", "32:09"]),
                row("Bionic Commando", &["22:00", "54:10"]),
            ],
        );
        m.observe(&full, 0, Some(0));
        m.observe(&full, 60_000, Some(60_000));
        // A pass that lost the first row: without name matching, Batman's
        // comparison would look like a change to Arkista's Ring.
        let short = board(
            Some("Arcathlon #3"),
            vec![
                row("Batman: ROTJ", &["17:07", "32:09"]),
                row("Bionic Commando", &["22:00", "54:10"]),
            ],
        );
        assert!(m.observe(&short, 120_000, Some(120_000)).is_empty());
        assert!(m.observe(&short, 180_000, Some(180_000)).is_empty());
        assert!(m.observe(&short, 240_000, Some(240_000)).is_empty());
        // The real completion of row 1 still lands on row 1.
        let done = board(
            Some("Arcathlon #3"),
            vec![
                row("Arkista's Ring", &["16:24", "16:24"]),
                row("Batman: ROTJ", &["17:07", "32:09"]),
                row("Bionic Commando", &["22:00", "54:10"]),
            ],
        );
        let total = Some(16 * 60_000 + 24_000);
        m.observe(&done, 300_000, total);
        let seen = m.observe(&done, 360_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].slot, 0);
        assert_eq!(seen[0].game, "Arkista's Ring");
    }

    /// One pass's digit slip never becomes a run: the value that repeats wins.
    /// A board as the bot really meets it: two rows still to be played, the
    /// first completing, then the second, with one pass of the second row's
    /// cumulative slipping a digit. The slip never repeats, so it never wins.
    #[test]
    fn a_single_frame_digit_slip_is_not_recorded() {
        let mut m = tracker();
        let pass = |first: &[&str], second: &[&str]| {
            board(
                Some("Randomized Arcathlon"),
                vec![row("Astyanax", first), row("SMB3 (Warpless)", second)],
            )
        };
        m.observe(&pass(&[], &[]), 0, Some(0));
        m.observe(&pass(&[], &[]), 60_000, Some(60_000));
        // Astyanax finishes: 21:48 into the marathon.
        let after_one = Some(21 * 60_000 + 48_000);
        m.observe(&pass(&["21:48", "21:48"], &[]), 120_000, after_one);
        let seen = m.observe(&pass(&["21:48", "21:48"], &[]), 180_000, after_one);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Astyanax");
        // SMB3 finishes at 1:29:33, one pass reading it "1:28:33".
        let total = Some(89 * 60_000 + 33_000);
        let done = |c: &str| pass(&["21:48", "21:48"], &["1:07:45", c]);
        assert!(m.observe(&done("1:28:33"), 240_000, total).is_empty());
        assert!(m.observe(&done("1:29:33"), 300_000, total).is_empty());
        let seen = m.observe(&done("1:29:33"), 360_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].cumulative_ms, 89 * 60_000 + 33_000);
        assert_eq!(seen[0].segment_ms, 67 * 60_000 + 45_000);
        assert!(!seen[0].segment_derived);
    }

    /// The segment column is misread more often than the cumulative one; the
    /// difference between cumulatives is the check, and eventually the answer.
    #[test]
    fn a_segment_that_contradicts_the_cumulatives_is_not_taken() {
        let mut m = tracker();
        let pass = |first: &[&str], second: &[&str]| {
            board(
                Some("Randomized Arcathlon"),
                vec![row("Astyanax", first), row("King Kong 2", second)],
            )
        };
        m.observe(&pass(&[], &[]), 0, Some(0));
        m.observe(&pass(&[], &[]), 60_000, Some(60_000));
        // Row 0 completes first, so row 1's difference is known.
        let after_one = Some(21 * 60_000 + 48_000);
        m.observe(&pass(&["21:48", "21:48"], &[]), 120_000, after_one);
        let seen = m.observe(&pass(&["21:48", "21:48"], &[]), 180_000, after_one);
        assert_eq!(seen.len(), 1);
        // "4:24 26:12" misread as "44:24 26:12": 26:12 - 21:48 is 4:24, so the
        // segment column is wrong and is held back rather than recorded.
        let total = Some(26 * 60_000 + 12_000);
        let done = pass(&["21:48", "21:48"], &["44:24", "26:12"]);
        for t in 1..=4 {
            assert!(m.observe(&done, 180_000 + t * 60_000, total).is_empty());
        }
        let seen = m.observe(&done, 600_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].segment_ms, 4 * 60_000 + 24_000);
        assert!(seen[0].segment_derived);
    }

    /// What is already in the database is not recorded again after a restart.
    #[test]
    fn seeded_cumulatives_are_not_recorded_twice() {
        let mut m = tracker();
        m.seed(&[1_308_000]);
        let pass = board(
            Some("Randomized Arcathlon"),
            vec![row("Astyanax", &[]), row("King Kong 2", &[])],
        );
        m.observe(&pass, 0, Some(0));
        m.observe(&pass, 60_000, Some(60_000));
        let done = board(
            Some("Randomized Arcathlon"),
            vec![
                row("Astyanax", &["21:48", "21:48"]),
                row("King Kong 2", &[]),
            ],
        );
        m.observe(&done, 120_000, Some(1_308_000));
        assert!(m.observe(&done, 180_000, Some(1_308_000)).is_empty());
    }

    /// A "???" row that gains a name is the game being drawn, and the slot is
    /// the same slot.
    #[test]
    fn an_undrawn_row_gaining_a_name_keeps_its_slot() {
        let mut m = tracker();
        let before = board(
            Some("Randomized Arcathlon"),
            vec![row("Astyanax", &["21:48", "21:48"]), row("22?", &[])],
        );
        m.observe(&before, 0, Some(1_308_000));
        m.observe(&before, 60_000, Some(1_308_000));
        let after = board(
            Some("Randomized Arcathlon"),
            vec![
                row("Astyanax", &["21:48", "21:48"]),
                row("King Kong 2", &["4:24", "26:12"]),
            ],
        );
        let total = Some(26 * 60_000 + 12_000);
        m.observe(&after, 120_000, total);
        let seen = m.observe(&after, 180_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].slot, 1);
        assert_eq!(seen[0].game, "King Kong 2");
        assert_eq!(seen[0].segment_ms, 4 * 60_000 + 24_000);
    }

    /// The real shape of the first game of a randomized day: the board reader
    /// finds rows by their times, so until Astyanax finishes there are no
    /// rows at all, and then there is one, with 21:48 already in it. Measured
    /// on VOD 2858870362, where the row appears at t=1790 and the answer key
    /// puts the finish at 1800.
    #[test]
    fn the_first_row_of_a_randomized_day_arrives_with_its_time() {
        let mut m = tracker();
        let empty = board(Some("Randomized Arcathion"), vec![]);
        for t in 0..6 {
            assert!(m.observe(&empty, t * 60_000, Some(t * 60_000)).is_empty());
        }
        let done = board(
            Some("Randomized Arcathion"),
            vec![row("Astyanax", &["21:48", "21:48"])],
        );
        let total = Some(21 * 60_000 + 48_000);
        assert!(m.observe(&done, 360_000, total).is_empty());
        let seen = m.observe(&done, 420_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Astyanax");
        assert_eq!(seen[0].segment_ms, 21 * 60_000 + 48_000);
    }

    /// The same arrival on a numbered board is ten comparison times, not ten
    /// finished games: they come all at once, and none of them is at the
    /// total.
    #[test]
    fn a_whole_board_arriving_at_once_is_comparison_times() {
        let mut m = tracker();
        let full = board(
            Some("Arcathlon #3"),
            vec![
                row("Arkista's Ring", &["15:02", "15:02"]),
                row("Batman: ROTJ", &["17:07", "32:09"]),
                row("Bionic Commando", &["22:00", "54:10"]),
            ],
        );
        for t in 0..6 {
            assert!(m.observe(&full, t * 60_000, Some(t * 60_000)).is_empty());
        }
    }

    /// A row already carrying a time that the total left behind long ago was
    /// finished before the bot looked; it is not this session's to record.
    #[test]
    fn a_row_the_total_has_left_behind_is_not_recorded() {
        let mut m = tracker();
        let done = board(
            Some("Randomized Arcathion"),
            vec![row("Astyanax", &["21:48", "21:48"])],
        );
        // Joined an hour in: the total is way past Astyanax's 21:48.
        let total = Some(70 * 60_000);
        for t in 0..6 {
            assert!(m.observe(&done, t * 60_000, total).is_empty());
        }
    }

    /// The board of 2927773950 as its first pane passes read it, thirteen
    /// minutes after game 1 ended and seconds after game 2 did: two rows
    /// carrying times, eight without, the total at 48:50.
    fn first_read_late() -> Board {
        let mut rows = vec![
            row("Castlevania Ill", &["40:06", "40:06"]),
            row("Duck Tales", &["8:40", "48:47"]),
        ];
        for name in ["Joumey to Silius", "Kabuki Quantum Fighter", "Metroid"] {
            rows.push(row(name, &["-", "-"]));
        }
        board(Some("Arcathion #5"), rows)
    }

    /// What a tracker files of that board over its first minutes, told where
    /// the session's clock began.
    fn filed_late(watched_from: Option<i64>, m: &mut Marathon) -> Vec<(usize, i64, i64)> {
        let mut out = Vec::new();
        for n in 0..8 {
            m.watched_from(watched_from);
            let total = Some(48 * 60_000 + 50_000 + n * 30_000);
            for c in m.observe(&first_read_late(), n * 30_000, total) {
                out.push((c.slot, c.segment_ms, c.cumulative_ms));
            }
        }
        out
    }

    /// The board is first read long after the first game ended, by a session
    /// that has read the total off the timer since it stood at zero. Nothing
    /// on that board was finished before the bot looked: both rows are filed,
    /// the first on its own two columns with the total nine minutes past it.
    #[test]
    fn a_session_that_watched_from_zero_files_the_rows_it_first_reads_late() {
        let (first, second) = (40 * 60_000 + 6_000, 48 * 60_000 + 47_000);
        assert_eq!(
            filed_late(Some(3_100), &mut tracker()),
            vec![(0, first, first), (1, 8 * 60_000 + 40_000, second)]
        );
    }

    /// The rule the replay starts at second 0 for still holds wherever the
    /// session did not watch from the start: one that came to the event at
    /// 38:20 (and nothing says the clock it follows is not a comparison's),
    /// one with no word about its clock at all, and a tracker rebuilt over
    /// what the broadcast has already filed. None of them files game 1.
    #[test]
    fn a_session_that_came_late_still_takes_what_it_finds_for_finished() {
        let no_first = |filed: Vec<(usize, i64, i64)>| filed.iter().all(|f| f.0 != 0);
        assert!(no_first(filed_late(
            Some(38 * 60_000 + 20_000),
            &mut tracker()
        )));
        assert!(no_first(filed_late(None, &mut tracker())));
        let mut rebuilt = tracker();
        rebuilt.seed(&[48 * 60_000 + 47_000]);
        assert!(filed_late(Some(3_100), &mut rebuilt).is_empty());
        let mut carried = tracker();
        carried.resume(Arc::default(), &[]);
        assert!(no_first(filed_late(Some(3_100), &mut carried)));
    }

    /// A board that arrives with its comparisons is not one whose times are
    /// all finishes, whatever the session watched. Arcathlon #1 run again,
    /// first read in the second game with him behind his pace: Batman shows
    /// today's 13:58, Castlevania the comparison he has not beaten — behind
    /// the clock, and two seconds from what the arithmetic above it wants —
    /// and Ninja Gaiden a comparison the clock has not reached. That last
    /// row is what says the board carries comparisons, and with it on the
    /// pass every row is a baseline, as it always was.
    #[test]
    fn a_comparison_board_is_not_filed_off_its_first_reading() {
        let mut m = tracker();
        let compared = board(
            Some("Arcathion"),
            vec![
                row("Batman", &["13:58", "13:58"]),
                row("Castlevania", &["17:42", "31:38"]),
                row("Ninja Gaiden", &["12:04", "43:42"]),
            ],
        );
        for n in 0..8 {
            m.watched_from(Some(0));
            let total = Some(36 * 60_000 + n * 30_000);
            let got = m.observe(&compared, n * 30_000, total);
            assert!(got.is_empty(), "pass {n}: {got:?}");
        }
    }

    /// The first row alone, as 2926878392's board stood for the half hour
    /// before it was first read, on most passes with one of its two cells:
    /// such a pass says nothing, and the row is filed once two passes that
    /// read both have agreed, however far on the total is by then.
    #[test]
    fn the_first_row_read_late_waits_for_both_its_columns() {
        let mut m = tracker();
        let one = board(Some("Asrcathion #4"), vec![row("Astyanax", &["26:03"])]);
        let both = board(
            Some("Arcathion #4"),
            vec![row("Astyanax", &["26:03", "26:03"])],
        );
        let mut out = Vec::new();
        for (n, b) in [&one, &one, &both, &one, &one, &one, &both, &one]
            .into_iter()
            .enumerate()
        {
            let n = n as i64;
            m.watched_from(Some(0));
            out.extend(m.observe(b, n * 60_000, Some(56 * 60_000 + n * 60_000)));
            assert_eq!(out.len(), usize::from(n >= 6), "pass {n}");
        }
        assert_eq!(out[0].cumulative_ms, 26 * 60_000 + 3_000);
        assert_eq!(out[0].segment_ms, 26 * 60_000 + 3_000);
        // Filed on the pass at 6:00 with the total at 1:02:00, and dated back
        // by the 35:57 the total has run since the row's 26:03.
        assert_eq!(
            out[0].ended_at_ms,
            6 * 60_000 - (62 * 60_000 - (26 * 60_000 + 3_000))
        );
    }

    /// A row that was already finished when the board came into view, read
    /// off VOD 2827296024 pass by pass: its 23:19 comes back "23:10" on two
    /// consecutive ten-second passes and 23:19 on every other. Two readings
    /// ten seconds apart are one observation of the same pixels, and a real
    /// completion never goes back to the value it replaced.
    #[test]
    fn a_misread_that_repeats_on_the_next_pass_is_still_a_misread() {
        let mut m = tracker();
        let pass = |c: &str| {
            board(
                Some("Arcathion #4"),
                vec![
                    row("Astyanax", &["23:19", c]),
                    row("Castlevania II", &["46:59", "1:10:19"]),
                ],
            )
        };
        // The marathon is well past this row: he is playing game two.
        let total = Some(31 * 60_000);
        let seq = [
            (0, "23:19"),
            (10_000, "23:19"),
            (20_000, "23:19"),
            (30_000, "23:10"),
            (40_000, "23:10"),
            (50_000, "23:19"),
            (60_000, "23:19"),
            (70_000, "23:19"),
        ];
        for (t, c) in seq {
            assert!(
                m.observe(&pass(c), t, total).is_empty(),
                "nothing was finished at {t}"
            );
        }
        // Even if the slip came back much later, the row has shown its real
        // value in between and the count starts again.
        for t in 8..14 {
            assert!(m.observe(&pass("23:19"), t * 60_000, total).is_empty());
        }
        assert!(m.observe(&pass("23:10"), 840_000, total).is_empty());
        assert!(m.observe(&pass("23:19"), 900_000, total).is_empty());
        assert!(m.observe(&pass("23:10"), 960_000, total).is_empty());
    }

    /// Where the board cannot speak for a row itself, the marathon total is
    /// the whole basis for telling a result from a comparison time — and here
    /// it cannot: the row above was finished before this tracker started, so
    /// nothing above the candidate is a cumulative it measured. A pass that
    /// could not read the timer therefore records nothing, and the pass that
    /// can, later, records everything, because the board keeps a completed
    /// row's time.
    #[test]
    fn nothing_is_recorded_without_a_marathon_total() {
        let mut m = tracker();
        let pass = |c: &[&str]| {
            board(
                Some("Arcathlon #4"),
                vec![
                    row("Astyanax", &["23:19", "23:19"]),
                    row("Castlevania II", c),
                ],
            )
        };
        m.observe(&pass(&["46:59", "1:10:19"]), 0, None);
        m.observe(&pass(&["46:59", "1:10:19"]), 60_000, None);
        // The row changes, over and over, with no total to judge it by.
        for t in 2..8 {
            assert!(m
                .observe(&pass(&["47:10", "1:10:30"]), t * 60_000, None)
                .is_empty());
        }
        // The timer comes back, standing where the board says the game ended.
        let total = Some(70 * 60_000 + 30_000);
        let seen = m.observe(&pass(&["47:10", "1:10:30"]), 480_000, total);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Castlevania II");
    }

    /// The timer is a reading, and it fails the way readings fail: when the
    /// big clock goes illegible tesseract does not stop answering, it parses
    /// the wreckage. So the marathon total arrives minutes or hours from the
    /// truth and different every pass, and it vetoes every completion left in
    /// the day — four of ten games on VOD 2839800169, four of ten again on
    /// 2816723472 and 2852473277.
    ///
    /// The board is the better witness there. Once the tracker has watched the
    /// row above finish, the next row's cumulative and its own segment column
    /// are one equation with a number the tracker measured on the other side
    /// of it, and a row that satisfies it is finished whatever the timer says.
    #[test]
    fn the_board_speaks_for_a_completion_a_broken_timer_would_veto() {
        // VOD 2839800169's first two rows: Castlevania III's comparison
        // 34:41 becoming his 41:23, then Duck Tales' 42:54 becoming 49:45 —
        // and 49:45 - 41:23 is the 8:22 the board rounds to the 8:21 it
        // prints in the segment column.
        let pass = |first: &[&str], second: &[&str]| {
            board(
                Some("Arcathion #5"),
                vec![row("Castlevania III", first), row("Duck Tales", second)],
            )
        };
        // Readings the run loop really handed the tracker after that day's
        // timer went illegible, in the order it gave them.
        let wreckage = [5_058_i64, 155_888_000, 3_558_020];
        let first_done = Some(2_483_000);
        let run = |totals: [Option<i64>; 2]| -> Vec<Completion> {
            let mut m = tracker();
            for t in 0..2 {
                m.observe(
                    &pass(&["34:41", "34:41"], &["8:13", "42:54"]),
                    t * 60_000,
                    Some(t * 60_000),
                );
            }
            // Row 0 finishes while the timer still reads.
            m.observe(
                &pass(&["41:23", "41:23"], &["8:13", "42:54"]),
                120_000,
                first_done,
            );
            let seen = m.observe(
                &pass(&["41:23", "41:23"], &["8:13", "42:54"]),
                180_000,
                first_done,
            );
            assert_eq!(seen.len(), 1, "row 0 with a working timer");
            // Then row 1 finishes, with whatever the timer has become.
            let done = pass(&["41:23", "41:23"], &["8:21", "49:45"]);
            let seen = m.observe(&done, 240_000, totals[0]);
            assert!(seen.is_empty(), "one reading is still not a completion");
            m.observe(&done, 300_000, totals[1])
        };
        // A total hours behind the truth, then one hours ahead of it: either
        // one on its own vetoes the completion, and the board overrules both.
        for pair in [
            [Some(wreckage[0]), Some(wreckage[1])],
            [Some(wreckage[1]), Some(wreckage[2])],
            // And no reading at all, which is how a broadcast that ends while
            // the pane is unreadable loses its last game — VOD 2844298651's
            // Wizards and Warriors, VOD 2856167316's Mega Man 4.
            [None, None],
        ] {
            let seen = run(pair);
            assert_eq!(seen.len(), 1, "the board vouches for it: {seen:?}");
            assert_eq!(seen[0].game, "Duck Tales");
            assert_eq!(seen[0].segment_ms, 501_000);
            assert_eq!(seen[0].cumulative_ms, 2_985_000);
            assert!(!seen[0].segment_derived);
        }
    }

    /// What the board vouching for a row may not become: a way past the
    /// guards. It speaks only where the row ABOVE is a cumulative this tracker
    /// watched reach its end, and only where this row's own segment column is
    /// that difference — the two damaged in exactly compensating ways is not
    /// what OCR damage looks like.
    #[test]
    fn the_board_vouches_only_for_a_row_it_can_do_the_arithmetic_for() {
        // A mid-event join: the rows above were finished before this tracker
        // started, so they are baselines, not measurements. VOD 2827296024's
        // Cowboy Kid row, whose lost minus sign files its SEGMENT as a
        // cumulative, is refused here for ever however well the columns fit.
        let mut m = tracker();
        let joined = |third: &[&str]| {
            board(
                Some("Arcathion #4"),
                vec![
                    row("Astyanax", &["23:19", "23:19"]),
                    row("Castlevania II", &["46:59", "1:10:19"]),
                    row("Cowboy Kid", third),
                ],
            )
        };
        let total = Some(14_250_000);
        for t in 0..2 {
            assert!(m
                .observe(&joined(&["-2.35", "28:03", "1:38:23"]), t * 60_000, total)
                .is_empty());
        }
        for t in 2..10 {
            assert!(
                m.observe(&joined(&["2.35", "28:03"]), t * 60_000, total)
                    .is_empty(),
                "nothing above this row is one the tracker measured, at {t}"
            );
        }
        // And a row whose two columns do not agree: the cumulative says this
        // game took 8:22, its own segment column says 40 minutes. The board is
        // vouching for nothing, so only the timer could speak, and it is the
        // wreckage a dead timer parses to.
        let mut m = tracker();
        let pass = |first: &[&str], second: &[&str]| {
            board(
                Some("Arcathion #5"),
                vec![row("Castlevania III", first), row("Duck Tales", second)],
            )
        };
        for t in 0..2 {
            m.observe(
                &pass(&["34:41", "34:41"], &["8:13", "42:54"]),
                t * 60_000,
                Some(t * 60_000),
            );
        }
        let first_done = Some(2_483_000);
        let after_one = pass(&["41:23", "41:23"], &["8:13", "42:54"]);
        m.observe(&after_one, 120_000, first_done);
        assert_eq!(m.observe(&after_one, 180_000, first_done).len(), 1);
        let mismatched = pass(&["41:23", "41:23"], &["40:00", "49:45"]);
        for t in 4..12 {
            assert!(
                m.observe(&mismatched, t * 60_000, Some(5_058)).is_empty(),
                "the columns disagree, so only the timer could speak, at {t}"
            );
        }
    }

    /// Rows run in order down the board, so a cumulative that would land
    /// above a row already recorded above it is cells read off the wrong row.
    #[test]
    fn a_cumulative_out_of_order_with_the_recorded_rows_is_refused() {
        let mut m = tracker();
        let pass = |first: &[&str], second: &[&str]| {
            board(
                Some("Randomized Arcathlon"),
                vec![row("Astyanax", first), row("King Kong 2", second)],
            )
        };
        m.observe(&pass(&[], &[]), 0, Some(0));
        m.observe(&pass(&[], &[]), 60_000, Some(60_000));
        let after_one = Some(21 * 60_000 + 48_000);
        m.observe(&pass(&["21:48", "21:48"], &[]), 120_000, after_one);
        assert_eq!(
            m.observe(&pass(&["21:48", "21:48"], &[]), 180_000, after_one)
                .len(),
            1
        );
        // Row 1 reads a cumulative EARLIER than the row above it, which the
        // board's own ordering rules out.
        let bad = pass(&["21:48", "21:48"], &["4:24", "12:45"]);
        for t in 4..10 {
            assert!(m.observe(&bad, t * 60_000, Some(1_400_000)).is_empty());
        }
    }

    /// A marathon board whose title came back as one of its own rows — which
    /// a real pass did, titling an Arcathlon board "'King Kong" — is still a
    /// marathon board, because the rows say so and the title is only asked
    /// which event it is.
    #[test]
    fn the_rows_say_what_the_board_is_when_the_title_cannot() {
        let cfg = board_config();
        let marathon_rows = || {
            vec![
                row("Astyanax", &["21:48", "21:48"]),
                row("King Kong 2", &["4:24", "26:12"]),
                row("SMB3 (Warpless)", &["1:03:20", "1:29:33"]),
                row("Batman: ROTJ", &["15:43", "1:45:16"]),
            ]
        };
        // The title is useless; the rows are not.
        assert!(matches!(
            classify(&board(Some("\u{2018}King Kong"), marathon_rows()), &cfg, None),
            Verdict::Board(a) if a.name == "Arcathlon"
        ));
        // No title at all: the same, since only one entry tracks boards.
        assert!(matches!(
            classify(&board(None, marathon_rows()), &cfg, None),
            Verdict::Board(a) if a.name == "Arcathlon"
        ));
        // One game's segments end it, whatever the title says.
        let acts: Vec<BoardRow> = (0..6)
            .map(|i| {
                row(
                    &format!("Act {}", i + 1),
                    &["1:00.0", &format!("{}:00.0", (i + 1) * 2)],
                )
            })
            .collect();
        assert!(matches!(
            classify(&board(Some("\u{2018}King Kong"), acts), &cfg, None),
            Verdict::Other
        ));
        // A board with nothing readable changes nothing.
        assert!(matches!(
            classify(&board(Some("Ninja Gaiden (NES"), vec![]), &cfg, None),
            Verdict::Silent
        ));
    }

    /// A marathon board can read as a run board, and did for twenty passes
    /// running. Two of the day's ten games were "Ninja Gaiden III" and
    /// "Ninja Gaiden II"; two edits apart, the signature groups them as one
    /// damaged label, and three named rows with two in one group are one
    /// game's segments. A board still carrying the marathon's own rows may
    /// not end it, whatever it measures like.
    #[test]
    fn a_run_shaped_reading_of_the_marathons_own_board_does_not_end_it() {
        let cfg = board_config();
        // VOD 2833684629, t=2950 s, verbatim.
        let pass = || {
            let mut rows = vec![
                row("Ninja Gaiden III", &["15:52", "15:52"]),
                row("SMB 2", &["11:25", "27:18"]),
                row("Ninja Gaiden Il", &[]),
            ];
            rows.extend((0..7).map(|_| row("22?", &[])));
            board(Some("Randomized Arcathion"), rows)
        };
        assert!(
            matches!(BoardSignature::of(&pass()).shape(), Shape::Run { .. }),
            "the signature really does read this marathon board as a run board"
        );
        // With no marathon in force, that reading stands: nothing is claimed.
        assert!(matches!(classify(&pass(), &cfg, None), Verdict::Other));
        // With one whose rows these are, the board changes nothing — and the
        // rows are still read, which is how the day's third game gets
        // recorded at all.
        let mut m = tracker();
        m.observe(&pass(), 0, Some(1_278_930));
        assert!(matches!(classify(&pass(), &cfg, Some(&m)), Verdict::Silent));
        // The board he really does switch to at the end of the day names
        // none of them, and that ends it.
        let acts: Vec<BoardRow> = (0..6)
            .map(|i| {
                row(
                    &format!("Act {}", i + 1),
                    &["1:00.0", &format!("{}:00.0", (i + 1) * 2)],
                )
            })
            .collect();
        assert!(matches!(
            classify(&board(Some("Ninja Gaiden (NES)"), acts), &cfg, Some(&m)),
            Verdict::Other
        ));
    }

    /// The first game of a randomized day finishes while its row is the only
    /// one on the board — the others are "???" and the board reader finds
    /// rows by their times — so there are not three names for the signature
    /// to measure and the rows cannot yet say what the board is. The title
    /// can, and it is allowed to START a marathon on that evidence. It is
    /// never allowed to end one: only the rows do that.
    #[test]
    fn the_title_starts_a_marathon_the_rows_cannot_speak_for() {
        let cfg = board_config();
        let alone = |title: Option<&str>| board(title, vec![row("Astyanax", &["21:48", "21:48"])]);
        assert!(matches!(
            BoardSignature::of(&alone(Some("Randomized Arcathion"))).shape(),
            Shape::Unknown
        ));
        assert!(matches!(
            classify(&alone(Some("Randomized Arcathion")), &cfg, None),
            Verdict::Board(a) if a.name == "Arcathlon"
        ));
        // Without a title naming one, an unreadable board is still no
        // evidence about anything.
        assert!(matches!(
            classify(&alone(None), &cfg, None),
            Verdict::Silent
        ));
        // A run board never starts a marathon, however the title reads.
        let acts: Vec<BoardRow> = (0..6)
            .map(|i| {
                row(
                    &format!("Act {}", i + 1),
                    &["1:00.0", &format!("{}:00.0", (i + 1) * 2)],
                )
            })
            .collect();
        assert!(matches!(
            classify(&board(Some("Randomized Arcathion"), acts), &cfg, None),
            Verdict::Other
        ));
        // And the point of all this: started in time, the completion is
        // recognised. Measured on VOD 2858870362, where the row appears at
        // t=1790 with the marathon total standing at its 21:48.
        let mut m = tracker();
        let total = Some(1_309_320);
        let seen = alone(Some("Randomized Arcathion"));
        assert!(m.observe(&seen, 1_790_000, total).is_empty());
        let done = m.observe(&seen, 1_850_000, total);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].game, "Astyanax");
        assert_eq!(done[0].segment_ms, 1_308_000);
    }

    /// A restart mid-event: the rows already finished carry their times from
    /// the first pass this tracker sees, so they never CHANGE and never
    /// reach the point where what is already in the database is checked.
    /// The only reading of such a row that can get that far is a misreading
    /// — VOD 2833684629's row 1 reads "18:52" for 15:52 on every other pass
    /// — and it lands as a second finished run of a game already recorded,
    /// at a time the runner never posted.
    #[test]
    fn a_restart_does_not_record_a_finished_row_again() {
        let mut m = tracker();
        // Ninja Gaiden III, 15:52, recorded before the restart.
        m.seed(&[952_000]);
        let pass = |first: &[&str]| {
            board(
                Some("Randomized Arcathion"),
                vec![
                    row("Ninja Gaiden III", first),
                    row("SMB 2", &["11:25", "27:18"]),
                    row("Ninja Gaiden II", &[]),
                ],
            )
        };
        // He is deep into the third game: the total has left both finished
        // rows far behind, which is what a restart mid-event looks like.
        let total = Some(3_600_000);
        let mut filed = Vec::new();
        // Two passes settle the row's baseline at its real, recorded value.
        for t in 0..2 {
            filed.extend(m.observe(&pass(&["15:52", "15:52"]), t * 60_000, total));
        }
        // The documented misreading, twice, a minute apart — enough votes and
        // enough spread — and then the pane thins to the row being played and
        // the row's cells go unread, which does not clear the votes.
        for t in 2..4 {
            filed.extend(m.observe(&pass(&["15:52", "18:52"]), t * 60_000, total));
        }
        for t in 4..9 {
            filed.extend(m.observe(&pass(&[]), t * 60_000, total));
        }
        assert!(
            filed.iter().all(|c| c.slot != 0),
            "a row already in the database is not recorded again: {filed:?}"
        );
        // SMB 2 is not in the database and its 27:18 continues Ninja Gaiden
        // III's recorded 15:52 by its own 11:25 to the second: a game this
        // run finished while the bot was down, filed once, not lost.
        assert_eq!(
            filed
                .iter()
                .map(|c| (c.slot, c.cumulative_ms, c.segment_ms))
                .collect::<Vec<_>>(),
            vec![(1, 1_638_000, 685_000)]
        );
    }

    /// A baseline settles the way a completion does: two readings a good
    /// minute apart. It is the same decision — what the row showed before
    /// anything happened to it — and a baseline off two consecutive
    /// ten-second passes of the same pixels is the misreading that turns the
    /// row's real value into a change.
    #[test]
    fn a_baseline_needs_the_spread_a_cumulative_needs() {
        let mut m = tracker();
        let pass = |first: &[&str], cum: &str| {
            board(
                Some("Arcathion #4"),
                vec![
                    row("Astyanax", first),
                    row("Castlevania II", &["46:59", cum]),
                ],
            )
        };
        let cmp = &["20:00", "20:00"][..];
        // Two consecutive ten-second passes read row two "1:10:10"; on every
        // other pass of the broadcast it is 1:10:19, its comparison time.
        // Ten seconds apart is one look at the same pixels.
        m.observe(&pass(cmp, "1:10:10"), 0, Some(0));
        m.observe(&pass(cmp, "1:10:10"), 10_000, Some(10_000));
        m.observe(&pass(cmp, "1:10:19"), 120_000, Some(120_000));
        m.observe(&pass(cmp, "1:10:19"), 180_000, Some(180_000));
        // Astyanax finishes at 23:19, so the row below it now has a
        // cumulative this tracker measured to check itself against — and
        // 1:10:19 less 23:19 is the 46:59 its own segment column prints, so
        // the board would vouch for it outright.
        let done = &["23:19", "23:19"][..];
        m.observe(&pass(done, "1:10:19"), 240_000, Some(1_399_000));
        let seen = m.observe(&pass(done, "1:10:19"), 300_000, Some(1_399_000));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Astyanax");
        // Row two is showing what it always showed. With the baseline
        // settled off those two ten-second passes it would be a change
        // instead, and a finished game the runner is still playing.
        for t in 6..14 {
            let seen = m.observe(&pass(done, "1:10:19"), t * 60_000, Some(2_400_000));
            assert!(seen.is_empty(), "at {t}: {seen:?}");
        }
    }

    /// The pane's footer leaks in as a row of its own — "al", "a", "Previous
    /// Segment", no cells at all — and lands on the board's last row. That is
    /// a row nothing was read off, not a row with no time, and reading it as
    /// the second settles the last row's baseline as EMPTY: every later
    /// reading of its comparison time is then a change, and the marathon
    /// total sweeps past that comparison on its way down the board.
    ///
    /// VOD 2832855402's Strider row, verbatim. He never played Strider; the
    /// tracker recorded it at 3:24:31, and Rockin' Kats' genuine 3:29:56 on
    /// the row above was refused for the rest of the event.
    #[test]
    fn the_panes_footer_on_a_row_is_not_a_row_with_no_time() {
        let mut m = tracker();
        let pass = |last: BoardRow| {
            board(
                Some("Arcathion #9"),
                vec![row("River City Ransom", &["10:15", "2:57:42"]), last],
            )
        };
        // The cumulative column of the last row is legible on a handful of
        // passes and no more; the footer lands on it twice; and the marathon
        // total climbs, at the end sweeping through 3:24, which is where a
        // comparison time of 3:24:31 looks most like a result.
        let seq: [(i64, i64, BoardRow); 8] = [
            (0, 3_600_000, row("Strider", &["5:34"])),
            (60_000, 3_660_000, row("Strider", &["5:34", "3:24:31"])),
            (120_000, 3_720_000, row("\u{201c}al", &[])),
            (180_000, 3_780_000, row("al", &[])),
            (240_000, 3_840_000, row("Strider", &["5:34"])),
            (300_000, 3_900_000, row("Strider", &["5:34", "3:24:31"])),
            (360_000, 12_228_000, row("Strider", &["5:34", "3:24:31"])),
            (420_000, 12_240_000, row("Strider", &["5:34", "3:24:31"])),
        ];
        for (t, total, last) in seq {
            let seen = m.observe(&pass(last), t, Some(total));
            assert!(seen.is_empty(), "nothing was finished at {t}: {seen:?}");
        }
        for t in 8..16 {
            let seen = m.observe(
                &pass(row("Strider", &["5:34", "3:24:31"])),
                t * 60_000,
                Some(12_240_000),
            );
            assert!(seen.is_empty(), "nor at {t}: {seen:?}");
        }
        // A "???" row with no cells is the opposite case and still means
        // what it says: a slot not yet drawn has no time.
        let mut r = tracker();
        let undrawn = |first: &[&str]| {
            board(
                Some("Randomized Arcathion"),
                vec![row("Astyanax", first), row("22?", &[])],
            )
        };
        r.observe(&undrawn(&[]), 0, Some(0));
        r.observe(&undrawn(&[]), 60_000, Some(60_000));
        let done = Some(1_308_000);
        r.observe(&undrawn(&["21:48", "21:48"]), 120_000, done);
        assert_eq!(
            r.observe(&undrawn(&["21:48", "21:48"]), 180_000, done)
                .len(),
            1
        );
    }

    /// The row's own segment column is a second opinion on its cumulative,
    /// and where it has settled it outranks one. VOD 2820695807's Mighty
    /// Final Fight row: its comparison 3:29:00 came back "3:20:00" on odd
    /// passes all day, two of them a minute apart while the marathon total
    /// swept through 3:20 — every other guard satisfied. Its segment column
    /// read 20:34 throughout, where the arithmetic from the row above wanted
    /// 16:16. The row really finished two hours later at 3:24:57, printing
    /// the 21:12 the arithmetic wanted then.
    ///
    /// The row under test and the row above it are that broadcast's, to the
    /// second; the six rows above THOSE are collapsed into its first game,
    /// so that the board's arithmetic closes the way a real one does.
    #[test]
    fn a_settled_segment_column_refuses_the_cumulative_it_contradicts() {
        let mut m = tracker();
        let pass = |second: &[&str], last: &[&str]| {
            board(
                Some("Arcathion #8"),
                vec![
                    row("Clash at Demonhead", &["31:25", "31:25"]),
                    row("Mega Man 5", second),
                    row("Mighty Final Fight", last),
                ],
            )
        };
        let cmp = &["20:34", "3:29:00"][..];
        let mm5 = &["2:35:39", "3:08:26"][..];
        for t in 0..2 {
            m.observe(&pass(mm5, cmp), t * 60_000, Some(1_885_000));
        }
        // Mega Man 5 finishes at 3:03:44, which anchors the row below it.
        let done5 = &["2:32:19", "3:03:44"][..];
        let after = Some(11_024_000);
        m.observe(&pass(done5, cmp), 120_000, after);
        assert_eq!(m.observe(&pass(done5, cmp), 180_000, after).len(), 1);
        // The misreading, over and over, a minute apart, with the marathon
        // total sweeping right through it — and between them the passes
        // where the row.s cumulative column did not read at all, which is no
        // evidence and so does not put the count back.
        let slipped = &["20:34", "3:20:00"][..];
        let sweeping = Some(12_166_000);
        for t in 4..12 {
            let seen = m.observe(&pass(done5, slipped), t * 60_000, sweeping);
            assert!(seen.is_empty(), "the segment column says otherwise, at {t}");
            let seen = m.observe(&pass(done5, &["20:34"]), t * 60_000 + 30_000, sweeping);
            assert!(
                seen.is_empty(),
                "nor on the pass after it, at {t}: {seen:?}"
            );
        }
        // And the real completion, whose columns agree, is still recorded.
        let done = &["21:12", "3:24:57"][..];
        let end = Some(12_297_000);
        m.observe(&pass(done5, done), 720_000, end);
        let seen = m.observe(&pass(done5, done), 780_000, end);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Mighty Final Fight");
        assert_eq!(seen[0].cumulative_ms, 12_297_000);
        assert_eq!(seen[0].segment_ms, 1_272_000);
        assert!(!seen[0].segment_derived);
    }

    /// A completion recorded in error must not take a real one down with it.
    /// The rows run in order, so a row recorded BELOW at an earlier time
    /// contradicts a candidate above — and where the board's own arithmetic
    /// vouches for the candidate, the row below is the one to doubt.
    ///
    /// VOD 2832855402: its last row was recorded at a comparison time of
    /// 3:24:31 the runner never ran, and Rockin' Kats' genuine 3:29:56 on
    /// the row above was refused for the rest of the event.
    #[test]
    fn a_completion_recorded_in_error_below_does_not_hide_a_real_one_above() {
        let pass = |first: &[&str], second: &[&str]| {
            board(
                Some("Arcathion #9"),
                vec![
                    row("Adventure Island 4", &["36:33", "36:33"]),
                    row("River City Ransom", first),
                    row("Rockin' Kats", second),
                    row("Strider", &["5:34", "3:24:31"]),
                ],
            )
        };
        let cmp1 = &["2:11:53", "2:50:14"][..];
        let cmp2 = &["28:27", "3:18:42"][..];
        // River City Ransom finishes at 2:57:42, which the tracker measures.
        let run = |mismatched: bool| -> Vec<Completion> {
            let mut m = tracker();
            for t in 0..2 {
                m.observe(&pass(cmp1, cmp2), t * 60_000, Some(2_193_000));
            }
            let rcr = &["2:21:09", "2:57:42"][..];
            m.observe(&pass(rcr, cmp2), 120_000, Some(10_662_000));
            let seen = m.observe(&pass(rcr, cmp2), 180_000, Some(10_662_000));
            assert_eq!(seen.len(), 1, "River City Ransom: {seen:?}");
            // Whatever put it there — and on this broadcast it was the last
            // row's comparison time read as a change — the last row is now
            // recorded at 3:24:31, EARLIER than the row above it finishes.
            m.slots[3].recorded = Some(12_271_000);
            // Rockin' Kats then finishes at 3:29:56. Its segment column
            // prints the 32:14 that 3:29:56 less River City Ransom's
            // measured 2:57:42 comes to — or, when the test asks for it,
            // something else entirely.
            let done: &[&str] = if mismatched {
                &["40:00", "3:29:56"]
            } else {
                &["32:14", "3:29:56"]
            };
            let end = Some(12_596_000);
            let mut out = Vec::new();
            for t in 4..12 {
                out.extend(m.observe(&pass(rcr, done), t * 60_000, end));
            }
            out
        };
        let seen = run(false);
        assert_eq!(seen.len(), 1, "the board vouches for it: {seen:?}");
        assert_eq!(seen[0].game, "Rockin' Kats");
        assert_eq!(seen[0].cumulative_ms, 12_596_000);
        assert_eq!(seen[0].segment_ms, 1_934_000);
        // What the board does NOT vouch for stays refused: the row below
        // contradicts it and nothing else speaks for it.
        assert!(
            run(true).is_empty(),
            "the columns disagree, so the row below stands"
        );
    }

    /// Joining an event mid-way — a crash restart, a rollout, a stream
    /// reconnect — is the ordinary live case, and there nothing above the
    /// row being played has been recorded, so nothing constrains a number
    /// read off the wrong column. VOD 2827296024's Cowboy Kid row prints
    /// "-2.35", "28:03", "1:38:23"; the pane loses the leading minus on many
    /// passes, the last two cells become the delta and the SEGMENT, and
    /// 28:03 was recorded as the cumulative with 2.35 s as the game's time —
    /// while the marathon total stood at 3:57:30.
    #[test]
    fn a_cumulative_hours_behind_the_total_is_not_a_completion() {
        let mut m = tracker();
        let pass = |third: &[&str], fourth: &[&str]| {
            board(
                Some("Arcathion #4"),
                vec![
                    row("Astyanax", &["23:19", "23:19"]),
                    row("Castlevania II", &["46:59", "1:10:19"]),
                    row("Cowboy Kid", third),
                    row("Shadowgate", fourth),
                ],
            )
        };
        let total = Some(14_250_000);
        let read = &["-2.35", "28:03", "1:38:23"][..];
        for t in 0..2 {
            assert!(m.observe(&pass(read, &[]), t * 60_000, total).is_empty());
        }
        // The minus goes, over and over. It is not a change in the row.
        for t in 2..10 {
            assert!(
                m.observe(&pass(&["2.35", "28:03"], &[]), t * 60_000, total)
                    .is_empty(),
                "nothing was finished at {t}"
            );
        }
        // The game he is playing still records the moment it ends, which is
        // what the bound must not cost: its cumulative is AT the total.
        let done = &["13:32", "4:11:02"][..];
        let end = Some(15_062_000);
        assert!(m.observe(&pass(read, done), 600_000, end).is_empty());
        let seen = m.observe(&pass(read, done), 660_000, end);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].game, "Shadowgate");
        assert_eq!(seen[0].segment_ms, 812_000);
    }

    // ---- whole broadcasts, replayed pass by pass -------------------------
    //
    // A fixture is every pane pass of one real marathon, as the board reader
    // read it, with the marathon total the timer last gave within the
    // previous 30 s — exactly what the run loop hands `observe` — and the
    // ten games of that day from a hand-verified answer key. Synthetic tests
    // say what the rules are; these say the rules survive a whole broadcast
    // of the OCR damage a real board takes.

    #[derive(serde::Deserialize)]
    struct Fixture {
        name: String,
        passes: Vec<FPass>,
        expect: Vec<FGame>,
    }

    #[derive(serde::Deserialize)]
    struct FPass {
        t_ms: i64,
        total_ms: Option<i64>,
        title: Option<String>,
        rows: Vec<FRow>,
    }

    #[derive(serde::Deserialize)]
    struct FRow {
        name: Option<String>,
        cells: Vec<String>,
    }

    #[derive(serde::Deserialize)]
    struct FGame {
        order: usize,
        /// The game, spelled the way this board prints it.
        game: String,
        /// The spelling the tracker is expected to file the run under, where
        /// that is not the board's own: the roster's name for the game, for a
        /// board that abbreviates it ("Super Mario Bros 2" for "SMB 2"), and
        /// the reading itself where no roster covers the board at all.
        /// Absent means the two are the same. `runs.game` is grouped by exact
        /// string, so this is checked exactly: a change in where a row's
        /// history goes must not pass unremarked.
        #[serde(default)]
        filed_as: Option<String>,
        segment: String,
        cumulative: String,
        ended_s: i64,
    }

    impl FGame {
        fn filed_as(&self) -> &str {
            self.filed_as.as_deref().unwrap_or(&self.game)
        }
    }

    /// A board that is plainly a marathon's: four different games over a
    /// running total.
    fn marathon_rows() -> Vec<BoardRow> {
        vec![
            row("Astyanax", &["21:48", "21:48"]),
            row("King Kong 2", &["4:24", "26:12"]),
            row("SMB3 (Warpless)", &["1:03:20", "1:29:33"]),
            row("Batman: ROTJ", &["15:43", "1:45:16"]),
        ]
    }

    /// The configuration the fixtures are replayed against: one entry that
    /// tracks boards, pointed at the rosters the deployment ships, which is
    /// what a deployment following this streamer has.
    fn board_config() -> Config {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        cfg.games = vec![GameAlias {
            name: "Arcathlon".into(),
            category: Some("10 games".into()),
            r#match: vec!["arcath".into(), "randomized".into()],
            mode: GameMode::Board,
            roster: Some(path.display().to_string()),
            rosters: Arc::new(
                crate::roster::Rosters::load(&path).expect("assets/arcathlon-rosters.toml"),
            ),
        }];
        cfg
    }

    /// The fixtures' replay: [`replay`] against the configuration a
    /// deployment following this streamer has.
    fn drive(passes: &[Pass], restart_at: Option<usize>) -> (Vec<Completion>, String) {
        replay(&board_config(), passes, restart_at)
    }

    fn replay_from(name: &str, restart_at: Option<usize>) -> (Vec<Completion>, Vec<FGame>) {
        let path = format!(
            "{}/tests/fixtures/marathon/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let fx: Fixture = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"));
        let passes: Vec<Pass> = fx
            .passes
            .iter()
            .map(|p| Pass {
                at_ms: p.t_ms,
                total_ms: p.total_ms,
                watched_from_ms: None,
                board: Board {
                    title: p.title.clone(),
                    subtitle: None,
                    counter: None,
                    rows: p
                        .rows
                        .iter()
                        .map(|r| BoardRow {
                            name: r.name.clone(),
                            cells: r.cells.clone(),
                            y: 0,
                        })
                        .collect(),
                },
            })
            .collect();
        let (out, summary) = drive(&passes, restart_at);
        println!("{}: {summary}", fx.name);
        (out, fx.expect)
    }

    /// Every game of the day, with the time the board printed, and no game
    /// the board never finished.
    ///
    /// The name is compared EXACTLY, against the spelling the answer key
    /// says this row settles on. Runs are filed under the row's own name and
    /// `runs.game` groups by exact string, so a fuzzy comparison here would
    /// pass a change that silently splits a game's history in two.
    fn check(name: &str, want_found: usize, allow_late_s: i64) {
        check_from(name, None, want_found, allow_late_s)
    }

    fn check_from(name: &str, restart_at: Option<usize>, want_found: usize, allow_late_s: i64) {
        let (found, expect) = replay_from(name, restart_at);
        let mut bad: Vec<String> = Vec::new();
        let mut hits = 0;
        for g in &expect {
            let cum = parse_time(&g.cumulative).expect("answer key cumulative");
            let seg = parse_time(&g.segment).expect("answer key segment");
            let Some(c) = found.iter().find(|c| c.cumulative_ms == cum) else {
                println!(
                    "  {:2}  {:26} NOT RECORDED ({})",
                    g.order, g.game, g.cumulative
                );
                continue;
            };
            hits += 1;
            let late = c.ended_at_ms / 1000 - g.ended_s;
            println!(
                "  {:2}  {:26} {:26} {:>9} {:>9}  end {:+5}s{}",
                g.order,
                g.game,
                c.game,
                g.segment,
                format_ms_short(c.segment_ms),
                late,
                if c.segment_derived {
                    "  (segment from the cumulatives)"
                } else {
                    ""
                }
            );
            if c.game != g.filed_as() {
                bad.push(format!(
                    "{} filed under {:?}, not {:?}",
                    g.order,
                    c.game,
                    g.filed_as()
                ));
            }
            if c.segment_ms != seg {
                bad.push(format!(
                    "{} timed {} ms, the board printed {}",
                    g.order, c.segment_ms, g.segment
                ));
            }
            if late.abs() > allow_late_s {
                bad.push(format!("{} recorded {late}s from the answer key", g.order));
            }
        }
        // Nothing recorded that the answer key does not have: a spurious run
        // is worse than a missing one.
        for c in &found {
            if !expect
                .iter()
                .any(|g| parse_time(&g.cumulative) == Some(c.cumulative_ms))
            {
                bad.push(format!(
                    "spurious {:?} at cumulative {} ms",
                    c.game, c.cumulative_ms
                ));
            }
        }
        assert!(bad.is_empty(), "{name}: {}", bad.join("; "));
        assert!(
            hits >= want_found,
            "{name}: only {hits} of {} games found",
            expect.len()
        );
    }

    /// A board's times are whole seconds, and the fixtures' answer keys are
    /// written the way the board prints them.
    fn format_ms_short(ms: i64) -> String {
        crate::timeparse::format_ms_seconds(ms)
    }

    /// A randomized day: no comparison times, "???" until each game is drawn,
    /// and the first row appearing out of nothing with its result in it. Every
    /// time exactly as the board printed it, and every name exactly as the
    /// runs are filed.
    ///
    /// NINE of its ten games, not ten, and the missing one is the point of
    /// the fixture rather than a fault in it. This capture's pane crop cut
    /// the title row off, so the board reader took the first game's name for
    /// the title or read none at all — and Astyanax finishes while its row is
    /// the ONLY row on the board, before there are three names for the
    /// signature to measure. The rows cannot say what the board is, the title
    /// is not there to say it either, so no marathon is in force during the
    /// nine passes where the total stands at Astyanax's 21:48, and by the
    /// time three games are drawn the total has moved four minutes past it.
    /// King Kong 2 is recorded 290 s late for the same reason. Replayed whole
    /// with the crop `scripts/replay-arcathlon.sh` uses, which takes in the
    /// title row, this broadcast records all ten.
    #[test]
    fn replays_a_whole_randomized_broadcast() {
        check("rand-2858870362", 9, 300);
    }

    /// The hardest of the three, and the one that pays for the other two.
    /// He opens this broadcast with the PREVIOUS event's splits still loaded
    /// — ten rows of "???" over last week's times — so every slot starts with
    /// a baseline and a nameless row; the pane then shows only the row he is
    /// playing, so passes come back with one row where the board has ten; one
    /// row's 15:52 reads "18:52" on every other pass; and the pane's footer
    /// leaks in as an eleventh row often enough to leave a slot carrying junk
    /// for a name. All ten games, every time exact, the worst 490 s late
    /// where the pane went thin.
    #[test]
    fn replays_a_whole_broadcast_that_starts_on_the_last_one() {
        check("rand-2833684629", 10, 600);
    }

    /// A numbered day: ten comparison times from the first frame, over a
    /// transparent pane with the game showing through it, which is what makes
    /// the readings thinner. All ten games and every time exact here too, but
    /// the worst lag is 310 s (Jurassic Park) where the pane went unreadable
    /// for a few passes. That is the board's whole virtue: it is cumulative,
    /// so a stretch it cannot be read through delays a reading rather than
    /// destroying it.
    #[test]
    fn replays_a_whole_numbered_broadcast() {
        check("num-2830524439", 10, 360);
    }

    /// A numbered day whose big timer went illegible an hour and three
    /// quarters in and never came back — and tesseract went on answering,
    /// parsing the wreckage into "5.058", "9.699", "0499", numbers minutes or
    /// hours from the marathon total and different every frame.
    ///
    /// Every completion after the fourth game read as either ahead of that
    /// total or hours behind it, and the day recorded four games of ten. It is
    /// the case for reading the board's own arithmetic as evidence in its own
    /// right: the six lost games are all vouched for by the row above them and
    /// their own segment column, to the second, on a board that says nothing
    /// at all about the timer.
    ///
    /// Its last game is the tightest of them: Vice: Project Doom's row shows
    /// its result on the last two passes of the broadcast and on no others,
    /// which is exactly the two readings a minute apart that a completion
    /// needs, with the timer reading 1:30:05 for a marathon four and a half
    /// hours old.
    #[test]
    fn replays_a_broadcast_whose_timer_died_halfway() {
        check("num-2839800169", 10, 400);
    }

    /// The same broadcast with the bot restarted in the middle of it — a
    /// crash, a rollout, a stream reconnect, all of which the live bot does
    /// mid-event and none of which a replay from the first pass exercises.
    /// The rows already finished when it comes back are marked from the
    /// database as it reconciles, so the day still records its ten games and
    /// no eleventh.
    ///
    /// Before that reconcile was applied where a restart can see it, row 1's
    /// documented 15:52 -> "18:52" misread landed as a second, fabricated
    /// run of a game already in the database: measured on this fixture at
    /// every restart from pass 70 to pass 210.
    #[test]
    fn replays_a_broadcast_the_bot_restarted_in_the_middle_of() {
        check_from("rand-2833684629", Some(150), 10, 600);
    }

    // ---- every broadcast captured, replayed ------------------------------

    /// Replay every broadcast in the capture working set and score it
    /// against the key its own board derives: [`crate::audit`], which is what
    /// `scripts/audit-arcathlon.sh` runs and what the tables in it mean.
    ///
    /// `scripts/replay-arcathlon.sh` leaves `boards-<vod>.jsonl` and
    /// `obs-<vod>.jsonl` per broadcast under `arcathlon-db/`; that is 300 MB
    /// of working set and is not in the repository, so this test is ignored
    /// by default and finds the directory through `ARCATHLON_DB`. The four
    /// fixtures above are what CI runs; this is how a change to this module,
    /// to `src/signature.rs` or to the gate in `src/sanity.rs` is measured
    /// against every broadcast there is.
    ///
    ///   ARCATHLON_DB=arcathlon-db cargo test --release \
    ///     replays_every_captured -- --ignored --nocapture
    #[test]
    #[ignore = "needs arcathlon-db/, the replay working set, which is not in the repository"]
    fn replays_every_captured_broadcast() {
        let dir = std::env::var("ARCATHLON_DB").unwrap_or_else(|_| "arcathlon-db".into());
        let totals = crate::audit::run(&board_config(), std::path::Path::new(&dir))
            .unwrap_or_else(|e| panic!("{dir}: {e:#}"));
        assert!(totals.broadcasts > 0, "{dir} holds no board logs");
        // Deliberately not a threshold on how many games came out: the
        // capture grows, and a broadcast whose pane went unreadable for an
        // hour is not a defect in this module. Read the table for those.
        //
        // What IS asserted is what the board proves on its own evidence, with
        // no answer key having to be right: an identified event holds ten
        // distinct games, so no broadcast of one may record two runs under a
        // single name, and no run may go under a game the board gave to
        // another row.
        assert_eq!(
            totals.duplicated, 0,
            "a name recorded twice in one broadcast"
        );
        assert_eq!(totals.misfiled, 0, "a run filed under another row's game");
    }

    /// A run board whose labels read as different games — the mirror of the
    /// case above and the more dangerous one, because it starts an event
    /// where there is none. His Ninja Gaiden board is six "Act" rows over
    /// "Previous Segment" and "Sum of Best Segments", and when two or three
    /// of the labels come back damaged into words of their own, the group of
    /// matching labels falls under two in three and the rows read as
    /// different games.
    ///
    /// What settles it is the column they are read over. Ten NES games back
    /// to back run for hours; his acts total 11:37, which is less than one
    /// game of a marathon. The title can settle it too — it names the game
    /// this deployment tracks by its timer — but the title is the least
    /// reliable text on the pane, and on the broadcast this cost ten games
    /// the title was "Ninja ont (NES)" and named nothing at all.
    #[test]
    fn a_run_board_that_measures_like_a_marathon_is_not_one() {
        let cfg = board_config();
        // VOD 2833684629, t=17350 s, verbatim.
        let b = board(
            Some("Ninje Ga n (NES)"),
            vec![
                row("Acti", &["0:47.5", "0:47.5"]),
                row("", &["1:54.3", "2:41.9"]),
                row("1 Act 3", &["1:22.6", "4:04.6"]),
                row("Act 4 19", &["2:11.4", "6:16.0"]),
                row("REF", &["2:24.7", "8:38.8"]),
                row("Act6", &["2:58.3", "11:37.2"]),
                row("5 Previous Segment", &["0.1"]),
                row("Sum of Best Segments", &["11:32.5"]),
            ],
        );
        assert_eq!(
            BoardSignature::of(&b).labels,
            crate::signature::Labels::Titles,
            "its damaged labels really do read as different games"
        );
        assert!(
            matches!(BoardSignature::of(&b).shape(), Shape::Run { .. }),
            "…over a column no marathon of ten games could fit in"
        );
        assert!(matches!(classify(&b, &cfg, None), Verdict::Other));
        // And with the title unread, which is the case that cost a whole
        // broadcast its ten games: the rows are all there is to go on, and
        // now they are enough.
        let untitled = board(None, b.rows.clone());
        assert!(matches!(classify(&untitled, &cfg, None), Verdict::Other));
    }

    /// An event is taken up the way it is let go: on three passes agreeing.
    ///
    /// The five passes are VOD 2830524439 at t=18190..18430 s, verbatim: a
    /// Ninja Gaiden splits pane half an hour after a marathon, its labels
    /// damaged into words of their own that stop matching each other. Read
    /// as a marathon board, three of them start an event that records "Act
    /// 1" as a finished game of 47.5 s.
    ///
    /// Now none of them does — the column they are read over tops out at
    /// 11:37 — so the take-up count is the second line of defence rather
    /// than the first, which is the right way round: measured over 38
    /// broadcasts, his run board can read as a marathon board on six passes
    /// running, and three agreeing was never going to hold.
    #[test]
    fn an_event_is_taken_up_only_when_three_passes_agree() {
        let ng = |title: Option<&str>, rows: Vec<BoardRow>| Pass {
            at_ms: 0,
            total_ms: Some(700_000),
            watched_from_ms: None,
            board: board(title, rows),
        };
        let mut passes = vec![
            ng(
                Some("Ninja Gaiden (NES)"),
                vec![
                    row("", &["-0.1", "0:47.4", "0:47.4"]),
                    row("Act 2", &["1:54.2", "2:41.6"]),
                    row("1 Act 3", &["1:30.6", "4:12.2"]),
                    row("ir ate", &["2:11.5", "6:14.1"]),
                    row("Act", &["2:24.7", "8:38.8"]),
                    row("", &["2:58.3", "11:37.2"]),
                    row("Sum of Best Segments", &["11:32.5"]),
                ],
            ),
            ng(
                Some("Set ay i ony"),
                vec![
                    row("ea", &["0:47.5", "0:47.5"]),
                    row("Act 2", &["1:53.8", "2:41.3"]),
                    row("Act 3", &["1:21.1", "4:02.5"]),
                    row("4", &["2:11.5", "6:14.1"]),
                    row("act", &["2:24.7", "8:38.8"]),
                    row("Act 6", &["2:58.3", "11:37.2"]),
                    row("Previous Segment", &[]),
                    row("Sum of Best Segments", &["11:32.5"]),
                ],
            ),
            ng(
                Some("Gesen (NES)"),
                vec![
                    row("Act 1", &["0:47.5", "0:47.5"]),
                    row("Act 2", &["1:53.8", "2:41.3"]),
                    row("A", &["1:21.1", "4:02.5"]),
                    row("gy Acts", &["2:11.5", "6:14.1"]),
                    row("Act", &["2:24.7", "8:38.8"]),
                    row("Act 8", &["2:58.3", "11:37.2"]),
                    row("Previous Segment", &[]),
                    row("Sum of Best Segments", &["11:32.5"]),
                ],
            ),
            ng(
                Some("Ninja Garden (NES)"),
                vec![
                    row("", &["0:47.5", "0:47.5"]),
                    row("a] Act 2", &["1:53.8", "2:41.3"]),
                    row("4", &["1:21.1", "4:02.5"]),
                    row("", &["2:11.5", "6:14.1"]),
                    row("Act 5", &["2:24.7", "8:38.8"]),
                    row("a Act6", &["2:58.3", "11:37.2"]),
                    row("l", &[]),
                    row("q", &[]),
                    row("Previous Segment", &[]),
                    row("Sum of Best Segments", &["11:32.5"]),
                ],
            ),
            ng(
                Some("Ninge Gan Ge on (NES)"),
                vec![
                    row("Act 1", &["0:47.5", "0:47.5"]),
                    row("", &["1:53.8", "2:41.3"]),
                    row("Act3", &["1:21.1", "4:02.5"]),
                    row("", &["2:11.5", "6:14.1"]),
                    row("Act", &["2:24.7", "8:38.8"]),
                    row("", &["2:58.3", "11:37.2"]),
                    row("Previous Segment", &[]),
                    row("1 Sum of Best Segments", &["11:32.5"]),
                ],
            ),
        ];
        for (i, p) in passes.iter_mut().enumerate() {
            p.at_ms = 18_190_000 + i as i64 * 60_000;
        }
        // Not one of the five is a marathon board now, whatever its labels
        // read as: its column is eleven minutes long.
        let verdicts: Vec<bool> = passes
            .iter()
            .map(|p| matches!(classify(&p.board, &board_config(), None), Verdict::Board(_)))
            .collect();
        assert_eq!(verdicts, [false; 5]);
        let (found, summary) = drive(&passes, None);
        assert!(found.is_empty(), "nothing was finished here: {found:?}");
        assert!(
            summary.contains("no marathon in force"),
            "no event should have been taken up: {summary}"
        );
        // A real marathon board takes one up on three passes, which is what
        // it looks like for hours.
        let mut real: Vec<Pass> = (0..3)
            .map(|i| {
                let mut p = ng(Some("Randomized Arcathion"), marathon_rows());
                p.at_ms = 18_310_000 + i * 60_000;
                p
            })
            .collect();
        let (_, summary) = drive(&real, None);
        assert!(
            !summary.contains("no marathon in force"),
            "three agreeing passes take the event up: {summary}"
        );
        // Two do not: one pass of a damaged board must never start an event.
        real.pop();
        let (_, summary) = drive(&real, None);
        assert!(
            summary.contains("no marathon in force"),
            "two passes are not three: {summary}"
        );
    }

    /// A marathon in force whose board is REPLACED under it — the runner
    /// loading another splits file — is rebuilt, not continued. Nothing else
    /// notices: the title and the configuration say the same event either
    /// way, so `classify` answers the same entry and the tracker is kept,
    /// and the new board's rows land on slots carrying the old board's
    /// names, baselines and recorded marks.
    ///
    /// That is what turned one broadcast into nine fabricated runs and ten
    /// missed ones: an event taken up on his Ninja Gaiden pane filed five
    /// acts as finished games, and then the real Arcathlon board's ten
    /// comparison times were all changes against baselines that were act
    /// cumulatives.
    #[test]
    fn a_board_replaced_under_a_marathon_rebuilds_the_tracker() {
        let old = |first: &[&str]| {
            vec![
                row("Astyanax", first),
                row("King Kong 2", &["4:24", "26:12"]),
                row("SMB3 (Warpless)", &["1:03:20", "1:29:33"]),
            ]
        };
        let new = |third: &[&str]| {
            vec![
                row("Felix the Cat", &["31:24", "31:24"]),
                row("Gremlins 2", &["11:12", "42:36"]),
                row("Jackal", third),
            ]
        };
        let at = |n: i64, total: i64, rows: Vec<BoardRow>| Pass {
            at_ms: n * 60_000,
            total_ms: Some(total),
            watched_from_ms: None,
            board: board(Some("Randomized Arcathion"), rows),
        };
        // The tracker settles on the first board and watches its first row
        // finish, then the runner loads the other event's splits.
        let mut passes: Vec<Pass> = (0..4)
            .map(|n| at(n, n * 60_000, old(&["31:37", "31:37"])))
            .collect();
        passes.extend((4..8).map(|n| at(n, 1_308_000, old(&["21:48", "21:48"]))));
        passes.extend((8..16).map(|n| at(n, 3_216_000, new(&["11:03", "53:36"]))));
        let (found, summary) = drive(&passes, None);
        // Astyanax off the first board, Jackal off the second, and nothing
        // that was only ever a comparison time on either.
        let games: Vec<&str> = found.iter().map(|c| c.game.as_str()).collect();
        assert_eq!(games, ["Astyanax", "Jackal"], "{found:?}");
        assert_eq!(found[1].cumulative_ms, 3_216_000);
        assert_eq!(found[1].segment_ms, 663_000);
        assert!(
            summary.contains("Felix the Cat"),
            "the tracker is the new board's: {summary}"
        );
        // `disowns` is not the negation of `claims`: a pass that read no
        // names says nothing either way, and neither does a tracker that has
        // not settled on three names of its own.
        let mut m = tracker();
        for n in 0..4 {
            m.observe(&board(None, old(&["31:37", "31:37"])), n * 60_000, Some(0));
        }
        assert!(m.disowns(&board(None, new(&["11:03", "53:36"]))));
        assert!(!m.disowns(&board(None, old(&["31:37", "31:37"]))));
        assert!(!m.disowns(&board(None, vec![])));
        assert!(!tracker().disowns(&board(None, new(&[]))));
    }

    /// The pane's edge reads as a letter in front of the name more often than
    /// it does not, so the readings of one row have to be grouped before they
    /// are counted — but only where the difference is a smudge, not a word.
    #[test]
    fn a_letter_in_front_of_the_name_does_not_win_the_vote() {
        let mut m = tracker();
        // The real counts from VOD 2826325488's second row.
        let mut pass = |name: &str, times: usize| {
            for t in 0..times {
                m.observe(
                    &board(Some("Arcathion #3"), vec![row(name, &["17:07", "32:09"])]),
                    t as i64 * 60_000,
                    Some(0),
                );
            }
        };
        pass("a Batman: ROTJ", 62);
        pass("Batman: ROTJ", 49);
        pass("s Batman: ROTJ", 5);
        assert!(m.describe().contains("Batman: ROTJ"));
        assert!(!m.describe().contains("a Batman: ROTJ"));
        // A whole word in front is a different reading, not a smudge: the
        // board really does print "SMB3 (Warpless)", and a pass that lost
        // "SMB3" must not rename the game.
        let mut m2 = tracker();
        for t in 0..10 {
            let n = if t % 3 == 0 {
                "(Warpless)"
            } else {
                "SMB3 (Warpless)"
            };
            m2.observe(
                &board(
                    Some("Randomized Arcathion"),
                    vec![row(n, &["1:03:20", "1:29:33"])],
                ),
                t * 60_000,
                Some(0),
            );
        }
        assert!(m2.describe().contains("SMB3 (Warpless)"));
    }

    #[test]
    fn names_lose_the_delta_and_keep_the_game() {
        assert_eq!(
            clean_name("Felix the Cat -21.2").as_deref(),
            Some("Felix the Cat")
        );
        assert_eq!(
            clean_name("Felix the Cat -212").as_deref(),
            Some("Felix the Cat")
        );
        assert_eq!(clean_name("Jackal -36 1").as_deref(), Some("Jackal"));
        assert_eq!(
            clean_name("Ts Blaster Master +6 55").as_deref(),
            Some("Ts Blaster Master")
        );
        assert_eq!(
            clean_name("4 Batman: ROTJ").as_deref(),
            Some("Batman: ROTJ")
        );
        // A number that is part of the name stays part of the name.
        assert_eq!(clean_name("Gremlins 2").as_deref(), Some("Gremlins 2"));
        assert_eq!(clean_name("TMNT 2").as_deref(), Some("TMNT 2"));
        assert_eq!(
            clean_name("SMB3 (Warpless)").as_deref(),
            Some("SMB3 (Warpless)")
        );
        assert_eq!(
            clean_name("Chip 'n Dale 2").as_deref(),
            Some("Chip 'n Dale 2")
        );
        // Placeholders and fragments are not names.
        assert_eq!(clean_name("22?"), None);
        assert_eq!(clean_name("229"), None);
        assert_eq!(clean_name(""), None);
        assert_eq!(clean_name("a 22?"), None);
    }

    #[test]
    fn the_last_two_cells_are_the_segment_and_the_cumulative() {
        // A delta that cleared the threshold is a third cell in front.
        let c = read_cells(&row("Gremlins 2", &["-33.7", "11:12", "42:36"]));
        assert_eq!(c.segment_ms, Some(11 * 60_000 + 12_000));
        assert_eq!(c.cumulative_ms, Some(42 * 60_000 + 36_000));
        // One cell is the segment, never the cumulative.
        let c = read_cells(&row("Hebereke", &["12:23"]));
        assert_eq!(c.cumulative_ms, None);
        assert_eq!(
            c.state(),
            None,
            "one cell says nothing about the row's state"
        );
        // LiveSplit's placeholder is not a time.
        let c = read_cells(&row("Metal Storm", &["-", "-"]));
        assert_eq!(c.state(), Some(None));
    }

    #[test]
    fn the_tag_names_the_event_and_its_number() {
        let mut m = tracker();
        assert_eq!(m.tag(), "Arcathlon");
        let b = board(Some("Arcathion #6"), vec![]);
        m.observe(&b, 0, None);
        assert_eq!(m.tag(), "Arcathlon #6");
    }

    #[test]
    fn classify_reads_the_mode_off_the_alias() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.games = vec![GameAlias {
            name: "Arcathlon".into(),
            category: Some("10 games".into()),
            r#match: vec!["arcath".into()],
            mode: GameMode::Board,
            roster: None,
            rosters: Arc::default(),
        }];
        let marathon = || {
            board(
                Some("Randomized Arcathion"),
                vec![
                    row("Astyanax", &["21:48", "21:48"]),
                    row("King Kong 2", &["4:24", "26:12"]),
                    row("Hebereke", &["28:19", "54:31"]),
                ],
            )
        };
        assert!(
            matches!(classify(&marathon(), &cfg, None), Verdict::Board(a) if a.name == "Arcathlon")
        );
        // One game's segments are somebody else's board.
        let acts: Vec<BoardRow> = (0..6)
            .map(|i| {
                row(
                    &format!("Act {}", i + 1),
                    &["1:00.0", &format!("{}:00.0", (i + 1) * 2)],
                )
            })
            .collect();
        assert!(matches!(
            classify(&board(Some("Ninja Gaiden (NES)"), acts), &cfg, None),
            Verdict::Other
        ));
        assert!(matches!(
            classify(&board(None, vec![]), &cfg, None),
            Verdict::Silent
        ));
        // The same board with its entry left in the default mode: the
        // configuration knows this event and says to track it by the timer,
        // which is what `Other` means. Nothing can start a marathon here,
        // and a board nothing claims still changes nothing.
        cfg.games[0].mode = GameMode::Runs;
        assert!(matches!(classify(&marathon(), &cfg, None), Verdict::Other));
        assert!(matches!(
            classify(
                &board(Some("Some Other Stream"), marathon().rows),
                &cfg,
                None
            ),
            Verdict::Silent
        ));
    }
    /// The race board places its rows by the roster's order, not by where
    /// they sit in the window: a window scrolled to the sixteenth game
    /// files Yoshi at the seventeenth game's slot, and the pinned last row
    /// at the twentieth's, from the first pass on.
    #[test]
    fn a_race_board_places_its_rows_by_the_roster_order() {
        let mut m = race_tracker();
        let pass = |yoshi: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Hydlide", &["18:52", "3:54:02"]),
                    row("(3 Fairies)", &["0:30", "3:54:32"]),
                    row("Yoshi", yoshi),
                    row("(A Type Any%)", &[]),
                    row("Celeste Mario", &[]),
                    row("Moon Crystal", &[]),
                ],
            )
        };
        let h = 3_600_000;
        // Hydlide and its bracket carry their times from the first pass, and
        // the total has left them well behind: finished before the bot
        // looked, and baselines.
        assert!(m
            .observe(&pass(&[]), 1_000, Some(3 * h + 58 * 60_000 + 30_000))
            .is_empty());
        assert!(m
            .observe(&pass(&[]), 61_000, Some(3 * h + 59 * 60_000 + 30_000))
            .is_empty());
        let done = ["10:18", "4:04:51"];
        let total = Some(4 * h + 5 * 60_000);
        assert!(m.observe(&pass(&done), 121_000, total).is_empty());
        let seen = m.observe(&pass(&done), 181_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Yoshi");
        assert_eq!(
            seen[0].slot, 32,
            "the seventeenth game's row, two rows a game"
        );
        assert_eq!(seen[0].segment_ms, 618_000);
        // The window scrolls on; the same rows keep the same slots and
        // nothing is filed twice.
        let scrolled = board(
            Some("Practice Run"),
            vec![
                row("(3 Fairies)", &["0:30", "3:54:32"]),
                row("Yoshi", &done),
                row("(A Type Any%)", &["1:31", "4:06:22"]),
                row("Celeste Mario", &[]),
                row("(Any%)", &[]),
                row("Jaws", &[]),
                row("Moon Crystal", &[]),
            ],
        );
        assert!(m.observe(&scrolled, 241_000, total).is_empty());
        assert!(m.observe(&scrolled, 301_000, total).is_empty());
    }

    /// A row whose "-" cells never read carries no vote until its time
    /// appears. Under a row this tracker watched finish, that first time is
    /// a completion to judge, not a baseline: the game finished on the
    /// tracker's watch. Measured: Crisis Force, "11:30 / 51:59" on four
    /// passes under a recorded 40:28, filed as finished-before-the-bot-looked
    /// and never recorded.
    #[test]
    fn a_first_time_under_a_watched_row_is_a_completion_not_a_baseline() {
        let mut m = race_tracker();
        let pass = |pac: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", &[]),
                    row("(Any% Beginner)", &[]),
                    row("Pac-Mania", pac),
                    row("(Sandbox)", &[]),
                ],
            )
        };
        // Die Hard's row and its bracket read their dashes; Pac-Mania's row
        // reads nothing at all (`&[]` is "no cells came back").
        let empty = |pac: &[&str]| {
            let mut b = pass(pac);
            b.rows[0].cells = vec!["-".into(), "-".into()];
            b.rows[1].cells = vec!["-".into(), "-".into()];
            b
        };
        assert!(m.observe(&empty(&[]), 1_000, Some(0)).is_empty());
        assert!(m.observe(&empty(&[]), 61_000, Some(60_000)).is_empty());
        let mut done = empty(&[]);
        done.rows[0].cells = vec!["2:22".into(), "2:22".into()];
        assert!(m.observe(&done, 121_000, Some(142_000)).is_empty());
        assert_eq!(m.observe(&done, 181_000, Some(142_000)).len(), 1);
        done.rows[1].cells = vec!["0:30".into(), "2:52".into()];
        assert!(m.observe(&done, 241_000, Some(172_000)).is_empty());
        assert!(m.observe(&done, 301_000, Some(172_000)).is_empty());
        // Pac-Mania's row shows a time for the first time ever, under the
        // bracket the tracker watched finish.
        done.rows[2].cells = vec!["7:26".into(), "10:18".into()];
        assert!(m.observe(&done, 361_000, Some(618_000)).is_empty());
        let seen = m.observe(&done, 421_000, Some(618_000));
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Pac-Mania");
        assert_eq!(seen[0].segment_ms, 446_000);
    }

    /// A cumulative that reads as minutes and seconds under a row recorded
    /// past the hour has lost its hour digit — the column is monotone down
    /// the board — and takes the hour from the row above. Measured: every
    /// total on the finish board read without its hour for ten passes
    /// running ("33:41" for 4:33:41), and nothing under a recorded 4:33:06
    /// was ever coherent.
    #[test]
    fn a_cumulative_that_lost_its_hour_takes_it_from_the_row_above() {
        let mut m = race_tracker();
        let pass = |hyd: &[&str], fairies: &[&str], yoshi: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Hydlide", hyd),
                    row("(3 Fairies)", fairies),
                    row("Yoshi", yoshi),
                    row("(A Type Any%)", &[]),
                    row("Moon Crystal", &[]),
                ],
            )
        };
        let h = 3_600_000;
        assert!(m
            .observe(&pass(&[], &[], &[]), 1_000, Some(3 * h + 40 * 60_000))
            .is_empty());
        assert!(m
            .observe(&pass(&[], &[], &[]), 61_000, Some(3 * h + 41 * 60_000))
            .is_empty());
        let hyd = ["18:52", "3:54:02"];
        let total = Some(3 * h + 54 * 60_000 + 30_000);
        assert!(m.observe(&pass(&hyd, &[], &[]), 121_000, total).is_empty());
        assert_eq!(m.observe(&pass(&hyd, &[], &[]), 181_000, total).len(), 1);
        // The bracket under it reads "54:32" for 3:54:32, and Yoshi's row
        // "04:51" for 4:04:51: no pass ever shows the hour.
        let fairies = ["0:30", "54:32"];
        assert!(m
            .observe(&pass(&hyd, &fairies, &[]), 241_000, total)
            .is_empty());
        assert!(m
            .observe(&pass(&hyd, &fairies, &[]), 301_000, total)
            .is_empty());
        let yoshi = ["10:18", "04:51"];
        let total = Some(4 * h + 5 * 60_000);
        assert!(m
            .observe(&pass(&hyd, &fairies, &yoshi), 361_000, total)
            .is_empty());
        let seen = m.observe(&pass(&hyd, &fairies, &yoshi), 421_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Yoshi");
        assert_eq!(seen[0].cumulative_ms, 4 * h + 4 * 60_000 + 51_000);
        assert_eq!(seen[0].segment_ms, 618_000);
    }

    /// A comparison board, and a row whose cumulative never reads twice the
    /// same: Jaws 11:38 at 3:51:11 read "3:52:11", "3:54:13", "3:52:12",
    /// while its segment column read 11:38 on every pass. The transition
    /// under it read nothing but its delta. Moon Crystal under both records
    /// clean; the transition is filed from it by the fixed 0:30 its
    /// comparison showed, and Jaws from the transition.
    #[test]
    fn a_comparison_row_the_runner_passed_is_filed_from_the_row_below() {
        let mut m = race_tracker();
        let pass = |cel: &[&str], t1: &[&str], jaws: &[&str], t2: &[&str], moon: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Celeste Mario", cel),
                    row("(Any%)", t1),
                    row("Jaws", jaws),
                    row("(Any%)", t2),
                    row("Moon Crystal", moon),
                ],
            )
        };
        let h = 3_600_000;
        let min = 60_000;
        let mut t = 1_000;
        // Celeste under way against the comparisons.
        for i in 0..3 {
            let delta = ["+0.3", "+0.5", "+0.2"][i];
            let b = pass(
                &[delta, "12:47", "3:44:32"],
                &["0:30", "3:45:03"],
                &["8:42", "3:53:45"],
                &["0:30", "3:54:15"],
                &["12:23", "4:06:39"],
            );
            assert!(m
                .observe(&b, t, Some(3 * h + 32 * min + i as i64 * min))
                .is_empty());
            t += min;
        }
        // Celeste done at 3:39:02, then Jaws under way.
        let mut seen = Vec::new();
        for i in 0..4 {
            let delta = ["-5:30", "-5:30", "-5:29", "-5:31"][i];
            let b = pass(
                &["-5:30", "13:08", "3:39:02"],
                &["-5:30", "0:30", "3:39:33"],
                &[delta, "8:42", "3:53:45"],
                &["0:30", "3:54:15"],
                &["12:23", "4:06:39"],
            );
            seen.extend(m.observe(&b, t, Some(3 * h + 39 * min + 10_000 + i as i64 * min)));
            t += min;
        }
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Celeste Mario's Zap n Dash");
        // Jaws done at 3:51:11, its cumulative never reading the same twice.
        // Moon Crystal's delta cell does not read yet, so the runner's row
        // stays on Jaws and the transition's 0:30 / 3:51:41 is taken for
        // what it always showed.
        let jaws_cum = [
            "3:52:11", "3:54:13", "3:52:12", "3:53:11", "3:52:17", "3:54:11", "3:52:21", "3:51:14",
            "3:57:11",
        ];
        for (i, jaws) in jaws_cum.iter().enumerate().take(3) {
            let b = pass(
                &["-5:30", "13:08", "3:39:02"],
                &["-5:30", "0:30", "3:39:33"],
                &["-2:34", "11:38", jaws],
                &["0:30", "3:51:41"],
                &["12:23", "4:06:39"],
            );
            let seen = m.observe(&b, t, Some(3 * h + 52 * min + i as i64 * min));
            assert!(seen.is_empty(), "{seen:?}");
            t += min;
        }
        // Moon Crystal's delta reads and moves: the runner is on it.
        for (i, jaws) in jaws_cum.iter().enumerate().skip(3) {
            let delta = ["-2:07", "-2:06", "-2:08", "-2:07", "-2:05", "-2:09"][i - 3];
            let b = pass(
                &["-5:30", "13:08", "3:39:02"],
                &["-5:30", "0:30", "3:39:33"],
                &["-2:34", "11:38", jaws],
                &["0:30", "3:51:41"],
                &[delta, "12:23", "4:06:39"],
            );
            let seen = m.observe(&b, t, Some(3 * h + 55 * min + (i as i64 - 3) * min));
            assert!(seen.is_empty(), "{seen:?}");
            t += min;
        }
        // Moon Crystal done at 4:04:44.
        let mut seen = Vec::new();
        for i in 0..3 {
            let b = pass(
                &["-5:30", "13:08", "3:39:02"],
                &["-5:30", "0:30", "3:39:33"],
                &["-2:34", "11:38", "3:52:11"],
                &["0:30", "3:51:41"],
                &["-1:55", "13:02", "4:04:44"],
            );
            seen.extend(m.observe(&b, t, Some(4 * h + 4 * min + 50_000 + i as i64 * min)));
            t += min;
        }
        let games: Vec<&str> = seen.iter().map(|c| c.game.as_str()).collect();
        assert_eq!(games, ["Moon Crystal", "Jaws"], "{seen:?}");
        let jaws = &seen[1];
        assert!(jaws.backfilled);
        assert_eq!(jaws.cumulative_ms, 3 * h + 51 * min + 11_000);
        assert_eq!(jaws.segment_ms, 11 * min + 38_000);
        assert!(!jaws.segment_derived);
    }

    /// The backfill walks up through a row it derived itself: Celeste's
    /// recorded row answers for the bracket above it, and that bracket —
    /// recorded at a cumulative no vote was ever cast for — answers for
    /// Yoshi above it, whose own cumulative never read twice the same.
    #[test]
    fn the_backfill_walks_up_through_a_row_it_derived() {
        let mut m = race_tracker();
        let pass = |yoshi: &[&str], bracket: &[&str], cel: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Yoshi", yoshi),
                    row("(A Type Any%)", bracket),
                    row("Celeste Mario", cel),
                    row("(Any%)", &[]),
                    row("Moon Crystal", &[]),
                ],
            )
        };
        let h = 3_600_000;
        // Every row read its dashes first: these rows were seen empty.
        let dash = ["-", "-"];
        assert!(m
            .observe(&pass(&dash, &dash, &dash), 1_000, Some(3 * h + 55 * 60_000))
            .is_empty());
        assert!(m
            .observe(
                &pass(&dash, &dash, &dash),
                61_000,
                Some(3 * h + 56 * 60_000)
            )
            .is_empty());
        // Yoshi and its bracket never read the same cumulative twice; Celeste
        // reads clean and the total stands at it.
        let total = Some(4 * h + 33 * 60_000 + 30_000);
        let cel = ["26:43", "4:33:06"];
        let p = pass(&["10:18", "4:04:31"], &["1:31", "4:06:12"], &cel);
        assert!(m.observe(&p, 121_000, total).is_empty());
        let p = pass(&["10:18", "4:04:57"], &["1:31", "4:06:28"], &cel);
        let seen = m.observe(&p, 181_000, total);
        let games: Vec<&str> = seen.iter().map(|c| c.game.as_str()).collect();
        assert_eq!(games, ["Celeste Mario's Zap n Dash", "Yoshi"], "{seen:?}");
        let yoshi = &seen[1];
        assert!(yoshi.backfilled);
        assert_eq!(
            yoshi.cumulative_ms,
            4 * h + 4 * 60_000 + 52_000,
            "4:33:06 − 26:43 − 1:31"
        );
        assert_eq!(yoshi.segment_ms, 618_000, "its own column");
    }
    /// The second run of the race carries the first as its comparison, so
    /// every unrun row shows a time; those are baselines. At 480p a
    /// comparison of 1:12:28 comes back "12:28" on half the passes, and the
    /// two readings are one baseline, not a baseline and a change: the
    /// marathon total passing 1:12 while the row is still unrun must not
    /// file the previous run's Kid Klown as this run's. The row's real time, when it
    /// comes, is the change.
    #[test]
    fn a_comparison_read_with_and_without_its_hour_is_one_baseline() {
        let mut m = race_tracker();
        let pass_above = |cf: &[&str], stages: &[&str], kid: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Crisis Force", cf),
                    row("(3 Stages)", stages),
                    row("Kid Klown", kid),
                    row("(Any%)", &["0:30", "1:12:58"]),
                    row("Moon Crystal", &["22:25", "5:04:57"]),
                ],
            )
        };
        let pass = |kid: &[&str]| pass_above(&["11:30", "51:59"], &["0:30", "52:29"], kid);
        let h = 3_600_000;
        // He is deep in Crisis Force, slower than the previous run; the rows
        // below show that run, with and without the hour by turns.
        let reads = [
            ["19:58", "1:12:28"],
            ["19:58", "12:28"],
            ["19:58", "1:12:28"],
            ["19:58", "12:28"],
        ];
        for (i, r) in reads.iter().enumerate() {
            let total = Some(50 * 60_000 + i as i64 * 60_000);
            let seen = m.observe(&pass(r), 1_000 + i as i64 * 60_000, total);
            assert!(seen.is_empty(), "at pass {i}: {seen:?}");
        }
        // The total sweeps through 1:12:28 with the row still unrun, reading
        // its comparison without the hour: nothing is filed.
        for i in 4..9 {
            let total = Some(h + 11 * 60_000 + i as i64 * 30_000);
            let seen = m.observe(&pass(&["19:58", "12:28"]), 1_000 + i as i64 * 60_000, total);
            assert!(seen.is_empty(), "at pass {i}: {seen:?}");
        }
        // His real Kid Klown, 24:10, at 1:31:40 on the clock: a change, and a
        // completion. The rows above show his real times by then too.
        let total = Some(h + 31 * 60_000 + 50_000);
        let real = ["24:10", "1:31:40"];
        let done = |kid: &[&str]| pass_above(&["15:01", "1:07:00"], &["0:30", "1:07:30"], kid);
        assert!(m.observe(&done(&real), 601_000, total).is_empty());
        let seen = m.observe(&done(&real), 661_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Kid Klown in Night Mayor World");
        assert_eq!(seen[0].segment_ms, 24 * 60_000 + 10_000);
        assert_eq!(seen[0].cumulative_ms, h + 31 * 60_000 + 40_000);
    }
    /// On the race board the odd slots are the category rows, whatever their
    /// name came back as: a "(Any%)" read "au" has no bracket for the name
    /// rule to see, and its 0:30 was filed as a game named "au". The
    /// segment column, too, is what it MOSTLY says: a segment read 11:14 on
    /// most passes and 13:14 on a few is 11:14, and a settled minority
    /// reading does not refuse the row.
    #[test]
    fn a_category_row_is_never_a_game_and_a_segment_is_what_its_column_mostly_says() {
        let mut m = race_tracker();
        let pass = |any: &str, cf: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", &["2:17", "2:17"]),
                    row(any, &["0:31", "2:48"]),
                    row("Pac-Mania", &["7:24", "10:12"]),
                    row("(Sandbox)", &["0:30", "10:42"]),
                    row("Crisis Force", cf),
                    row("(3 Stages)", &[]),
                    row("Moon Crystal", &[]),
                ],
            )
        };
        // The rows above finished before the bot looked: baselines.
        let dash: &[&str] = &["-", "-"];
        for i in 0..2 {
            assert!(m
                .observe(
                    &pass("(Any% Beginner)", dash),
                    1_000 + i * 60_000,
                    Some(20 * 60_000)
                )
                .is_empty());
        }
        // Crisis Force finishes at 21:26 (11:14 after the 10:42 above it)
        // and its segment reads 11:14 on most passes, 13:14 on some; the
        // category row above Die Hard's neighbour reads "au".
        let total = Some(21 * 60_000 + 40_000);
        let reads = ["11:14", "13:14", "11:14", "11:14", "13:14", "11:14"];
        let mut seen = Vec::new();
        for (i, seg) in reads.iter().enumerate() {
            seen.extend(m.observe(
                &pass("au", &[seg, "21:26"]),
                200_000 + i as i64 * 60_000,
                total,
            ));
        }
        let games: Vec<&str> = seen.iter().map(|c| c.game.as_str()).collect();
        assert_eq!(games, ["Crisis Force"], "{seen:?}");
        assert_eq!(seen[0].segment_ms, 11 * 60_000 + 14_000);
    }
    /// A restart mid-run: every row above the runner carries its time from
    /// the first pass and is a baseline, not a recorded row. On an ordered
    /// board those are finished rows, and their baselines anchor the
    /// arithmetic for the row that changes next — Steel Legion, finished at
    /// 1:45:47 well after the total's window, filed against the 1:31:45 of
    /// the transition above it.
    #[test]
    fn after_a_restart_a_finished_rows_baseline_anchors_the_row_below() {
        let mut m = race_tracker();
        let pass = |steel: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Excitebike", &["9:11", "1:17:13"]),
                    row("(Selection A)", &["0:30", "1:17:43"]),
                    row("Uninvited", &["13:20", "1:31:03"]),
                    row("(Any%)", &["0:42", "1:31:45"]),
                    row("Steel Legion", steel),
                    row("(Any% All Bosses)", &["0:38", "1:52:52"]),
                    row("Moon Crystal", &["22:25", "5:04:57"]),
                ],
            )
        };
        let h = 3_600_000;
        // The tracker starts with Steel Legion under way and its comparison
        // showing; the rows above are done.
        let cmp = ["16:07", "1:52:14"];
        for i in 0..3 {
            assert!(m
                .observe(
                    &pass(&cmp),
                    1_000 + i * 60_000,
                    Some(h + 35 * 60_000 + i * 60_000)
                )
                .is_empty());
        }
        // He finishes at 1:45:47; the cumulative reads three ways before it
        // reads right twice, by which time the total is well past.
        let reads = [
            ["14:01", "1:48:47"],
            ["14:01", "1:45:47"],
            ["14:01", "2:22:14"],
            ["14:01", "1:45:47"],
        ];
        let mut seen = Vec::new();
        for (i, r) in reads.iter().enumerate() {
            let t = 241_000 + i as i64 * 60_000;
            seen.extend(m.observe(&pass(r), t, Some(h + 50 * 60_000 + i as i64 * 60_000)));
        }
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Steel Legion");
        assert_eq!(seen[0].segment_ms, 14 * 60_000 + 1_000);
        assert_eq!(seen[0].cumulative_ms, h + 45 * 60_000 + 47_000);
    }
    /// On the race board the slot is the game: a row placed between its
    /// neighbours whose name read as nothing a roster could fold ("4ydiide
    /// Aly?") is still Hydlide's row, and is filed as Hydlide.
    #[test]
    fn on_an_ordered_board_the_slot_names_the_game_whatever_the_row_read_as() {
        let mut m = race_tracker();
        let pass = |hyd: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Flintstones", &["27:02", "3:21:54"]),
                    row("(Any% No Manip)", &["0:30", "3:22:24"]),
                    row("4ydiide Aly?", hyd),
                    row("(3 Fairies)", &[]),
                    row("Yoshi", &[]),
                    row("Moon Crystal", &[]),
                ],
            )
        };
        let h = 3_600_000;
        let dash: &[&str] = &["-", "-"];
        for i in 0..2 {
            assert!(m
                .observe(&pass(dash), 1_000 + i * 60_000, Some(3 * h + 30 * 60_000))
                .is_empty());
        }
        let done = ["22:59", "3:45:24"];
        let total = Some(3 * h + 45 * 60_000 + 40_000);
        assert!(m.observe(&pass(&done), 121_000, total).is_empty());
        let seen = m.observe(&pass(&done), 181_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Hydlide");
        assert_eq!(seen[0].as_read.as_deref(), Some("4ydiide Aly?"));
        assert!(!seen[0].unmatched);
        assert_eq!(seen[0].slot, 30);
    }
    /// The pinned last row shows the previous run's time all day and its
    /// neighbour is unrun until the end, so nothing checks its arithmetic:
    /// a comparison of 5:04:57 read "4:04:57" on two passes, and the total
    /// passing 4:05 filed the previous run's Moon Crystal as this run's. A row the
    /// total alone vouches for is not filed within a digit of its own
    /// comparison; the real completion, 4:38:17, is.
    #[test]
    fn a_comparison_one_digit_off_is_not_a_completion_on_the_totals_word_alone() {
        let mut m = race_tracker();
        let pass = |moon: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Celeste Mario", &["26:43", "4:33:06"]),
                    row("(Any%)", &["0:35", "4:33:41"]),
                    row("Jaws", &["8:17", "4:41:59"]),
                    row("(Any%)", &["0:32", "4:42:31"]),
                    row("Moon Crystal", moon),
                ],
            )
        };
        let h = 3_600_000;
        let cmp = ["22:25", "5:04:57"];
        for i in 0..3 {
            let total = Some(3 * h + 50 * 60_000 + i * 60_000);
            assert!(m.observe(&pass(&cmp), 1_000 + i * 60_000, total).is_empty());
        }
        // The hour digit slips as the clock sweeps through 4:05.
        for i in 3..8 {
            let total = Some(4 * h + 3 * 60_000 + (i - 3) * 60_000);
            let read = if i % 2 == 1 {
                ["22:25", "4:04:57"]
            } else {
                cmp
            };
            let seen = m.observe(&pass(&read), 1_000 + i * 60_000, total);
            assert!(seen.is_empty(), "at {i}: {seen:?}");
        }
        // The real thing, 19:11 at 4:38:17.
        let real = ["19:11", "4:38:17"];
        let total = Some(4 * h + 38 * 60_000 + 40_000);
        assert!(m.observe(&pass(&real), 601_000, total).is_empty());
        let seen = m.observe(&pass(&real), 661_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Moon Crystal");
        assert_eq!(seen[0].segment_ms, 19 * 60_000 + 11_000);
        assert_eq!(seen[0].cumulative_ms, 4 * h + 38 * 60_000 + 17_000);
    }

    /// The board appears with the tracker, at the start of a run: the rows
    /// carry the previous run's times, the first row shows only its
    /// comparison cumulative for a while, and the total stands just short of
    /// it. That comparison is not a finish (2026-10-01: Die Hard 2:06 and
    /// Pac-Mania 6:34 filed three minutes in, the day before's times; the
    /// real ones were 4:27 and 5:30).
    #[test]
    fn a_rows_comparison_just_ahead_of_the_clock_at_the_start_is_not_a_finish() {
        let mut m = race_tracker();
        let pass = |die: &[&str], cat: &[&str], pac: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", die),
                    row("(Any% Beginner)", cat),
                    row("Pac-Mania", pac),
                    row("(Sandbox)", &["0:30", "9:41"]),
                    row("Double Dragon II", &["21:25", "32:24"]),
                    row("Moon Crystal", &["13:27", "3:56:20"]),
                ],
            )
        };
        let min = 60_000;
        let mut t = 1_000;
        let mut total = 70_000;
        let mut seen = Vec::new();
        // The first row shows its comparison alone, then with its segment,
        // then with a growing delta; Pac-Mania's comparison reads two ways.
        let die_cells: [&[&str]; 14] = [
            &["2:06", "2:06"],
            &["2:06"],
            &["2:06"],
            &["2:06", "2:06"],
            &["2:06"],
            &["2.7", "2:06", "2:06"],
            &["2:06"],
            &["2:06", "2:06"],
            &["1:04", "2:06"],
            &["1:16", "2:06", "2:06"],
            &["1:36", "2:06", "2:06"],
            &["1:46", "2:06", "2:06"],
            &["+1:58", "2:06", "2:06"],
            &["2:16", "2:06", "2:06"],
        ];
        for (i, die) in die_cells.iter().enumerate() {
            let pac: &[&str] = if i % 4 == 2 {
                &["6:34", "9:31"]
            } else {
                &["6:34", "9:11"]
            };
            seen.extend(m.observe(&pass(die, &["0:30", "2:36"], pac), t, Some(total)));
            t += 10_000;
            total += 10_000;
        }
        assert!(seen.is_empty(), "comparisons filed as finishes: {seen:?}");
        // Die Hard done in 4:27; the transition runs, then Pac-Mania.
        total = 4 * min + 30_000;
        for i in 0..4 {
            let delta = ["1:58", "2:10", "2:20", "2:21"][i];
            seen.extend(m.observe(
                &pass(
                    &["4:27", "4:27"],
                    &[delta, "0:30", "2:36"],
                    &["6:34", "9:11"],
                ),
                t,
                Some(total),
            ));
            t += min;
            total += min;
        }
        let die: Vec<_> = seen.iter().filter(|c| c.game == "Die Hard").collect();
        assert_eq!(die.len(), 1, "{seen:?}");
        assert_eq!(die[0].cumulative_ms, 4 * min + 27_000);
        assert!(seen.iter().all(|c| c.game != "Pac-Mania"), "{seen:?}");
        // Pac-Mania done in 5:30 at 10:28, the total there.
        total = 10 * min + 30_000;
        for _ in 0..4 {
            seen.extend(m.observe(
                &pass(
                    &["4:27", "4:27"],
                    &["2:21", "0:30", "4:58"],
                    &["5:30", "10:28"],
                ),
                t,
                Some(total),
            ));
            t += min;
            total += min;
        }
        let pac: Vec<_> = seen.iter().filter(|c| c.game == "Pac-Mania").collect();
        assert_eq!(pac.len(), 1, "{seen:?}");
        assert_eq!(pac[0].cumulative_ms, 10 * min + 28_000);
        assert_eq!(pac[0].segment_ms, 5 * min + 30_000);
    }

    /// A finish at the comparison's own cumulative: Die Hard twenty-two
    /// seconds under his best and Pac-Mania twenty-two over it put Pac-Mania
    /// at 8:22, the very time the row had shown all along. The cumulative
    /// says nothing; the segment column beside it does.
    #[test]
    fn a_finish_at_the_comparisons_cumulative_is_told_by_its_segment() {
        let mut m = race_tracker();
        let pass = |die: &[&str], cat: &[&str], pac: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", die),
                    row("(Any% Beginner)", cat),
                    row("Pac-Mania", pac),
                    row("(Sandbox)", &["0:30", "8:52"]),
                    row("Double Dragon II", &["25:34", "34:26"]),
                    row("Moon Crystal", &["14:15", "4:14:48"]),
                ],
            )
        };
        let min = 60_000;
        let mut t = 1_000;
        // Die Hard under way against 2:23; Pac-Mania's comparison 5:28 at 8:22.
        for i in 0..3 {
            let delta = ["+0.3", "+0.5", "+0.2"][i];
            let b = pass(
                &[delta, "2:23", "2:23"],
                &["0:30", "2:53"],
                &["5:28", "8:22"],
            );
            assert!(m.observe(&b, t, Some(30_000 + i as i64 * min)).is_empty());
            t += min;
        }
        // Die Hard done in 2:01, then its transition; the delta stands still.
        for i in 0..3 {
            let b = pass(
                &["-22.0", "2:01", "2:01"],
                &["-22.0", "0:30", "2:32"],
                &["5:28", "8:22"],
            );
            m.observe(&b, t, Some(2 * min + 40_000 + i as i64 * min));
            t += min;
        }
        // Pac-Mania under way, its delta moving.
        for i in 0..4 {
            let delta = ["-21.0", "-15.0", "-8.0", "-2.0"][i];
            let b = pass(
                &["-22.0", "2:01", "2:01"],
                &["-22.0", "0:30", "2:32"],
                &[delta, "5:28", "8:22"],
            );
            let seen = m.observe(&b, t, Some(4 * min + i as i64 * min));
            assert!(seen.iter().all(|c| c.game != "Pac-Mania"), "{seen:?}");
            t += min;
        }
        // Done in 5:50, at 8:22 to the second.
        let mut seen = Vec::new();
        for i in 0..3 {
            let b = pass(
                &["-22.0", "2:01", "2:01"],
                &["-22.0", "0:30", "2:32"],
                &["5:50", "8:22"],
            );
            seen.extend(m.observe(&b, t, Some(8 * min + 25_000 + i as i64 * min)));
            t += min;
        }
        let pac: Vec<_> = seen.iter().filter(|c| c.game == "Pac-Mania").collect();
        assert_eq!(pac.len(), 1, "{seen:?}");
        assert_eq!(pac[0].segment_ms, 5 * min + 50_000);
        assert_eq!(pac[0].cumulative_ms, 8 * min + 22_000);
    }

    /// The comparison's segment column misread is still the comparison:
    /// Pac-Mania's 5:28 / 8:22 read "5:08 8:22" on two passes as the total
    /// came up on 8:22. A finish that landed on the comparison's cumulative
    /// has a segment the row above accounts for; 5:08 is 42 seconds off it.
    #[test]
    fn the_comparisons_segment_misread_is_not_a_finish_on_its_cumulative() {
        let mut m = race_tracker();
        let pass = |die: &[&str], cat: &[&str], pac: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Die Hard", die),
                    row("(Any% Beginner)", cat),
                    row("Pac-Mania", pac),
                    row("(Sandbox)", &["0:30", "8:52"]),
                    row("Double Dragon II", &["25:34", "34:26"]),
                    row("Moon Crystal", &["14:15", "4:14:48"]),
                ],
            )
        };
        let min = 60_000;
        let mut t = 1_000;
        for i in 0..3 {
            let delta = ["+0.3", "+0.5", "+0.2"][i];
            let b = pass(
                &[delta, "2:23", "2:23"],
                &["0:30", "2:53"],
                &["5:28", "8:22"],
            );
            assert!(m.observe(&b, t, Some(30_000 + i as i64 * min)).is_empty());
            t += min;
        }
        for i in 0..3 {
            let b = pass(
                &["-22.0", "2:01", "2:01"],
                &["-22.0", "0:30", "2:32"],
                &["5:28", "8:22"],
            );
            m.observe(&b, t, Some(2 * min + 40_000 + i as i64 * min));
            t += min;
        }
        // Pac-Mania under way; the comparison's segment comes back "5:08"
        // on passes five minutes apart, the total closing on 8:22.
        for i in 0..6 {
            let pac = ["5:28", "5:08", "5:28", "5:28", "5:28", "5:08"][i];
            let b = pass(
                &["-22.0", "2:01", "2:01"],
                &["-22.0", "0:30", "2:32"],
                &[pac, "8:22"],
            );
            let seen = m.observe(&b, t, Some(3 * min + 30_000 + i as i64 * min));
            assert!(seen.iter().all(|c| c.game != "Pac-Mania"), "{seen:?}");
            // The misread is the comparison: it casts no vote to settle.
            assert!(m.slots[2].cumulative_votes.is_empty(), "pass {i}");
            t += min;
        }
        // Done in 5:46, at 8:18.
        let mut seen = Vec::new();
        for i in 0..3 {
            let b = pass(
                &["-22.0", "2:01", "2:01"],
                &["-22.0", "0:30", "2:32"],
                &["5:46", "8:18"],
            );
            seen.extend(m.observe(&b, t, Some(8 * min + 20_000 + i as i64 * min)));
            t += min;
        }
        let pac: Vec<_> = seen.iter().filter(|c| c.game == "Pac-Mania").collect();
        assert_eq!(pac.len(), 1, "{seen:?}");
        assert_eq!(pac[0].segment_ms, 5 * min + 46_000);
        assert_eq!(pac[0].cumulative_ms, 8 * min + 18_000);
    }

    /// A split he skipped: the row keeps its comparison, then shows nothing,
    /// and the next row's segment spans both games. The arithmetic from the
    /// row above (the skipped row's comparison, never changed) denies it;
    /// the arithmetic from the last row recorded agrees with it to the
    /// second, and that is the one that counts.
    #[test]
    fn a_skipped_split_leaves_the_next_rows_segment_spanning_both() {
        let mut m = race_tracker();
        let pass =
            |faria: &[&str], cat: &[&str], monster: &[&str], mcat: &[&str], para: &[&str]| {
                board(
                    Some("Practice Run"),
                    vec![
                        row("Faria", faria),
                        row("(Save Princess)", cat),
                        row("Monster Party", monster),
                        row("(Any% No Manip)", mcat),
                        row("Parallel World", para),
                        row("(Worlds 3 and 4)", &["0:35", "2:17:04"]),
                        row("Moon Crystal", &["14:28", "4:09:57"]),
                    ],
                )
            };
        let (h, min) = (3_600_000, 60_000);
        let mut t = 1_000;
        let mut total = h + 45 * min;
        // Faria under way, then done in 7:31 at 1:50:04, its transition after.
        for i in 0..3 {
            let d = ["+0:10", "+0:12", "+0:15"][i];
            let b = pass(
                &[d, "7:46", "1:47:29"],
                &["0:30", "1:47:59"],
                &["15:48", "2:03:47"],
                &["3:10", "2:06:57"],
                &["9:31", "2:16:29"],
            );
            assert!(m.observe(&b, t, Some(total)).is_empty());
            t += min;
            total += min;
        }
        total = h + 50 * min + 10_000;
        for _ in 0..3 {
            let b = pass(
                &["+2:35", "7:31", "1:50:04"],
                &["+2:35", "0:30", "1:50:34"],
                &["15:48", "2:03:47"],
                &["3:10", "2:06:57"],
                &["9:31", "2:16:29"],
            );
            m.observe(&b, t, Some(total));
            t += min;
            total += min;
        }
        // Monster Party skipped: its rows show nothing, Parallel World is on
        // with its comparison and a moving delta, for eleven minutes.
        for i in 0..11 {
            let d = format!("+{}:00", 3 + i);
            let b = pass(
                &["+2:35", "7:31", "1:50:04"],
                &["+2:35", "0:30", "1:50:34"],
                &[],
                &[],
                &[&d, "9:31", "2:16:29"],
            );
            let seen = m.observe(&b, t, Some(total));
            assert!(seen.iter().all(|c| c.game != "Parallel World"), "{seen:?}");
            t += min;
            total += min;
        }
        // Done: 27:10 at 2:17:45, both games in one segment.
        total = 2 * h + 17 * min + 50_000;
        let mut seen = Vec::new();
        for _ in 0..3 {
            let b = pass(
                &["+2:35", "7:31", "1:50:04"],
                &["+2:35", "0:30", "1:50:34"],
                &[],
                &[],
                &["+1:16", "27:10", "2:17:45"],
            );
            seen.extend(m.observe(&b, t, Some(total)));
            t += min;
        }
        let para: Vec<_> = seen.iter().filter(|c| c.game == "Parallel World").collect();
        assert_eq!(para.len(), 1, "{seen:?}");
        assert_eq!(para[0].segment_ms, 27 * min + 10_000);
        assert_eq!(para[0].cumulative_ms, 2 * h + 17 * min + 45_000);
        assert!(
            !para[0].segment_derived,
            "the column read it; nothing was derived"
        );
        assert!(
            seen.iter().all(|c| c.game != "Monster Party"),
            "a skipped game is no run"
        );
    }

    /// The same skipped split with the transition row above it never
    /// recorded (it read its final time from the first pass, so it never
    /// changed): the arithmetic walks past the two blank rows to that
    /// row's standing time, and the segment agrees with it to the second.
    #[test]
    fn a_skipped_split_is_walked_past_to_the_row_above_it() {
        let mut m = race_tracker();
        let pass = |faria: &[&str], monster: &[&str], mcat: &[&str], para: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Faria", faria),
                    row("(Save Princess)", &["0:30", "1:50:34"]),
                    row("Monster Party", monster),
                    row("(Any% No Manip)", mcat),
                    row("Parallel World", para),
                    row("(Worlds 3 and 4)", &["0:35", "2:17:04"]),
                    row("Moon Crystal", &["14:28", "4:09:57"]),
                ],
            )
        };
        let (h, min) = (3_600_000, 60_000);
        let mut t = 1_000;
        let mut total = h + 45 * min;
        for i in 0..3 {
            let d = ["+0:10", "+0:12", "+0:15"][i];
            let b = pass(
                &[d, "7:46", "1:47:29"],
                &["15:48", "2:03:47"],
                &["3:10", "2:06:57"],
                &["9:31", "2:16:29"],
            );
            assert!(m.observe(&b, t, Some(total)).is_empty());
            t += min;
            total += min;
        }
        total = h + 50 * min + 10_000;
        for _ in 0..3 {
            let b = pass(
                &["+2:35", "7:31", "1:50:04"],
                &["15:48", "2:03:47"],
                &["3:10", "2:06:57"],
                &["9:31", "2:16:29"],
            );
            m.observe(&b, t, Some(total));
            t += min;
            total += min;
        }
        for i in 0..11 {
            let d = format!("+{}:00", 3 + i);
            let b = pass(
                &["+2:35", "7:31", "1:50:04"],
                &[],
                &[],
                &[&d, "9:31", "2:16:29"],
            );
            assert!(m
                .observe(&b, t, Some(total))
                .iter()
                .all(|c| c.game != "Parallel World"));
            t += min;
            total += min;
        }
        total = 2 * h + 17 * min + 50_000;
        let mut seen = Vec::new();
        for _ in 0..3 {
            let b = pass(
                &["+2:35", "7:31", "1:50:04"],
                &[],
                &[],
                &["+1:16", "27:10", "2:17:45"],
            );
            seen.extend(m.observe(&b, t, Some(total)));
            t += min;
        }
        let para: Vec<_> = seen.iter().filter(|c| c.game == "Parallel World").collect();
        assert_eq!(para.len(), 1, "{seen:?}");
        assert_eq!(para[0].segment_ms, 27 * min + 10_000);
        assert!(!para[0].segment_derived);
    }

    /// A transition row recorded from its own display is rounded on its
    /// own, so the row under it can read two seconds off the arithmetic
    /// and still be right: Steel Legion 14:44 at 1:42:00 under a transition
    /// recorded at 1:27:18 (882 wanted, 884 read) was refused by the segment
    /// column on a 1 s slack. Refusal allows the rounding; the completion
    /// is still vouched for on the tighter one.
    #[test]
    fn a_segment_two_seconds_off_a_transition_anchor_is_not_refused() {
        let mut m = race_tracker();
        let pass = |cat: &[&str], steel: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Uninvited", &["12:39", "1:26:37"]),
                    row("(Any%)", cat),
                    row("Steel Legion", steel),
                    row("(Any% All Bosses)", &["0:32", "1:39:44"]),
                    row("Moon Crystal", &["14:28", "4:09:57"]),
                ],
            )
        };
        let (h, min) = (3_600_000, 60_000);
        let mut t = 1_000;
        let mut total = h + 26 * min + 50_000;
        // The transition under way, then done at 1:27:18; Steel Legion on.
        for _ in 0..2 {
            let b = pass(&["+0:05", "0:42", "1:27:19"], &["11:52", "1:39:12"]);
            m.observe(&b, t, Some(total));
            t += min;
            total += min;
        }
        for _ in 0..3 {
            let b = pass(&["0:42", "1:27:18"], &["+0:05", "11:52", "1:39:12"]);
            m.observe(&b, t, Some(total));
            t += min;
            total += min;
        }
        // Steel Legion done: 14:44 at 1:42:00, two seconds off 1:27:18 + 14:44.
        // The column never agrees within the second, so the arithmetic's
        // value is filed once the segment's patience runs out.
        total = h + 42 * min + 5_000;
        let mut seen = Vec::new();
        for _ in 0..8 {
            let b = pass(&["0:42", "1:27:18"], &["+2:48", "14:44", "1:42:00"]);
            seen.extend(m.observe(&b, t, Some(total)));
            t += min;
            total += min;
        }
        let steel: Vec<_> = seen.iter().filter(|c| c.game == "Steel Legion").collect();
        assert_eq!(steel.len(), 1, "{seen:?}");
        assert_eq!(steel[0].cumulative_ms, h + 42 * min);
        assert!(
            (steel[0].segment_ms - (14 * min + 44_000)).abs() <= 2_000,
            "{}",
            steel[0].segment_ms
        );
    }

    /// The broadcast ends within a minute of the last game's finish: the
    /// finished row had one pass, which is one short of settling, and no
    /// second one is coming. At the close the row is filed from that pass
    /// when the row above plus its segment is where the total stands; while
    /// the game is still going its comparison is all the row shows, and
    /// that sum is nowhere near the total.
    #[test]
    fn a_finish_the_broadcast_ends_on_is_filed_at_the_close() {
        let mut m = race_tracker();
        let pass = |jaws: &[&str], cat: &[&str], moon: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Celeste Mario", &["12:48", "4:33:19"]),
                    row("(Any%)", &["0:31", "4:33:50"]),
                    row("Jaws", jaws),
                    row("(Any%)", cat),
                    row("Moon Crystal", moon),
                ],
            )
        };
        let (h, min) = (3_600_000, 60_000);
        let mut t = 1_000;
        let mut total = 4 * h + 36 * min;
        // Jaws under way, then done in 7:11 at 4:41:01, its transition after it.
        for _ in 0..3 {
            let b = pass(
                &["+27:00", "6:46", "4:00:02"],
                &["0:30", "4:20:30"],
                &["14:15", "4:14:48"],
            );
            assert!(m.observe(&b, t, Some(total)).is_empty());
            t += min;
            total += min;
        }
        total = 4 * h + 41 * min + 5_000;
        for _ in 0..2 {
            let b = pass(
                &["7:11", "4:41:01"],
                &["+40:59", "0:30", "4:20:30"],
                &["14:15", "4:14:48"],
            );
            let seen = m.observe(&b, t, Some(total));
            t += min;
            total += min;
            if !seen.is_empty() {
                assert_eq!(seen[0].game, "Jaws", "{seen:?}");
            }
        }
        // Moon Crystal under way, the transition row done at 4:41:31.
        for _ in 0..8 {
            let b = pass(
                &["7:11", "4:41:01"],
                &["0:30", "4:41:31"],
                &["+28:43", "14:15", "4:14:48"],
            );
            let seen = m.observe(&b, t, Some(total));
            assert!(seen.iter().all(|c| c.game != "Moon Crystal"), "{seen:?}");
            t += min;
            total += min;
        }
        // A close while the game is still going files nothing.
        assert!(m.close(t).is_empty());
        // The total read 4:54:25 on the pass before the last, and on the
        // last pass of the broadcast the timer went unread: Moon Crystal
        // done in 12:58 at 4:54:30.
        total = 4 * h + 54 * min + 25_000;
        let b = pass(
            &["7:11", "4:41:01"],
            &["0:30", "4:41:31"],
            &["+39:37", "14:15", "4:14:48"],
        );
        assert!(m.observe(&b, t, Some(total)).is_empty());
        t += min;
        let b = pass(
            &["7:11", "4:41:01"],
            &["0:30", "4:41:31"],
            &["12:58", "4:54:30"],
        );
        assert!(m.observe(&b, t, None).is_empty());
        let late = m.close(t + 30_000);
        assert_eq!(late.len(), 1, "{late:?}");
        assert_eq!(late[0].game, "Moon Crystal");
        assert_eq!(late[0].segment_ms, 12 * min + 58_000);
        assert_eq!(late[0].cumulative_ms, 4 * h + 54 * min + 29_000);
        // And not twice.
        assert!(m.close(t + 60_000).is_empty());
    }

    /// The runner's row and the rows he has finished print a delta beside
    /// their times; the rows under his show the previous run's times as
    /// comparisons, and behind that pace the marathon total sweeps past
    /// them. A comparison read wrong on its first passes then looks like a
    /// change when it reads right: Faria's 1:52:16 read "92:16" until the
    /// clock stood past 1:52 with Steel Legion still going, the arithmetic
    /// among comparisons agrees with itself, and the day before's Faria was
    /// filed as this day's — with the real Steel Legion refused behind it.
    /// A row under the runner's is a comparison, whatever the total says.
    #[test]
    fn a_row_under_the_runners_row_is_a_comparison_whatever_the_total_says() {
        let mut m = race_tracker();
        let pass = |steel: &[&str], bosses: &[&str], faria: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Uninvited", &["12:56", "1:40:33"]),
                    row("(Any%)", &["0:42", "1:41:15"]),
                    row("Steel Legion", steel),
                    row("(Any% All Bosses)", bosses),
                    row("Faria", faria),
                    row("(Any%)", &["0:31", "1:52:47"]),
                    row("Monster Party", &["12:36", "2:05:24"]),
                    row("Moon Crystal", &["14:15", "4:14:48"]),
                ],
            )
        };
        let (h, min) = (3_600_000, 60_000);
        let mut t = 1_000;
        let mut total = h + 46 * min;
        // Steel Legion under way, behind, and Faria's comparison read
        // without its hour ("92:16" is 92 minutes to the parser).
        for _ in 0..4 {
            let b = pass(
                &["+2:28", "15:39", "1:44:22"],
                &["0:38", "1:44:53"],
                &["7:23", "92:16"],
            );
            assert!(m.observe(&b, t, Some(total)).is_empty());
            t += min;
            total += min;
        }
        // Fourteen more minutes on Steel Legion, the timer running: the
        // clock passes 1:52:16, and the comparison now reads right.
        for i in 0..14 {
            let b = pass(
                &["+8:28", "15:39", "1:44:22"],
                &["0:38", "1:44:53"],
                &["7:23", "1:52:16"],
            );
            let seen = m.observe(&b, t, Some(total));
            assert!(seen.is_empty(), "at {i} (total {}): {seen:?}", total / 1000);
            t += min;
            total += min;
        }
        // Steel Legion done in 18:20 at 1:59:35; the transition row is live.
        let done = || {
            pass(
                &["+14:31", "18:20", "1:59:35"],
                &["+14:31", "0:38", "1:44:53"],
                &["7:23", "1:52:16"],
            )
        };
        total = h + 59 * min + 40_000;
        assert!(m.observe(&done(), t, Some(total)).is_empty());
        t += min;
        let seen = m.observe(&done(), t, Some(total + min));
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Steel Legion");
        assert_eq!(seen[0].cumulative_ms, h + 59 * min + 35_000);
        // Faria live now, still showing its comparison; the clock is past
        // it and nothing is filed.
        t += min;
        total = 2 * h + min;
        for i in 0..6 {
            let b = pass(
                &["+14:31", "18:20", "1:59:35"],
                &["+14:31", "0:38", "2:00:13"],
                &["+14:40", "7:23", "1:52:16"],
            );
            let seen = m.observe(&b, t, Some(total));
            assert!(seen.iter().all(|c| c.game != "Faria"), "at {i}: {seen:?}");
            t += min;
            total += min;
        }
        // And Faria's own finish is taken.
        let fin = || {
            pass(
                &["+14:31", "18:20", "1:59:35"],
                &["+14:31", "0:38", "2:00:13"],
                &["+14:45", "7:28", "2:07:41"],
            )
        };
        total = 2 * h + 7 * min + 50_000;
        // The finished row keeps its delta, which the pass after finds
        // standing still: the pass it first appears on gives no vote.
        let mut seen = m.observe(&fin(), t, Some(total));
        seen.extend(m.observe(&fin(), t + min, Some(total + min)));
        seen.extend(m.observe(&fin(), t + 2 * min, Some(total + 2 * min)));
        let faria: Vec<_> = seen.iter().filter(|c| c.game == "Faria").collect();
        assert_eq!(faria.len(), 1, "{seen:?}");
        assert_eq!(faria[0].cumulative_ms, 2 * h + 7 * min + 41_000);
        assert_eq!(faria[0].segment_ms, 7 * min + 28_000);
    }

    /// After a restart nothing above the runner is recorded, and a
    /// cumulative that lost its hour has no recorded row to take it from.
    /// The row's own comparison is the previous run's time here, minutes
    /// away: the hour is the one that puts the reading nearest it.
    #[test]
    fn after_a_restart_a_cumulative_that_lost_its_hour_takes_it_from_the_comparison() {
        let mut m = race_tracker();
        let pass = |steel: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Excitebike", &["9:11", "1:17:13"]),
                    row("(Selection A)", &["0:30", "1:17:43"]),
                    row("Uninvited", &["13:20", "1:31:03"]),
                    row("(Any%)", &["0:42", "1:31:45"]),
                    row("Steel Legion", steel),
                    row("(Any% All Bosses)", &["0:38", "1:52:52"]),
                    row("Moon Crystal", &["22:25", "5:04:57"]),
                ],
            )
        };
        let h = 3_600_000;
        let cmp = ["16:07", "1:52:14"];
        for i in 0..3 {
            assert!(m
                .observe(
                    &pass(&cmp),
                    1_000 + i * 60_000,
                    Some(h + 35 * 60_000 + i * 60_000)
                )
                .is_empty());
        }
        // He finishes at 1:45:47; the hour digit never reads.
        let done = ["14:01", "45:47"];
        let total = Some(h + 50 * 60_000);
        assert!(m.observe(&pass(&done), 241_000, total).is_empty());
        let seen = m.observe(&pass(&done), 301_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Steel Legion");
        assert_eq!(seen[0].cumulative_ms, h + 45 * 60_000 + 47_000);
        assert_eq!(seen[0].segment_ms, 14 * 60_000 + 1_000);
    }

    /// Rows above the first row the names place count back from it: a game
    /// whose name reads as nothing the roster folds, above a placed one,
    /// has the slot the board's order gives it and is filed as that game.
    #[test]
    fn a_row_above_the_first_placed_one_takes_the_slot_the_order_gives_it() {
        let mut m = race_tracker();
        let pass = |hyd: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Wyrm Tide", hyd),
                    row("", &[]),
                    row("Yoshi", &[]),
                    row("(A Type Any%)", &[]),
                    row("Celeste Mario", &[]),
                    row("Moon Crystal", &[]),
                ],
            )
        };
        let h = 3_600_000;
        assert!(m
            .observe(&pass(&[]), 1_000, Some(3 * h + 53 * 60_000))
            .is_empty());
        assert!(m
            .observe(&pass(&[]), 61_000, Some(3 * h + 54 * 60_000))
            .is_empty());
        let done = ["18:52", "3:54:02"];
        let total = Some(3 * h + 54 * 60_000 + 30_000);
        assert!(m.observe(&pass(&done), 121_000, total).is_empty());
        let seen = m.observe(&pass(&done), 181_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Hydlide");
        assert_eq!(seen[0].slot, 30, "the sixteenth game's row");
        assert_eq!(seen[0].segment_ms, 18 * 60_000 + 52_000);
    }

    /// The one-digit guard reads the comparison from the votes when the
    /// baseline settled as `Empty`: a row chained under a watched row keeps
    /// its comparison only there.
    #[test]
    fn the_one_digit_guard_sees_a_comparison_that_never_settled() {
        let mut slot = Slot::default();
        let h = 3_600_000;
        let misread = 4 * h + 4 * 60_000 + 57_000;
        assert!(!slot.one_digit_from_baseline(misread));
        slot.baseline = Baseline::Empty;
        slot.baseline_votes.insert(
            Some(5 * h + 4 * 60_000 + 57_000),
            Vote {
                count: 1,
                first_ms: 0,
                last_ms: 0,
            },
        );
        assert!(slot.one_digit_from_baseline(misread));
        assert!(!slot.one_digit_from_baseline(4 * h + 38 * 60_000 + 17_000));
    }

    /// A category row whose name never reads is still recorded: it ends at
    /// the cumulative the row under it is measured from, and with it in the
    /// chain the game below is vouched for by the board whatever the total
    /// says. Measured: four games of a twenty-game run refused this way,
    /// the board showing every one, with the total reading 74 hours.
    #[test]
    fn a_category_row_without_a_name_still_anchors_the_row_below() {
        let mut m = race_tracker();
        let pass = |mario: &[&str], cat: &[&str], jaws: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Yoshi", &["7:28", "3:56:40"]),
                    row("pe Any%)", &["0:30", "3:57:11"]),
                    row("Mario", mario),
                    row("", cat),
                    row("jaws", jaws),
                    row("", &[]),
                    row("doon Crystal", &["19:11", "4:38:17"]),
                ],
            )
        };
        let h = 3_600_000;
        // Celeste under way with its comparison showing; the clock is right.
        let cmp = ["21:09", "4:18:21"];
        let jaws_cmp = ["7:57", "18:35"];
        for i in 0..3 {
            let total = Some(4 * h + 10 * 60_000 + i * 60_000);
            assert!(m
                .observe(&pass(&cmp, &[], &jaws_cmp), 1_000 + i * 60_000, total)
                .is_empty());
        }
        // Celeste finishes at 4:16:20 with the total agreeing.
        let mario = ["19:08", "4:16:20"];
        let total = Some(4 * h + 16 * 60_000 + 40_000);
        assert!(m
            .observe(&pass(&mario, &[], &jaws_cmp), 181_000, total)
            .is_empty());
        let seen = m.observe(&pass(&mario, &[], &jaws_cmp), 241_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Celeste Mario's Zap n Dash");
        // From here the total reads 74 hours. The category row ends at
        // 4:16:50, its name never reading; then Jaws finishes at 4:24:10.
        let bad_total = Some(74 * h + 24 * 60_000);
        let cat = ["0:30", "4:16:50"];
        for t in [301_000, 361_000] {
            assert!(m
                .observe(&pass(&mario, &cat, &jaws_cmp), t, bad_total)
                .is_empty());
        }
        let done = ["7:20", "4:24:10"];
        assert!(m
            .observe(&pass(&mario, &cat, &done), 421_000, bad_total)
            .is_empty());
        let seen = m.observe(&pass(&mario, &cat, &done), 481_000, bad_total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Jaws");
        assert_eq!(seen[0].cumulative_ms, 4 * h + 24 * 60_000 + 10_000);
        assert_eq!(seen[0].segment_ms, 7 * 60_000 + 20_000);
        assert!(!seen[0].backfilled);
    }

    /// A total further than an hour past anything the board shows is not
    /// this clock; the board's comparisons bound it from the first pass.
    #[test]
    fn a_total_beyond_the_board_is_ignored() {
        let mut m = race_tracker();
        let b = board(
            Some("Practice Run"),
            vec![
                row("Jaws", &["7:57", "4:18:35"]),
                row("(Any%)", &[]),
                row("Moon Crystal", &["19:11", "4:38:17"]),
            ],
        );
        let h = 3_600_000;
        assert!(m.observe(&b, 1_000, Some(74 * h + 24 * 60_000)).is_empty());
        assert_eq!(
            m.total_ms, None,
            "74 hours against a board topping out at 4:38:17"
        );
        assert_eq!(m.total_refused, 1);
        assert!(m.observe(&b, 61_000, Some(4 * h + 20 * 60_000)).is_empty());
        assert_eq!(m.total_ms, Some(4 * h + 20 * 60_000));
        assert!(m.observe(&b, 121_000, Some(5 * h + 30 * 60_000)).is_empty());
        assert_eq!(
            m.total_ms,
            Some(5 * h + 30 * 60_000),
            "within the hour past the board"
        );
    }

    /// A settled, coherent cumulative that nothing vouches for is counted
    /// per pass, and the session-close line names the row.
    #[test]
    fn a_row_nothing_vouches_for_is_named_on_the_close_line() {
        let mut m = race_tracker();
        let pass = |jaws: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Mario", &["19:08", "4:16:20"]),
                    row("(Any%)", &[]),
                    row("Jaws", jaws),
                    row("(Any%)", &[]),
                    row("Moon Crystal", &["19:11", "4:38:17"]),
                ],
            )
        };
        for i in 0..3 {
            assert!(m
                .observe(&pass(&["7:57", "4:18:35"]), 1_000 + i * 60_000, None)
                .is_empty());
        }
        // Jaws finishes; no category row above ever read, and no total.
        let done = ["7:20", "4:24:10"];
        for i in 3..10 {
            assert!(m.observe(&pass(&done), 1_000 + i * 60_000, None).is_empty());
        }
        assert_eq!(
            m.slots[36].unvouched, 6,
            "counted from the pass the votes settled"
        );
        assert!(m.describe().contains("unvouched: Jaws"), "{}", m.describe());
    }

    /// A segment column tied between a right reading and a wrong one files
    /// with the reading the arithmetic agrees with, on the pass the guards
    /// pass. Measured: the last game's 13:14 read 13:14, 13:24, 13:14, 13:24,
    /// 13:34 beside a cumulative read the same five times, the tie went to
    /// the larger value, and the row was left waiting when the stream ended.
    #[test]
    fn a_tied_segment_column_goes_the_way_of_the_arithmetic() {
        let mut m = race_tracker();
        let pass = |jaws: &[&str], cat: &[&str], moon: &[&str]| {
            board(
                Some("Practice Run"),
                vec![
                    row("Celeste Mario", &["14:50", "4:00:12"]),
                    row("(Any%)", &["0:31", "4:00:43"]),
                    row("Jaws", jaws),
                    row("(Any% No Manip)", cat),
                    row("Moon Crystal", moon),
                ],
            )
        };
        let h = 3_600_000;
        let cmp = ["7:20", "4:08:03"];
        let moon_cmp = ["19:11", "4:38:17"];
        for i in 0..3 {
            let total = Some(4 * h + 2 * 60_000 + i * 60_000);
            assert!(m
                .observe(&pass(&cmp, &[], &moon_cmp), 1_000 + i * 60_000, total)
                .is_empty());
        }
        // Jaws finishes at 4:07:14, then its category row at 4:07:45.
        let jaws = ["6:31", "4:07:14"];
        let total = Some(4 * h + 7 * 60_000 + 30_000);
        assert!(m
            .observe(&pass(&jaws, &[], &moon_cmp), 181_000, total)
            .is_empty());
        let seen = m.observe(&pass(&jaws, &[], &moon_cmp), 241_000, total);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Jaws");
        let cat = ["0:31", "4:07:45"];
        for t in [301_000, 361_000] {
            assert!(m
                .observe(&pass(&jaws, &cat, &moon_cmp), t, total)
                .is_empty());
        }
        // Moon Crystal finishes at 4:20:59; its segment reads 13:14 and 13:24
        // by turns, the total agreeing on the last pass only.
        let reads = [
            ("13:14", None),
            ("13:24", None),
            ("13:14", None),
            ("13:24", None),
            ("13:34", Some(4 * h + 20 * 60_000 + 59_000)),
        ];
        let mut seen = Vec::new();
        for (i, (seg, total)) in reads.iter().enumerate() {
            seen.extend(m.observe(
                &pass(&jaws, &cat, &[seg, "4:20:59"]),
                421_000 + i as i64 * 60_000,
                *total,
            ));
        }
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].game, "Moon Crystal");
        assert_eq!(seen[0].segment_ms, 13 * 60_000 + 14_000);
        assert!(!seen[0].segment_derived);
    }

    /// A pane titled with one of the event's own games, six split rows with
    /// times under it, is that game's practice pane and not the event's
    /// board, whatever its shape says.
    #[test]
    fn a_practice_pane_of_a_roster_game_is_not_the_events_board() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/big20-roster.toml");
        cfg.games = vec![GameAlias {
            name: "Big 20 #23 run".into(),
            category: Some("Big 20 #23 run".into()),
            r#match: vec!["big 20".into(), "practice run".into()],
            mode: GameMode::Board,
            roster: Some(path.display().to_string()),
            rosters: Arc::new(crate::roster::Rosters::load(&path).expect("the shipped roster")),
        }];
        let pane = board(
            Some("Celeste Mario's Zap Dash!"),
            vec![
                row("Evil Forest", &["1:07.0", "1:07.0"]),
                row("Waylaid Street", &["1:25.6", "2:32.7"]),
                row("Count's Castle", &["1:53.1", "4:26.3"]),
                row("Pirate Ship", &["1:36.9", "6:03.2"]),
                row("Madonna Mine", &["2:09.4", "8:12.7"]),
                row("Laboratory 1", &["1:49.7", "10:02.5"]),
            ],
        );
        assert!(!matches!(classify(&pane, &cfg, None), Verdict::Board(_)));
        // The board itself, untitled, is still the board.
        let untitled = board(
            None,
            vec![
                row("Die Hard", &["2:17", "2:17"]),
                row("(Any% Beginner)", &["0:31", "2:48"]),
                row("Pac-Mania", &["7:24", "10:12"]),
                row("(Sandbox)", &["0:30", "10:42"]),
                row("Double Dragon II", &["23:06", "33:48"]),
                row("(Game Normal)", &["0:33", "34:21"]),
            ],
        );
        assert!(matches!(classify(&untitled, &cfg, None), Verdict::Board(_)));
    }
}

/// Whole Big 20 practice days (tests/fixtures/race/), pass by pass as the
/// tracker was handed them live, replayed through the deployed config —
/// live.toml and the race roster — against the runs verified for that day.
/// What the race audit (scripts/audit-race.sh) checks over its corpus,
/// pinned in the repository so CI checks it too, and the ground the
/// disruption cases below stand on.
#[cfg(test)]
mod race_fixtures {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        passes: Vec<FPass>,
        expect: Vec<Key>,
    }

    #[derive(serde::Deserialize)]
    struct FPass {
        t_ms: i64,
        total_ms: Option<i64>,
        title: Option<String>,
        rows: Vec<FRow>,
    }

    #[derive(serde::Deserialize)]
    struct FRow {
        name: Option<String>,
        cells: Vec<String>,
    }

    #[derive(serde::Deserialize, Debug)]
    struct Key {
        game: String,
        cumulative_ms: i64,
        segment_ms: i64,
    }

    fn config() -> Config {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut cfg = Config::load(&root.join("live.toml")).expect("live.toml");
        // The roster path in live.toml is relative to the repository.
        for g in &mut cfg.games {
            if let Some(r) = &g.roster {
                let p = root.join(r);
                g.rosters = std::sync::Arc::new(crate::roster::Rosters::load(&p).expect("roster"));
            }
        }
        cfg
    }

    fn load(day: &str) -> (Vec<Pass>, Vec<Key>) {
        let path = format!(
            "{}/tests/fixtures/race/{day}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let fx: Fixture = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"));
        let passes = fx
            .passes
            .into_iter()
            .map(|p| Pass {
                at_ms: p.t_ms,
                total_ms: p.total_ms,
                watched_from_ms: None,
                board: Board {
                    title: p.title,
                    subtitle: None,
                    counter: None,
                    rows: p
                        .rows
                        .into_iter()
                        .map(|r| BoardRow {
                            name: r.name,
                            cells: r.cells,
                            y: 0,
                        })
                        .collect(),
                },
            })
            .collect();
        (passes, fx.expect)
    }

    /// Every game of the key filed once, at its cumulative and segment to
    /// within the second the board rounds to, and nothing else filed.
    fn check(day: &str, passes: &[Pass], key: &[Key], disrupt: Option<Disruption>) {
        let got = replay_disrupted(&config(), passes, disrupt);
        let mut bad = Vec::new();
        for k in key {
            let filed: Vec<&Completion> = got.out.iter().filter(|c| c.game == k.game).collect();
            match filed.as_slice() {
                [] => bad.push(format!("{} not filed", k.game)),
                [c] => {
                    if (c.cumulative_ms - k.cumulative_ms).abs() > 1_500
                        || (c.segment_ms - k.segment_ms).abs() > 1_500
                    {
                        bad.push(format!(
                            "{} filed at {}/{}, not {}/{}",
                            k.game,
                            c.cumulative_ms / 1000,
                            c.segment_ms / 1000,
                            k.cumulative_ms / 1000,
                            k.segment_ms / 1000
                        ));
                    }
                }
                many => bad.push(format!("{} filed {} times", k.game, many.len())),
            }
        }
        for c in &got.out {
            if !key.iter().any(|k| k.game == c.game) {
                bad.push(format!("{} filed and not in the key", c.game));
            }
        }
        assert!(
            bad.is_empty(),
            "{day} {disrupt:?}: {}\n{}",
            bad.join("; "),
            got.summary
        );
    }

    #[test]
    fn a_whole_practice_day_files_every_game() {
        for day in ["2026-09-29-live", "2026-10-01-live"] {
            let (passes, key) = load(day);
            assert_eq!(key.len(), 20);
            check(day, &passes, &key, None);
        }
    }

    /// Three pane passes lost (2:10:55 to 2:12:55 on the clock) with the
    /// transition row above Parallel World unrecorded: its comparison
    /// 2:17:45 was filed as his finish minutes before the clock reached it,
    /// and Mega Man 6 was lost behind it.
    /// 2026-10-06's second practice run, as the restarted bot met it: a new
    /// tracker seeded with the first run's twenty completions. The second
    /// run's Monster Party finished on 1:54:17, the very cumulative the
    /// first run's Faria had, and a seed of bare cumulatives took it for
    /// that and never filed it. With the games the seed came filed under,
    /// it is filed, and every game of the run once.
    #[test]
    fn a_second_run_files_a_game_that_ended_on_the_first_runs_cumulative() {
        let cfg = config();
        let alias = cfg
            .games
            .iter()
            .find(|g| g.name == "Big 20 #23 run")
            .expect("the race in live.toml");
        let (passes, _) = load("2026-10-06-second-run");
        let first: Vec<(i64, String)> = [
            (253_000, "Die Hard"),
            (714_000, "Pac-Mania"),
            (2_170_000, "Double Dragon II: The Revenge"),
            (2_851_000, "Crisis Force"),
            (4_118_000, "Kid Klown in Night Mayor World"),
            (4_675_000, "Excitebike"),
            (5_531_000, "Uninvited"),
            (6_374_000, "Steel Legion"),
            (6_857_000, "Faria"),
            (7_628_000, "Monster Party"),
            (8_432_000, "Parallel World"),
            (9_149_000, "Mega Man 6"),
            (9_989_000, "New Ghostbusters II"),
            (10_182_000, "Mini Putt"),
            (11_487_000, "The Flintstones: Surprise at Dinosaur Peak"),
            (12_483_000, "Hydlide"),
            (12_910_000, "Yoshi"),
            (13_678_000, "Celeste Mario's Zap n Dash"),
            (14_126_000, "Jaws"),
            (14_971_000, "Moon Crystal"),
        ]
        .map(|(c, g)| (c, g.to_string()))
        .to_vec();
        let run = |games: bool| {
            let mut m = Marathon::new(alias.name.clone(), alias.rosters.clone());
            m.seed(&cums(&first));
            if games {
                m.filed_as(&first);
            }
            let mut out = Vec::new();
            for p in &passes {
                out.extend(m.observe(&p.board, p.at_ms, p.total_ms));
            }
            out.extend(m.close(passes.last().expect("passes").at_ms));
            out
        };
        let bare = run(false);
        assert!(
            !bare.iter().any(|c| c.game == "Monster Party"),
            "the live bot's miss, which the test stands on"
        );
        let filed = run(true);
        let mp: Vec<_> = filed.iter().filter(|c| c.game == "Monster Party").collect();
        assert_eq!(mp.len(), 1, "{mp:?}");
        assert_eq!(
            (mp[0].cumulative_ms, mp[0].segment_ms),
            (6_857_000, 706_000)
        );
        let mut games: Vec<&str> = filed.iter().map(|c| c.game.as_str()).collect();
        games.sort_unstable();
        games.dedup();
        assert_eq!(games.len(), filed.len(), "a game filed twice");
        assert_eq!(filed.len(), bare.len() + 1);
    }

    /// Race day may title the board something no practice day did. The
    /// rows still say which event it is: today's second run, with its title
    /// swapped for one `live.toml` matches nothing of (and with none at
    /// all), is taken up as the race and files what it filed under its own
    /// title.
    #[test]
    fn the_race_is_tracked_whatever_its_title() {
        let cfg = config();
        let (passes, _) = load("2026-10-06-second-run");
        let filed = |title: Option<&str>| {
            let passes: Vec<Pass> = passes
                .iter()
                .map(|p| Pass {
                    at_ms: p.at_ms,
                    total_ms: p.total_ms,
                    watched_from_ms: None,
                    board: Board {
                        title: title.map(str::to_string),
                        ..p.board.clone()
                    },
                })
                .collect();
            let (out, _) = replay(&cfg, &passes, None);
            out.into_iter()
                .map(|c| (c.game, c.cumulative_ms))
                .collect::<Vec<_>>()
        };
        let as_titled = filed(Some("Practice Run"));
        assert!(as_titled.len() >= 18, "{}", as_titled.len());
        assert_eq!(filed(Some("Welcome to the Gauntlet")), as_titled);
        assert_eq!(filed(None), as_titled);
    }

    /// 2026-10-07: a full run, then a second. The hand-over to the second
    /// happens once. Live, the tracker taken up for it inherited the first
    /// run's rows (the board shows them as its comparisons, and the
    /// database holds them, game and all) and took its own run for a new
    /// one every four minutes, against the first run's 3:47:35 and then a
    /// 43:05 category row. A new run is measured against what the tracker
    /// itself filed.
    #[test]
    fn a_second_run_is_handed_over_once() {
        let cfg = config();
        let (passes, _) = load("2026-10-07-two-runs");
        let r = replay_disrupted(&cfg, &passes, None);
        assert_eq!(r.new_runs, 1, "{}", r.summary);
        let second: Vec<&str> = r
            .out
            .iter()
            .skip_while(|c| c.game != "Moon Crystal")
            .skip(1)
            .map(|c| c.game.as_str())
            .collect();
        // The capture ends 45 minutes into the second run: its first four
        // games, each once.
        let mut got = second.clone();
        got.sort_unstable();
        assert_eq!(
            got,
            [
                "Crisis Force",
                "Die Hard",
                "Double Dragon II: The Revenge",
                "Pac-Mania"
            ],
            "{second:?}"
        );
    }

    /// A one-game practice pane is not the race board, however it is
    /// shaped. 2026-10-16: Crystalis, eight split rows with their names
    /// damaged to "of Water" and "tant" and the title read as its category
    /// line, was locked on as the race board; 2026-10-14: Dragon Warrior
    /// II, eight rows with no names at all. Neither names a game of the
    /// race, so neither is its board; a race board does, by its rows.
    #[test]
    fn a_practice_pane_whose_rows_name_no_game_of_the_race_is_not_its_board() {
        let cfg = config();
        let row = |name: &str, cells: &[&str]| BoardRow {
            name: (!name.is_empty()).then(|| name.to_string()),
            cells: cells.iter().map(|c| c.to_string()).collect(),
            y: 0,
        };
        let is_board = |b: &Board| matches!(classify(b, &cfg, None), Verdict::Board(_));
        let crystalis = Board {
            title: Some("Any% Warp".into()),
            subtitle: None,
            counter: Some("14".into()),
            rows: vec![
                row("", &["3:03.8", "3:03.8"]),
                row("", &["2:19.7", "3:23.5"]),
                row("", &["6:31.7", "11:55.3"]),
                row("", &["7:57.4", "19:52.8"]),
                row("", &["8:43.3", "28:36.1"]),
                row("of Water", &["2:06.0", "30:42.2"]),
                row("tant", &["4:29.6", "35:11.8"]),
                row("", &["16:22.3", "1:28:21.8"]),
            ],
        };
        assert!(!is_board(&crystalis), "Crystalis taken for the race board");
        // The same pane on another pass: "Bow of Moon" read as "Moon", which
        // the roster matcher forgives as Moon Crystal. One such row is not
        // the race.
        let crystalis_later = Board {
            title: Some("Any% Warp".into()),
            subtitle: None,
            counter: None,
            rows: vec![
                row("tant", &["6:42.0", "52:28.0"]),
                row("np", &["5:01.0", "57:29.0"]),
                row("", &["8:57.1", "1:06:26.1"]),
                row("Moon", &["3:01.5", "1:09:27.7"]),
                row("of Thunder", &["13:07.1", "1:22:34.8"]),
                row("", &["15:25.5", "1:10:48.0"]),
                row("ting", &["1:11.4", "1:11:59.4"]),
                row("", &["16:22.3", "1:28:21.8"]),
            ],
        };
        assert!(
            !is_board(&crystalis_later),
            "Crystalis, a row read as Moon, taken for the race board"
        );
        // The same pane late in the run, its row names damaged to three
        // letters, which the matcher forgives as games of the race: "ter"
        // as Monster Party, "int" as The Flintstones, "oon" as Moon Crystal.
        // A race tracker started on this pass on 2026-10-16 and filed the
        // Moon split as a race run. Fragments that short name nothing here.
        let crystalis_fragments = Board {
            title: Some("Crystalis".into()),
            subtitle: Some("Any% No Wild Warp".into()),
            counter: None,
            rows: vec![
                row("Water", &["2:06.0", "30:42.2"]),
                row("int", &["4:29.6", "35:11.8"]),
                row("ter", &["3:52.6", "39:04.4"]),
                row("oon", &["8:41.0", "47:21.9"]),
                row("Thunder", &["1:37.6", "48:59.5"]),
                row("ng", &["6:58.7", "55:58.2"]),
            ],
        };
        assert!(
            !is_board(&crystalis_fragments),
            "Crystalis, rows read as fragments, taken for the race board"
        );
        let dragon_warrior = Board {
            title: Some("Dragon Warrior Il".into()),
            subtitle: None,
            counter: None,
            rows: vec![
                row("", &["-6:57", "12:19.6", "12:19.6"]),
                row("S", &["16:22.7", "35:39.8"]),
                row("", &["45:51.4", "1:21:31.2"]),
                row("", &["17:34.0", "1:39:05.3"]),
                row("", &["21:23.5", "2:00:28.9"]),
                row("", &["26:04.9", "2:26:33.8"]),
                row("", &["1:10:31.5", "3:37:05.4"]),
                row("", &["1:56:07.0", "7:29:56.9"]),
            ],
        };
        assert!(
            !is_board(&dragon_warrior),
            "Dragon Warrior II taken for the race board"
        );
        // The race board under a title nothing knows, its rows naming its
        // games: still the race.
        let (passes, _) = load("2026-10-07-two-runs");
        let race = Board {
            title: Some("Game Total".into()),
            ..passes[40].board.clone()
        };
        assert!(
            matches!(classify(&race, &cfg, None), Verdict::Board(a) if a.name == "Big 20 #23 run")
        );
    }

    /// After a drop the title may read nothing and the rows too little for
    /// the verdict to recognise the race board on its own; a tracker set
    /// aside that recognises one of its rows is enough to take it back up.
    /// With no tracker held, the same pass says nothing.
    #[test]
    fn a_held_tracker_recognises_its_board_by_one_row() {
        let cfg = config();
        let alias = cfg
            .games
            .iter()
            .find(|g| g.name == "Big 20 #23 run")
            .expect("the race in live.toml");
        let (passes, _) = load("2026-10-07-two-runs");
        let mut m = Marathon::new(alias.name.clone(), alias.rosters.clone());
        for p in &passes[..40] {
            m.observe(&p.board, p.at_ms, p.total_ms);
        }
        let known = m
            .slots
            .iter()
            .filter_map(Slot::name)
            .next()
            .expect("a settled name")
            .to_string();
        let mut board = Board {
            title: Some("Game Total".into()),
            ..passes[40].board.clone()
        };
        for r in board.rows.iter_mut() {
            r.name = None;
        }
        board.rows[2].name = Some(known);
        assert!(matches!(classify(&board, &cfg, None), Verdict::Silent));
        assert!(
            matches!(classify(&board, &cfg, Some(&m)), Verdict::Board(a) if a.name == alias.name)
        );
    }

    /// The new-run judge on the races captured whole: no pass of either
    /// day, misread totals and all, ends the tracker in force.
    #[test]
    fn a_race_is_never_taken_for_a_new_run_of_itself() {
        let cfg = config();
        let alias = cfg
            .games
            .iter()
            .find(|g| g.name == "Big 20 #23 run")
            .expect("the race in live.toml");
        for day in ["2026-09-29-live", "2026-10-01-live"] {
            let (passes, _) = load(day);
            let mut m = Marathon::new(alias.name.clone(), alias.rosters.clone());
            for p in &passes {
                assert!(
                    !m.new_run_under(p.at_ms, p.total_ms),
                    "{day}: a new run at {} on total {:?}",
                    p.at_ms,
                    p.total_ms
                );
                m.observe(&p.board, p.at_ms, p.total_ms);
            }
        }
    }

    /// 2026-10-06: a second practice run started on the same broadcast and
    /// the tracker in force filed none of it. The clock starting again from
    /// zero ends it within three passes; the running clock read without
    /// its hour, which keeps time just as well, does not.
    #[test]
    fn a_second_run_of_the_race_ends_the_tracker_in_force() {
        let cfg = config();
        let alias = cfg
            .games
            .iter()
            .find(|g| g.name == "Big 20 #23 run")
            .expect("the race in live.toml");
        let (passes, _) = load("2026-10-01-live");
        let mut m = Marathon::new(alias.name.clone(), alias.rosters.clone());
        let upto = passes
            .iter()
            .rposition(|p| p.total_ms.is_some_and(|t| t > 3_600_000))
            .expect("a pass past the hour");
        for p in &passes[..=upto] {
            m.new_run_under(p.at_ms, p.total_ms);
            m.observe(&p.board, p.at_ms, p.total_ms);
        }
        let last = &passes[upto];
        let total = last.total_ms.expect("a total on the last pass");
        assert!(total > 3_600_000, "past the hour: {total}");
        // A clock five minutes behind the furthest row filed, keeping time:
        // a row filed ahead of the clock (10-01 after a drop), no new run.
        let furthest = m
            .slots
            .iter()
            .filter_map(|s| s.recorded)
            .max()
            .expect("rows filed");
        let mut at = last.at_ms;
        for k in 1..=5 {
            at += 60_000;
            assert!(
                !m.new_run_under(at, Some(furthest - 300_000 + k * 60_000)),
                "a clock behind a row filed ahead of it, pass {k}"
            );
        }
        // The clock back where it was.
        assert!(!m.new_run_under(at + 60_000, Some(total + (at + 60_000 - last.at_ms))));
        at += 60_000;
        // Two running passes, then the hour lost for five.
        for k in 1..=2 {
            at += 60_000;
            assert!(!m.new_run_under(at, Some(total + k * 60_000)));
        }
        let run = total + 2 * 60_000;
        for k in 1..=5 {
            at += 60_000;
            assert!(
                !m.new_run_under(at, Some(run + k * 60_000 - 3_600_000)),
                "the hour lost at pass {k}"
            );
        }
        // A stopped total misread the same way every pass keeps no time.
        for _ in 0..5 {
            at += 60_000;
            assert!(!m.new_run_under(at, Some(9 * 60_000 + 31_000)));
        }
        // The clock reset and waiting at zero before he starts it.
        for _ in 0..3 {
            at += 60_000;
            assert!(!m.new_run_under(at, Some(0)));
        }
        // A new run: twenty seconds in, then a minute a pass. The reset
        // clock at zero keeps time with it, so the new run is dated from
        // the last zero, and known a pass sooner.
        let fresh: Vec<bool> = (0..4)
            .map(|k| m.new_run_under(at + (k + 1) * 60_000, Some(20_000 + k * 60_000)))
            .collect();
        assert_eq!(fresh, [false, true, true, true]);
        assert_eq!(m.new_run_since(), Some(at));
    }

    /// A tracker written out as the bot's checkpoint and read back carries
    /// on exactly as the one that never stopped: the same completions, to
    /// the millisecond, from the pass it was saved after.
    #[test]
    fn a_checkpoint_read_back_carries_on_as_if_never_stopped() {
        let cfg = config();
        let alias = cfg
            .games
            .iter()
            .find(|g| g.name == "Big 20 #23 run")
            .expect("the race in live.toml");
        let (passes, _) = load("2026-10-01-live");
        let mut kept = Marathon::new(alias.name.clone(), alias.rosters.clone());
        for p in &passes[..150] {
            kept.observe(&p.board, p.at_ms, p.total_ms);
        }
        let text = serde_json::to_string(&kept).expect("serialise");
        let mut back: Marathon = serde_json::from_str(&text).expect("read back");
        // The restarted bot logs the checkpoint before it resumes it, with
        // no rosters yet: that described a roster by an index into nothing
        // and panicked, so every restart within the half hour crash-looped.
        assert!(
            back.describe().contains(", roster ?"),
            "{}",
            back.describe()
        );
        back.resume(alias.rosters.clone(), &[]);
        let rows = |c: Vec<Completion>| {
            c.into_iter()
                .map(|c| (c.slot, c.game, c.cumulative_ms, c.segment_ms, c.ended_at_ms))
                .collect::<Vec<_>>()
        };
        for p in &passes[150..] {
            assert_eq!(
                rows(kept.observe(&p.board, p.at_ms, p.total_ms)),
                rows(back.observe(&p.board, p.at_ms, p.total_ms)),
                "at {}",
                p.at_ms
            );
        }
        let end = passes.last().expect("passes").at_ms;
        assert_eq!(rows(kept.close(end)), rows(back.close(end)));
    }

    /// Every kind of interruption at the points that cost a game before the
    /// tracker was kept across them: the first minutes, mid-run, a game
    /// finishing in the gap, a row still settling when the drop came (217,
    /// two passes after a total misread 5:13:31), and Moon Crystal's last
    /// minutes, where a two-minute drop lost the race's final on every
    /// corpus day. An eight-minute drop from Moon Crystal's last minutes
    /// outlasts this broadcast, which ended at 3:56:20 on the clock: nothing
    /// shows the final, and none is asked for.
    #[test]
    fn a_drop_or_a_restart_mid_race_loses_nothing() {
        let (passes, key) = load("2026-10-01-live");
        let early = [26, 33, 96, 108, 124, 162, 214, 217, 241];
        let late = [255, 257, 258];
        for (kind, gap_ms, points) in [
            (DisruptKind::Offline, 120_000, &early[..]),
            (DisruptKind::Offline, 120_000, &late[..]),
            (DisruptKind::Offline, 480_000, &early[..]),
            (DisruptKind::Crash, 60_000, &early[..]),
            (DisruptKind::Crash, 60_000, &late[..]),
            (DisruptKind::Sigterm, 30_000, &early[..]),
            (DisruptKind::Sigterm, 30_000, &late[..]),
        ] {
            for &at_pass in points {
                let d = Disruption {
                    at_pass,
                    gap_ms,
                    kind,
                };
                check("2026-10-01-live", &passes, &key, Some(d));
            }
        }
    }

    #[test]
    fn a_comparison_is_not_filed_ahead_of_the_clock() {
        let (mut passes, key) = load("2026-09-29-live");
        passes.drain(147..150);
        check("2026-09-29-live less three passes", &passes, &key, None);
    }
}

/// An event board nobody here tracks, and a dated event that has been run:
/// what kept November's Arcathlons out of the live database as anything.
#[cfg(test)]
mod event_boards {
    use super::*;

    /// `live.toml` as deployed, its roster read from the repository.
    fn live() -> Config {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut cfg = Config::load(&root.join("live.toml")).expect("live.toml");
        for g in &mut cfg.games {
            if let Some(r) = &g.roster {
                let p = root.join(r);
                g.rosters = std::sync::Arc::new(crate::roster::Rosters::load(&p).expect("roster"));
            }
        }
        cfg
    }

    fn row(name: &str, cells: &[&str]) -> BoardRow {
        BoardRow {
            name: (!name.is_empty()).then(|| name.to_string()),
            cells: cells.iter().map(|c| c.to_string()).collect(),
            y: 0,
        }
    }

    fn board(title: Option<&str>, subtitle: Option<&str>, rows: Vec<BoardRow>) -> Board {
        Board {
            title: title.map(str::to_string),
            subtitle: subtitle.map(str::to_string),
            counter: None,
            rows,
        }
    }

    fn day(m: u32, d: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(2026, m, d)
            .unwrap()
            .and_hms_opt(18, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    /// Arcathlon #10 two hours in, as the live layouts read it on
    /// 2026-11-24 (boards-2939516301.jsonl): the names clipped on the left,
    /// four finished rows, the rest without times.
    fn arcathlon_ten() -> Vec<BoardRow> {
        vec![
            row("slifomia Raisins", &["9:41", "9:41"]),
            row("ster\u{2019}s Quest", &["34:57", "44:38"]),
            row("argoyle's Quest II", &["39:23", "1:24:02"]),
            row("d Icarus", &["41:17", "2:05:20"]),
            row("ini Putt", &[]),
            row("onster Party", &[]),
            row("oon Crystal", &[]),
            row("C. Pro-Am", &[]),
            row("tris", &[]),
            row("linvited", &[]),
        ]
    }

    /// The race's only board-mode entry took any marathon-shaped board two
    /// of whose rows named two of its games, and Arcathlon #10 shares four
    /// with the race. From the day after the race's date the entry is
    /// started by a title that names it and by nothing else.
    #[test]
    fn a_race_that_has_been_run_claims_a_board_by_its_title_only() {
        let cfg = live();
        let untitled = board(None, None, arcathlon_ten());
        let misread = board(Some("a het"), Some("Arcathion #10"), arcathlon_ten());
        // Before the race, as it always was: this is the rule that tracked
        // the race board under a title nothing knew.
        assert!(matches!(
            classify_at(&untitled, &cfg, None, day(10, 1)),
            Verdict::Board(a) if a.name == "Big 20 #23 run"
        ));
        // The race was 2026-10-10.
        for b in [&untitled, &misread] {
            assert!(
                !matches!(classify_at(b, &cfg, None, day(11, 24)), Verdict::Board(_)),
                "an Arcathlon board taken for the race's a month after it"
            );
        }
        // A board whose title names the race is still the race's.
        let titled = board(Some("Big 20 #23"), Some("Practice Run"), arcathlon_ten());
        assert!(matches!(
            classify_at(&titled, &cfg, None, day(11, 24)),
            Verdict::Board(a) if a.name == "Big 20 #23 run"
        ));
        // And an undated event is never over: the Arcathlon's own entry, in
        // board mode, takes its board by the rows on any day.
        let mut arca = cfg.clone();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        arca.games = vec![GameAlias {
            name: "Arcathlon".into(),
            category: Some("10 games".into()),
            r#match: vec!["arcath".into(), "randomized".into()],
            mode: GameMode::Board,
            roster: Some(path.display().to_string()),
            rosters: Arc::new(crate::roster::Rosters::load(&path).expect("rosters")),
        }];
        assert!(matches!(
            classify_at(&untitled, &arca, None, day(11, 24)),
            Verdict::Board(a) if a.name == "Arcathlon"
        ));
        // Tracked there, so it is nobody's untracked board.
        assert_eq!(sighting(&untitled, &arca, day(11, 24)), Sighting::Silent);
    }

    /// The board is known by its header on either line, or by three rows
    /// naming three shipped games; a practice pane, the tracked game's own
    /// board and a pane that reads as nothing are not it.
    #[test]
    fn an_event_board_is_known_by_its_header_or_its_rows() {
        let cfg = live();
        let at = day(11, 24);
        let see = |b: &Board| sighting(b, &cfg, at);
        // By the rows, whatever the pass took for the title: nothing, a
        // fragment of the header, the top row's name.
        assert_eq!(see(&board(None, None, arcathlon_ten())), Sighting::Event);
        assert_eq!(
            see(&board(Some("thion 2"), None, arcathlon_ten())),
            Sighting::Event
        );
        assert_eq!(
            see(&board(Some("Shadowgate"), None, arcathlon_ten())),
            Sighting::Event
        );
        // Arcathlon #1 has a row that reads as the tracked game's own name,
        // and a pass that takes it for the title is still the event's.
        let one = vec![
            row("Batman", &["13:58", "13:58"]),
            row("Castlevania", &["16:33", "30:32"]),
            row("Ninja Gaiden", &["12:03", "42:35"]),
            row("Super Mario Bros 3", &["1:05:13", "2:35:32"]),
        ];
        assert_eq!(
            see(&board(Some("Ninja Gaiden"), None, one)),
            Sighting::Event
        );
        // By the header alone, on the title line or the one under it: a
        // randomized draw has no named rows for its first two games.
        assert_eq!(
            see(&board(Some("Randomized Areathion"), None, vec![])),
            Sighting::Event
        );
        assert_eq!(
            see(&board(
                Some("a het"),
                Some("Arcathion #10"),
                vec![row("forma Raisins 9 41", &["9:41"])]
            )),
            Sighting::Event
        );
        // The last two rows read as the header, and no rows at all: what a
        // layout whose crops sit low on the pane makes of this board.
        for (t, s) in [
            ("Rygar", "TMNT"),
            ("ega Man", "inch Out"),
            ("Rockin\u{2019} Kats", "Strider"),
            ("Tetris", "Uninvited"),
            ("City Ransom", "ckin' Kats"),
        ] {
            assert_eq!(
                see(&board(Some(t), Some(s), vec![])),
                Sighting::Event,
                "{t} / {s}"
            );
        }
        // A game over its category is a practice pane's header, and with no
        // rows under it says nothing: Mini Putt's pane has one.
        for (t, s) in [
            ("Mini Putt", "Traditional"),
            ("Kid Icarus", "Any%"),
            ("Rygar", "Any% Glitchless"),
            ("Mega Man 6", "Beat X4 Password Start"),
        ] {
            assert_eq!(
                see(&board(Some(t), Some(s), vec![row("", &["1:02"])])),
                Sighting::Silent,
                "{t} / {s}"
            );
        }
        // The clipped header the vote minted games of: "thion 2", "athion".
        for t in ["thion #2", "athion", "\u{2018}athion", "A rcathlon #2"] {
            assert_eq!(see(&board(Some(t), None, vec![])), Sighting::Event, "{t}");
        }
        // His own board.
        let acts: Vec<BoardRow> = (1..=6)
            .map(|i| row(&format!("Act {i}"), &["1:53.5", "2:40.9"]))
            .collect();
        assert_eq!(
            see(&board(Some("Ninja Gaiden (NES)"), Some("Any%"), acts)),
            Sighting::Other
        );
        // A practice pane of one of the event's games: one game's stages.
        let stages: Vec<BoardRow> = ["1-1", "1-2", "1-3", "Fortress 1", "Fortress 2"]
            .iter()
            .map(|n| row(n, &["3:10", "9:50"]))
            .collect();
        assert_eq!(
            see(&board(Some("Kid Icarus"), Some("Any%"), stages)),
            Sighting::Other
        );
        // Crystalis, its rows read as fragments the matcher would forgive.
        let crystalis = vec![
            row("Water", &["2:06.0", "30:42.2"]),
            row("int", &["4:29.6", "35:11.8"]),
            row("ter", &["3:52.6", "39:04.4"]),
            row("oon", &["8:41.0", "47:21.9"]),
            row("Thunder", &["1:37.6", "48:59.5"]),
        ];
        assert_eq!(
            see(&board(
                Some("Crystalis"),
                Some("Any% No Wild Warp"),
                crystalis
            )),
            Sighting::Other
        );
        // Nothing read: nothing said.
        assert_eq!(see(&board(None, None, vec![])), Sighting::Silent);
        assert_eq!(
            see(&board(None, None, vec![row("", &["13:58", "13:58"])])),
            Sighting::Silent
        );
        // A title wrapped onto two lines over its own rows is one game.
        let seven: Vec<BoardRow> = (0..7).map(|_| row("", &["3:10", "9:50"])).collect();
        assert_eq!(
            see(&board(Some("me Kid"), Some("Icarus"), seven.clone())),
            Sighting::Other
        );
        // Rows without a header over them, their names unread: nothing said.
        assert_eq!(see(&board(None, None, seven.clone())), Sighting::Silent);
        // A header nothing can place over rows without names: what the
        // `big20-race` crops made of "Arcathlon #6" on 2026-11-16. It is
        // not something else, whatever it is.
        let three: Vec<BoardRow> = (0..3).map(|_| row("", &["30:27", "30:27"])).collect();
        for (t, s) in [
            ("In #6 ee", None),
            ("ee) Ve", Some("In #6 ae")),
            ("in AG ee", None),
            ("vite", None),
            ("rigs", Some("n #5")),
        ] {
            assert_eq!(
                see(&board(Some(t), s, three.clone())),
                Sighting::Silent,
                "{t}"
            );
        }
        // And what the same crops made of his practice after it: the game
        // on one line or the category on one, the rows unnamed.
        for (t, s) in [
            ("Quest It", Some("Any%o")),
            ("\u{201c}Garg oyle\u{2019}s Quest ll", None),
            ("we wee", Some("Monster Party")),
            ("R.C. Pro-Am", Some("One Loop (24 Tracks) ee")),
        ] {
            assert_eq!(
                see(&board(Some(t), s, seven.clone())),
                Sighting::Other,
                "{t}"
            );
        }
    }

    /// Taken up on two sightings running and let go on three passes running
    /// that read as something else; a pass that says nothing counts for
    /// neither, however long that goes on.
    #[test]
    fn an_untracked_board_is_taken_up_and_let_go_on_passes_agreeing() {
        let mut w = Untracked::default();
        assert_eq!(w.observe(Sighting::Event), None);
        assert_eq!(w.observe(Sighting::Other), None);
        assert_eq!(w.observe(Sighting::Event), None);
        assert!(!w.in_force());
        assert_eq!(w.observe(Sighting::Silent), None);
        assert_eq!(w.observe(Sighting::Event), Some(true));
        assert!(w.in_force());
        for s in [
            Sighting::Other,
            Sighting::Other,
            Sighting::Silent,
            Sighting::Event,
            Sighting::Other,
            Sighting::Other,
        ] {
            assert_eq!(w.observe(s), None);
            assert!(w.in_force());
        }
        assert_eq!(w.observe(Sighting::Silent), None);
        assert_eq!(w.observe(Sighting::Other), Some(false));
        assert!(!w.in_force());
        // Up again, then nothing but passes that say nothing: two hours of
        // them at a pass a minute is what 2026-11-16 had, and it holds.
        w.observe(Sighting::Event);
        assert_eq!(w.observe(Sighting::Event), Some(true));
        for _ in 0..500 {
            assert_eq!(w.observe(Sighting::Silent), None);
        }
        assert!(w.in_force());
        w.clear();
        assert!(!w.in_force());
        assert_eq!(w.observe(Sighting::Event), None);
    }

    /// The tracked game's own counter, and only near the number it last
    /// read: a few under for a misread digit, a few hundred over for the
    /// attempts between broadcasts; nothing for a game with no number yet,
    /// one still in the hundreds, or a reading that is not a number.
    #[test]
    fn the_tracked_games_counter_is_known_near_its_latest_number() {
        let with = |c: Option<&str>| Board {
            counter: c.map(str::to_string),
            ..Board::default()
        };
        let latest = Some(97_571);
        assert!(own_counter(&with(Some("97571")), latest));
        assert!(own_counter(&with(Some("97575")), latest));
        assert!(own_counter(&with(Some("97562")), latest));
        assert!(own_counter(&with(Some("98000")), latest));
        assert!(!own_counter(&with(Some("97560")), latest));
        assert!(!own_counter(&with(Some("98072")), latest));
        // An event board's own counter, and a digit lost off the tracked one.
        for c in ["4", "222", "9512", "9757"] {
            assert!(!own_counter(&with(Some(c)), latest), "{c}");
        }
        assert!(!own_counter(&with(None), latest));
        assert!(!own_counter(&with(Some("97 571")), latest));
        assert!(!own_counter(&with(Some("97571")), None));
        assert!(!own_counter(&with(Some("222")), Some(220)));
    }

    /// The counter turns a pass that said nothing into the tracked game's
    /// pane, and nothing else: an event board's header or rows still say
    /// event whatever counter is under them, and a pass that already reads
    /// as something else stays so.
    #[test]
    fn the_tracked_games_counter_speaks_only_where_the_pane_said_nothing() {
        let cfg = live();
        let at = day(12, 14);
        let latest = Some(97_571);
        let row = |cells: &[&str]| BoardRow {
            name: None,
            cells: cells.iter().map(|c| c.to_string()).collect(),
            y: 0,
        };
        let ng = Board {
            title: None,
            subtitle: None,
            counter: Some("97573".into()),
            rows: (0..6).map(|_| row(&["0:47.6", "0:47.6"])).collect(),
        };
        assert_eq!(sighting(&ng, &cfg, at), Sighting::Silent);
        assert_eq!(
            sighting_with_counter(&ng, &cfg, at, latest),
            Sighting::Other
        );
        assert_eq!(sighting_with_counter(&ng, &cfg, at, None), Sighting::Silent);
        let headed = Board {
            title: Some("Arcathlon".into()),
            ..ng.clone()
        };
        assert_eq!(sighting(&headed, &cfg, at), Sighting::Event);
        assert_eq!(
            sighting_with_counter(&headed, &cfg, at, latest),
            Sighting::Event
        );
        let named = Board {
            title: Some("NES) é".into()),
            subtitle: Some("Any%".into()),
            ..ng.clone()
        };
        assert_eq!(
            sighting_with_counter(&named, &cfg, at, latest),
            Sighting::Other
        );
    }

    /// 2026-12-14, from 18000 s (tests/fixtures/untracked/): Arcathlon #1's
    /// board is taken up on its last sightings, and the Ninja Gaiden pane
    /// after it reads nothing in its header on most passes. Without the
    /// counter the board stood until 21193 s, nine minutes into the run that
    /// started at about 20640 s; heard by the counter it goes on the pane's
    /// third pass, before that run and the three resets ahead of it.
    #[test]
    fn an_untracked_board_is_let_go_by_the_tracked_games_counter() {
        let cfg = live();
        let p = format!(
            "{}/tests/fixtures/untracked/2026-12-14-boards-2958712162-tail.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let log = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}"));
        let stood = |latest: Option<i64>| {
            let mut w = Untracked::default();
            let mut out: Vec<(i64, i64)> = Vec::new();
            for (t, at_ms, b) in log.lines().filter_map(logged_board) {
                match w.observe(sighting_with_counter(&b, &cfg, at_ms, latest)) {
                    Some(true) => out.push((t, i64::MAX)),
                    Some(false) => out.last_mut().expect("taken up first").1 = t,
                    None => {}
                }
            }
            out
        };
        let before = stood(None);
        assert_eq!(before.len(), 1, "{before:?}");
        assert!(before[0].0 < 18_300, "{before:?}");
        assert_eq!(before[0].1, 21_193, "{before:?}");
        // The highest number recorded for the game before that broadcast.
        let after = stood(Some(97_571));
        assert_eq!(after.len(), 1, "{after:?}");
        assert_eq!(after[0].0, before[0].0);
        assert!(after[0].1 < 20_640, "{after:?}");
    }

    /// One line of a board log (`boards-<vod>.jsonl`) as the board the pass
    /// read, with the pass's place in the video and its wall time.
    fn logged_board(line: &str) -> Option<(i64, i64, Board)> {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let text_of = |k: &str| v[k].as_str().map(str::to_string);
        let rows = v["rows"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|r| BoardRow {
                        name: r["name"].as_str().map(str::to_string),
                        cells: r["cells"]
                            .as_array()
                            .map(|c| {
                                c.iter()
                                    .filter_map(|x| x.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        y: 0,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let b = Board {
            title: text_of("title"),
            subtitle: text_of("subtitle"),
            counter: text_of("counter"),
            rows,
        };
        Some((
            v["t_ms"].as_i64().unwrap_or(0) / 1000,
            v["at_ms"].as_i64().unwrap_or(0),
            b,
        ))
    }

    /// The stretches of a board log, in seconds of video, over which an
    /// untracked event board stands (the last open-ended).
    fn stood_over(log: &str, cfg: &Config) -> Vec<(i64, i64)> {
        let mut w = Untracked::default();
        let mut out: Vec<(i64, i64)> = Vec::new();
        for (t, at_ms, b) in log.lines().filter_map(logged_board) {
            match w.observe(sighting(&b, cfg, at_ms)) {
                Some(true) => out.push((t, i64::MAX)),
                Some(false) => out.last_mut().expect("taken up first").1 = t,
                None => {}
            }
        }
        out
    }

    /// Two whole marathon broadcasts, pass by pass as the deployed build's
    /// pane read them under the live layouts (tests/fixtures/untracked/:
    /// the nightly self-audit's board logs of 2026-11-13 and 11-16, and
    /// every finish that build's state machine made of the timer). They are
    /// the two of November's eleven on which the board was let go in the
    /// middle: by twenty minutes of passes that said nothing on the 13th,
    /// by a garbled header over unnamed rows counting as another pane on
    /// the 16th, and three and eight finishes of the total clock filed in
    /// the stretches after.
    ///
    /// The board is taken up once, in the first seven minutes; every finish
    /// up to the last one of an hour or more (the marathon's total, which
    /// nothing he practises afterwards reaches) falls while it stands; and
    /// it has been let go before the first finish after that, which is his
    /// practice and has to be recorded.
    #[test]
    fn an_untracked_board_stands_for_the_whole_marathon() {
        let cfg = live();
        for (day, vod) in [("2026-11-13", "2927773950"), ("2026-11-16", "2930665710")] {
            let read = |kind: &str, ext: &str| {
                let p = format!(
                    "{}/tests/fixtures/untracked/{day}-{kind}-{vod}.{ext}",
                    env!("CARGO_MANIFEST_DIR")
                );
                std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
            };
            let stood = stood_over(&read("boards", "json"), &cfg);
            assert_eq!(stood.len(), 1, "{day}: taken up once, {stood:?}");
            let (up, gone) = stood[0];
            assert!(up < 420, "{day}: taken up at {up} s");
            let finishes: Vec<(i64, i64)> = read("finishes", "tsv")
                .lines()
                .filter_map(|l| {
                    let (t, ms) = l.split_once('\t')?;
                    Some((t.parse().ok()?, ms.parse().ok()?))
                })
                .collect();
            let last_total = finishes
                .iter()
                .filter(|(_, ms)| *ms >= 3_600_000)
                .map(|(t, _)| *t)
                .max()
                .expect("a marathon total");
            let (during, after): (Vec<_>, Vec<_>) =
                finishes.iter().partition(|(t, _)| *t <= last_total);
            assert!(during.len() >= 6 && !after.is_empty(), "{day}");
            for (t, ms) in during {
                assert!(
                    (up..gone).contains(&t),
                    "{day}: the finish at {t} s ({ms} ms) would be filed; the board stood {up}..{gone}"
                );
            }
            for (t, ms) in after {
                assert!(
                    t > gone,
                    "{day}: the practice finish at {t} s ({ms} ms) would be lost; the board stood {up}..{gone}"
                );
            }
        }
    }

    /// The measurement behind [`EVENT_ROWS`], the header rules and what
    /// lets an untracked board go, over real board logs
    /// (`boards-<vod>.jsonl`, the nightly self-audit's or a replay's), under
    /// `live.toml`:
    ///
    ///     NG_BOARD_LOGS=self-audit cargo test --release \
    ///       sightings_over_board_logs -- --ignored --nocapture
    ///
    /// One line a broadcast: its passes, how many were sightings of an event
    /// board (by the header, by the rows), how many read as something else
    /// or said nothing, how many times a board was taken up, and from its
    /// first sighting to its last how many passes it did NOT stand for
    /// (which should be the one before it was taken up). `NG_SIGHTING_TRACE`
    /// prints every pass.
    ///
    /// `NG_COUNTER_FLOORS=<file>` (`<vod> <number>` lines: the tracked
    /// game's highest attempt number recorded before that broadcast) adds a
    /// line for each broadcast it names: how many passes the tracked game's
    /// counter turned from saying nothing to something else
    /// (`sighting_with_counter`), how many of those fell while a board stood
    /// with a sighting of it still to come (which must be none), and where
    /// the board was let go without the counter and with it.
    #[test]
    #[ignore = "needs NG_BOARD_LOGS=<a directory of boards-<vod>.jsonl>"]
    fn sightings_over_board_logs() {
        let Ok(dir) = std::env::var("NG_BOARD_LOGS") else {
            return;
        };
        let cfg = live();
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("NG_BOARD_LOGS")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("boards-") && n.ends_with(".jsonl"))
            })
            .collect();
        files.sort();
        let trace = std::env::var("NG_SIGHTING_TRACE").is_ok();
        // `<vod> <latest>` lines: the tracked game's highest attempt number
        // recorded before that broadcast, which turns on the counter
        // (`sighting_with_counter`) for that broadcast's log.
        let floors: HashMap<String, i64> = std::env::var("NG_COUNTER_FLOORS")
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (v, n) = l.split_once(' ')?;
                Some((v.to_string(), n.trim().parse().ok()?))
            })
            .collect();
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            let vod = f
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("boards-"))
                .and_then(|n| n.strip_suffix(".jsonl"))
                .unwrap_or_default();
            let latest = floors.get(vod).copied();
            let mut heard = Untracked::default();
            // Passes the counter changed, and when each watcher let go.
            let (mut flips, mut gone_before, mut gone_after) = (Vec::new(), Vec::new(), Vec::new());
            // Per pass: heard by the counter, the board standing before it,
            // and a sighting.
            let mut heard_at: Vec<(bool, bool, bool)> = Vec::new();
            let (mut n, mut ev, mut headed, mut other, mut silent, mut ups) = (0, 0, 0, 0, 0, 0);
            // Per pass: was it a sighting, and did the board stand after it?
            let mut passes: Vec<(bool, bool)> = Vec::new();
            let mut w = Untracked::default();
            for (t, at_ms, b) in text.lines().filter_map(logged_board) {
                n += 1;
                let s = sighting(&b, &cfg, at_ms);
                match s {
                    Sighting::Event => {
                        ev += 1;
                        if [b.title.as_deref(), b.subtitle.as_deref()]
                            .into_iter()
                            .flatten()
                            .any(crate::roster::event_title)
                        {
                            headed += 1;
                        }
                    }
                    Sighting::Other => other += 1,
                    Sighting::Silent => silent += 1,
                }
                let stood = w.in_force();
                let o = w.observe(s);
                if o == Some(true) {
                    ups += 1;
                }
                if o == Some(false) {
                    gone_before.push(t);
                }
                let sc = sighting_with_counter(&b, &cfg, at_ms, latest);
                if sc != s {
                    flips.push(t);
                }
                if heard.observe(sc) == Some(false) {
                    gone_after.push(t);
                }
                heard_at.push((sc != s, stood, s == Sighting::Event));
                if trace {
                    println!(
                        "PASS {t} {s:?} {} heard {sc:?} {} counter {:?} title {:?} / {:?}, {} rows: {}",
                        if w.in_force() { "up" } else { "--" },
                        if heard.in_force() { "up" } else { "--" },
                        b.counter,
                        b.title,
                        b.subtitle,
                        b.rows.len(),
                        b.rows
                            .iter()
                            .map(|r| r.name.as_deref().unwrap_or("~"))
                            .collect::<Vec<_>>()
                            .join(" | ")
                    );
                }
                passes.push((s == Sighting::Event, w.in_force()));
            }
            let first = passes.iter().position(|p| p.0);
            let last = passes.iter().rposition(|p| p.0);
            let (span, bare) = match (first, last) {
                (Some(a), Some(z)) => (z - a + 1, passes[a..=z].iter().filter(|p| !p.1).count()),
                _ => (0, 0),
            };
            println!(
                "{}: {n} passes, {ev} event ({headed} by the header), {other} other, {silent} silent; taken up {ups}x, and of the {span} passes from the first sighting to the last it did not stand for {bare}",
                f.file_name().and_then(|n| n.to_str()).unwrap_or_default()
            );
            if let Some(latest) = latest {
                // A pass heard by the counter while the board stood, with a
                // sighting after it before the board went: the counter heard
                // on the event board itself.
                let inside = (0..heard_at.len())
                    .filter(|&i| heard_at[i].0 && heard_at[i].1)
                    .filter(|&i| heard_at[i + 1..].iter().take_while(|p| p.1).any(|p| p.2))
                    .count();
                println!(
                    "  counter {latest}: {} pass(es) heard by it, {inside} while the board stood with a sighting still to come; let go at {gone_before:?} -> {gone_after:?}",
                    flips.len()
                );
            }
        }
    }
}
