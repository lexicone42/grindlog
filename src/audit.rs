//! Does what the tracker recorded off a marathon broadcast agree with what
//! the broadcast's own board says he played?
//!
//! # The board is its own answer key
//!
//! A marathon board prints two kinds of time in the same column and they look
//! identical in a single frame: a game he has finished shows his RESULT, and
//! one he has not reached yet shows the COMPARISON — the time to beat. Over a
//! whole broadcast they are not identical at all, because the row he plays
//! changes exactly once, from the one to the other, and no other row changes
//! at all.
//!
//! So a board log answers "which games did he play, and in what time" by
//! itself. It needs no timer (the marathon total is a reading like any
//! other, and on one captured broadcast it was wrong by hours), no title (the
//! least reliable text on the pane), and no answer key read off the video by
//! hand. That is what makes it a check the project can keep: every broadcast
//! ever replayed is a test case, at no cost beyond the disk the logs sit on.
//!
//! Two refinements make the change test hold up against OCR:
//!
//! - **A value counts only once the row has settled on it** — two readings at
//!   least [`AGREE_SPREAD_MS`] apart, the same standard the tracker holds a
//!   cumulative to. Static text misread once is misread the same way again
//!   ten seconds later off nearly the same pixels, so agreement has to be
//!   spread out to mean anything.
//! - **A row that never changed was still played, if no other broadcast of
//!   the same event shows that game at that value.** A comparison time is the
//!   same number every cycle of an event; a result is not. This is what
//!   recovers a randomized board's first game, whose row appears out of
//!   nothing with the result already in it and so never changes.
//!
//! # Roster-scoped
//!
//! The key names GAMES, not row numbers: the roster the board's names fit
//! ([`crate::roster`]) says which ten games are on it, and every row is
//! assigned one of them, one-to-one. That is what lets the report say "he
//! played Zelda II and the tracker filed it under Zelda" rather than "row 10
//! was recorded", and it is what makes two rows of one broadcast recorded
//! under a single name visible as the defect it is.
//!
//! # What this does and does not prove
//!
//! It scores the tracker's PLUMBING against the board: which rows were
//! played, which were recorded, at what time, and under which of the event's
//! games. It cannot score the roster module itself, because the key folds
//! names onto games with the same [`Rosters`] the tracker uses — a roster
//! that named the wrong game would name it wrong for both. `src/roster.rs`'s
//! own tests are what hold that end.
//!
//! It is also OCR the whole way down, exactly like the thing it is checking.
//! Where it and a key read off the video by hand disagree, look at the pixels
//! before believing either: on VOD 2827296024 the two disagree over Astyanax,
//! and the hand-read one is the right one.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result};

use crate::board::{game_matches, Board, BoardRow};
use crate::config::{Config, GameMode};
use crate::marathon::{
    clean_name, replay, replay_disrupted, row_cumulative_ms, row_segment_ms, Completion,
    DisruptKind, Disruption, Pass, AGREE, AGREE_SPREAD_MS, LAST_PASS_SLACK_MS,
};
use crate::roster::Rosters;
use crate::timeparse::format_ms_seconds;

/// How near a recorded cumulative must be to a row's own last word to be that
/// row's completion. The board prints whole seconds and one pass in a few
/// damages a digit, so a couple of seconds of slack — far inside the five
/// that separated one measured comparison time from its result.
const NEAR_MS: i64 = 2000;

/// A marathon's board runs to hours. His Ninja Gaiden board comes back with
/// ten rows too, when the pane's footer and a blank line join its six acts,
/// and on the broadcasts where the marathon pane thins to the row being
/// played it returns MORE ten-row passes than the marathon does. Its column
/// tops out at twelve minutes, which is what tells them apart without asking
/// the code under test.
const MARATHON_COLUMN_MS: i64 = 20 * 60_000;

/// Passes whose names identify an event before the key is read off those
/// passes alone (`read_board`): ten minutes of the board at the least.
const NAMED_PASSES: usize = 10;

/// How much of two boards' games must agree before they are taken to be two
/// runnings of the same event, in tenths. Only used where neither board fits
/// a roster; a numbered event says which it is itself.
const SAME_BOARD_TENTHS: usize = 6;

// ---- the derived key ----------------------------------------------------

/// One row of a board, as the key reads it over the whole broadcast.
#[derive(Debug, Clone)]
pub struct KeyRow {
    /// Position on the board, from 0.
    pub slot: usize,
    /// The name the row carried all day, as read.
    pub read: Option<String>,
    /// The event's game that name was assigned, where the board fits a
    /// roster. `None` where nothing fits, and then the row is known only by
    /// what was read off it.
    pub game: Option<String>,
    /// The first value the row settled on, and the last.
    pub first: Option<i64>,
    pub last: Option<i64>,
    /// The last value differs from the first, or the row never changed and
    /// no other running of this event shows the game at that value.
    pub played: bool,
}

impl KeyRow {
    /// What a run off this row should be filed under.
    fn expected(&self) -> Option<&str> {
        self.game.as_deref().or(self.read.as_deref())
    }

    fn label(&self) -> &str {
        self.expected().unwrap_or("?")
    }

    /// The row was never read well enough to say anything either way.
    fn unsettled(&self) -> bool {
        self.last.is_none()
    }
}

/// One broadcast: the board's own word, and the tracker's.
#[derive(Debug)]
pub struct Broadcast {
    pub vod: String,
    /// The roster the board's names fit, by name ("#4"), where one does.
    pub event: Option<String>,
    pub rows: Vec<KeyRow>,
    pub recorded: Vec<Completion>,
    /// The replay's own description of the board at the end.
    pub summary: String,
}

/// What a run over a whole capture directory adds up to.
#[derive(Debug, Default)]
pub struct Totals {
    pub broadcasts: usize,
    /// Rows the board says were played.
    pub played: usize,
    /// Completions the tracker recorded.
    pub recorded: usize,
    /// Of those, the ones a roster named.
    pub canonical: usize,
    /// And the ones no roster name fit, filed under the reading.
    pub unmatched: usize,
    /// Played rows the tracker recorded.
    pub found: usize,
    /// Played rows it did not.
    pub missing: usize,
    /// Completions no played row accounts for.
    pub extra: usize,
    /// Completions recorded under a name that is not the key's for that row.
    pub misfiled: usize,
    /// Two completions of one broadcast under one name, which an identified
    /// event of ten distinct games can never have.
    pub duplicated: usize,
    /// Rows that never settled on a value and so say nothing either way.
    pub unsettled: usize,
    /// Of those, the ones a roster names and nothing was recorded on: a game
    /// of the event whose time the board never showed legibly (the pane's
    /// crop clipping the last row), which `found/played` cannot count.
    pub unread: usize,
    /// Every name a run was filed under, over the whole capture.
    pub names: BTreeSet<String>,
}

/// Read every broadcast under `dir`, score it, print the report, and return
/// the totals.
pub fn run(cfg: &Config, dir: &Path) -> Result<Totals> {
    let rosters = rosters_of(cfg);
    let vods = captured_vods(dir)?;
    let mut all: Vec<Broadcast> = Vec::new();
    for vod in &vods {
        let passes = passes_from_logs(dir, vod)?;
        let (recorded, summary) = replay(cfg, &passes, None);
        let (event, rows) = read_board(&passes, &rosters);
        all.push(Broadcast {
            vod: vod.clone(),
            event,
            rows,
            recorded,
            summary,
        });
    }
    mark_played(&mut all);
    let mut totals = Totals {
        broadcasts: all.len(),
        ..Totals::default()
    };
    for b in &all {
        score(b, &mut totals);
    }
    println!(
        "\nTOTAL over {} broadcasts: {} of {} played rows recorded, {} recorded the board \
         does not account for, {} filed under the wrong game, {} name(s) used twice in one \
         broadcast, {} row(s) never settled, {} of them a roster game with \
         nothing recorded",
        totals.broadcasts,
        totals.found,
        totals.played,
        totals.extra,
        totals.misfiled,
        totals.duplicated,
        totals.unsettled,
        totals.unread,
    );
    println!(
        "TOTAL completions recorded: {} ({} canonical, {} unmatched) under {} distinct names",
        totals.recorded,
        totals.canonical,
        totals.unmatched,
        totals.names.len(),
    );
    Ok(totals)
}

/// The rosters the configuration's board entry points at. A configuration
/// with none canonicalises nothing, and then the key knows rows by position
/// and by what was read off them, which is still a key.
fn rosters_of(cfg: &Config) -> Rosters {
    cfg.games
        .iter()
        .find(|g| g.mode == GameMode::Board)
        .map(|g| (*g.rosters).clone())
        .unwrap_or_default()
}

/// What `audit --disrupt` sweeps: one kind of disruption, how long the
/// broadcast is unseen, every `step`-th pass, optionally one day or one pass.
pub struct DisruptSpec {
    pub kind: DisruptKind,
    pub gap_ms: i64,
    pub step: usize,
    pub only_vod: Option<String>,
    pub at_pass: Option<usize>,
}

/// A disruption at every pass of every captured day, each replay compared
/// slot by slot with the same day replayed undisturbed. The reference is the
/// undisturbed replay, not the truth: what this measures is what the
/// disruption costs. One line per pass that costs anything:
///
///   DISRUPT <day> pass=<n> t=<s> total=<s> LOST 39:14180/807 WRONG ...
///
/// LOST a row the undisturbed replay files and this one does not; WRONG a
/// row filed more than 1.5 s off it; DUP a row filed twice; EXTRA a row the
/// undisturbed replay does not file. "(close)" marks a row filed by the
/// close at the disruption. Then one line per day:
///
///   DAY <day> kind=offline gap=120 points=263 bad=44 lost=41 wrong=3 dup=0 extra=2
///
/// With `at_pass`, the rows each replay files are printed as well.
pub fn disrupt(cfg: &Config, dir: &Path, spec: &DisruptSpec) -> Result<()> {
    for vod in captured_vods(dir)? {
        if spec.only_vod.as_deref().is_some_and(|o| o != vod) {
            continue;
        }
        let passes = passes_from_logs(dir, &vod)?;
        if passes.is_empty() {
            continue;
        }
        let base = replay_disrupted(cfg, &passes, None);
        // Every row the undisturbed replay filed, by slot: a broadcast with
        // two runs of the event (2026-10-06) fills each slot twice.
        let mut want: std::collections::BTreeMap<usize, Vec<(i64, i64)>> = Default::default();
        for c in &base.out {
            want.entry(c.slot)
                .or_default()
                .push((c.cumulative_ms, c.segment_ms));
        }
        let points: Vec<usize> = match spec.at_pass {
            Some(n) => vec![n],
            None => (1..passes.len()).step_by(spec.step.max(1)).collect(),
        };
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let chunk = points.len().div_ceil(threads).max(1);
        let mut lines: Vec<(usize, Vec<String>, [usize; 4])> = std::thread::scope(|s| {
            let handles: Vec<_> = points
                .chunks(chunk)
                .map(|ks| {
                    let (passes, want) = (&passes, &want);
                    s.spawn(move || {
                        ks.iter()
                            .map(|&k| {
                                let got = replay_disrupted(
                                    cfg,
                                    passes,
                                    Some(Disruption {
                                        at_pass: k,
                                        gap_ms: spec.gap_ms,
                                        kind: spec.kind,
                                    }),
                                );
                                let (notes, counts) = compare(want, &got);
                                (k, notes, counts, got)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().expect("a disrupted replay panicked"))
                .map(|(k, notes, counts, got)| {
                    if spec.at_pass.is_some() {
                        for (i, c) in got.out.iter().enumerate() {
                            println!(
                                "FILED {vod} pass={k} {}:{}/{}{}{}",
                                c.slot + 1,
                                c.cumulative_ms / 1000,
                                c.segment_ms / 1000,
                                if got.at_disruption.contains(&i) {
                                    " (close)"
                                } else {
                                    ""
                                },
                                if c.backfilled { " (backfilled)" } else { "" },
                            );
                        }
                        println!("SUMMARY {vod} pass={k} {}", got.summary);
                    }
                    (k, notes, counts)
                })
                .collect()
        });
        lines.sort_by_key(|l| l.0);
        let t0 = passes[0].at_ms;
        let mut bad = 0;
        let mut sum = [0usize; 4];
        for (k, notes, counts) in &lines {
            if notes.is_empty() {
                continue;
            }
            bad += 1;
            for j in 0..4 {
                sum[j] += counts[j];
            }
            println!(
                "DISRUPT {vod} pass={k} t={} total={} {}",
                (passes[*k].at_ms - t0) / 1000,
                passes[*k].total_ms.map_or(-1, |t| t / 1000),
                notes.join(" ")
            );
        }
        println!(
            "DAY {vod} kind={} gap={} points={} bad={bad} lost={} wrong={} dup={} extra={}",
            format!("{:?}", spec.kind).to_lowercase(),
            spec.gap_ms / 1000,
            lines.len(),
            sum[0],
            sum[1],
            sum[2],
            sum[3]
        );
    }
    Ok(())
}

/// A disrupted replay against the undisturbed one: the notes, and counts of
/// lost, wrong, duplicated and extra rows. A slot can be wanted more than
/// once, once per run of the event the broadcast holds.
fn compare(
    want: &std::collections::BTreeMap<usize, Vec<(i64, i64)>>,
    got: &crate::marathon::Replayed,
) -> (Vec<String>, [usize; 4]) {
    const OFF_MS: i64 = 1_500;
    let mut seen: std::collections::BTreeMap<usize, Vec<(i64, i64, bool)>> = Default::default();
    for (i, c) in got.out.iter().enumerate() {
        seen.entry(c.slot).or_default().push((
            c.cumulative_ms,
            c.segment_ms,
            got.at_disruption.contains(&i),
        ));
    }
    let tag = |closed: bool| if closed { " (close)" } else { "" };
    let mut notes = Vec::new();
    let mut counts = [0usize; 4];
    for (slot, wants) in want {
        let v = seen.get(slot).map(Vec::as_slice).unwrap_or(&[]);
        if v.is_empty() {
            for (cum, seg) in wants {
                counts[0] += 1;
                notes.push(format!("LOST {}:{}/{}", slot + 1, cum / 1000, seg / 1000));
            }
            continue;
        }
        if let [(cum, seg)] = wants.as_slice() {
            // One row wanted in the slot: every row filed there is held to it.
            for (c, s, closed) in v {
                if (c - cum).abs() > OFF_MS || (s - seg).abs() > OFF_MS {
                    counts[1] += 1;
                    notes.push(format!(
                        "WRONG {}:{}/{} want {}/{}{}",
                        slot + 1,
                        c / 1000,
                        s / 1000,
                        cum / 1000,
                        seg / 1000,
                        tag(*closed)
                    ));
                }
            }
            if v.len() > 1 {
                counts[2] += 1;
                notes.push(format!(
                    "DUP {}:{}",
                    slot + 1,
                    v.iter()
                        .map(|x| format!("{}{}", x.0 / 1000, tag(x.2)))
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            continue;
        }
        // Several: a broadcast with more than one run of the event fills a
        // slot once per run. Each row wanted takes the row filed there that
        // matches it; what is left over is wrong against what is left
        // wanted, then lost, or a duplicate.
        let mut used = vec![false; v.len()];
        let mut left: Vec<(i64, i64)> = Vec::new();
        for (cum, seg) in wants {
            match v.iter().enumerate().position(|(j, (c, s, _))| {
                !used[j] && (c - cum).abs() <= OFF_MS && (s - seg).abs() <= OFF_MS
            }) {
                Some(j) => used[j] = true,
                None => left.push((*cum, *seg)),
            }
        }
        let mut spare = v.iter().zip(&used).filter(|(_, u)| !**u).map(|(x, _)| x);
        for (cum, seg) in left {
            match spare.next() {
                Some((c, s, closed)) => {
                    counts[1] += 1;
                    notes.push(format!(
                        "WRONG {}:{}/{} want {}/{}{}",
                        slot + 1,
                        c / 1000,
                        s / 1000,
                        cum / 1000,
                        seg / 1000,
                        tag(*closed)
                    ));
                }
                None => {
                    counts[0] += 1;
                    notes.push(format!("LOST {}:{}/{}", slot + 1, cum / 1000, seg / 1000));
                }
            }
        }
        let dup: Vec<_> = spare.collect();
        if !dup.is_empty() {
            counts[2] += 1;
            notes.push(format!(
                "DUP {}:{}",
                slot + 1,
                dup.iter()
                    .map(|x| format!("{}{}", x.0 / 1000, tag(x.2)))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
    }
    for (slot, v) in &seen {
        if !want.contains_key(slot) {
            for (c, s, closed) in v {
                counts[3] += 1;
                notes.push(format!(
                    "EXTRA {}:{}/{}{}",
                    slot + 1,
                    c / 1000,
                    s / 1000,
                    tag(*closed)
                ));
            }
        }
    }
    (notes, counts)
}

/// One captured day as a tracker fixture (tests/fixtures/race/): every pass
/// as the tracker is handed it — the time into the broadcast, the total as
/// `passes_from_logs` settles it, the title and the rows as read — with an
/// empty answer key for the caller to fill from the runs it verified.
pub fn dump_fixture(dir: &Path, vod: &str, out: &Path) -> Result<()> {
    let passes = passes_from_logs(dir, vod)?;
    let t0 = passes.first().map_or(0, |p| p.at_ms);
    let passes: Vec<serde_json::Value> = passes
        .iter()
        .map(|p| {
            serde_json::json!({
                "t_ms": p.at_ms - t0,
                "total_ms": p.total_ms,
                "title": p.board.title,
                "rows": p.board.rows.iter().map(|r| serde_json::json!({
                    "name": r.name,
                    "cells": r.cells,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let mut text = String::from("{\"name\": ");
    text.push_str(&serde_json::to_string(vod)?);
    text.push_str(", \"expect\": [], \"passes\": [\n");
    for (i, p) in passes.iter().enumerate() {
        text.push_str(&serde_json::to_string(p)?);
        text.push_str(if i + 1 < passes.len() { ",\n" } else { "\n" });
    }
    text.push_str("]}\n");
    std::fs::write(out, text).with_context(|| format!("writing {}", out.display()))?;
    println!("{}: {} passes", out.display(), passes.len());
    Ok(())
}

/// Every broadcast the capture directory holds, oldest first.
fn captured_vods(dir: &Path) -> Result<Vec<String>> {
    let mut vods: Vec<String> = std::fs::read_dir(dir)
        .with_context(|| format!("reading capture directory {}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.strip_prefix("boards-")
                .and_then(|r| r.strip_suffix(".jsonl"))
                .map(str::to_string)
        })
        .collect();
    vods.sort();
    Ok(vods)
}

/// One line of `boards-<vod>.jsonl`: the board as the reader returned it on
/// one pane pass.
#[derive(serde::Deserialize)]
struct LoggedBoard {
    t_ms: i64,
    title: Option<String>,
    rows: Vec<LoggedRow>,
}

#[derive(serde::Deserialize)]
struct LoggedRow {
    name: Option<String>,
    cells: Vec<String>,
}

/// One line of `obs-<vod>.jsonl`, of the two fields that matter here: the
/// timer as the reader parsed it on one frame.
#[derive(serde::Deserialize)]
struct LoggedObs {
    t_ms: i64,
    parsed_ms: Option<i64>,
}

/// Every pane pass of one broadcast, with the marathon total the run loop
/// would have handed it: the last timer reading of the previous 30 s that the
/// clock could have made, which is what `app::run` feeds through
/// [`crate::sanity::Monotone`] and `app::marathon_total` returns.
///
/// `scripts/replay-arcathlon.sh` leaves both logs per broadcast. Without the
/// observation log the totals are all `None`, which is a harder test than the
/// bot faces and not a wrong one: the board's own arithmetic then has to
/// carry every completion.
pub fn passes_from_logs(dir: &Path, vod: &str) -> Result<Vec<Pass>> {
    let boards = std::fs::read_to_string(dir.join(format!("boards-{vod}.jsonl")))
        .with_context(|| format!("reading boards-{vod}.jsonl"))?;
    let obs = std::fs::read_to_string(dir.join(format!("obs-{vod}.jsonl"))).unwrap_or_default();
    let mut clock = crate::sanity::Monotone::new();
    // With each reading, where the clock that made it began: what the run
    // loop tells the tracker before every pass (`Marathon::watched_from`).
    let reads: Vec<(i64, i64, Option<i64>)> = obs
        .lines()
        .filter_map(|l| serde_json::from_str::<LoggedObs>(l).ok())
        .filter_map(|o| o.parsed_ms.map(|v| (o.t_ms, v)))
        .filter_map(|(t, v)| clock.push(t, v).map(|v| (t, v, clock.since())))
        .collect();
    let mut next = 0usize;
    let mut last: Option<(i64, i64)> = None;
    let mut since: Option<i64> = None;
    let mut out = Vec::new();
    for line in boards.lines() {
        let Ok(b) = serde_json::from_str::<LoggedBoard>(line) else {
            continue;
        };
        while next < reads.len() && reads[next].0 <= b.t_ms {
            last = Some((reads[next].1, reads[next].0));
            since = reads[next].2;
            next += 1;
        }
        out.push(Pass {
            at_ms: b.t_ms,
            total_ms: last
                .filter(|(_, seen)| b.t_ms - seen <= 30_000)
                .map(|(v, _)| v),
            watched_from_ms: since,
            board: Board {
                title: b.title,
                subtitle: None,
                counter: None,
                rows: b
                    .rows
                    .iter()
                    .map(|r| BoardRow {
                        name: r.name.clone(),
                        cells: r.cells.clone(),
                        y: 0,
                    })
                    .collect(),
            },
        });
    }
    Ok(out)
}

/// The board's own word about a broadcast: which event it is, and for each
/// row the name it carried, the game that is, and the first and last value it
/// settled on.
///
/// Deliberately not the tracker's own machinery: it reads the whole broadcast
/// at once and takes the last word, which nothing running live can do.
pub fn read_board(passes: &[Pass], rosters: &Rosters) -> (Option<String>, Vec<KeyRow>) {
    // Only the passes that returned this marathon's whole board are read, so
    // a short pass cannot shift a row onto its neighbour.
    let mine: Vec<&Pass> = passes
        .iter()
        .filter(|p| {
            p.board
                .rows
                .iter()
                .filter_map(row_cumulative_ms)
                .max()
                .is_some_and(|m| m > MARATHON_COLUMN_MS)
        })
        .collect();
    // And, where the names on a pass say which event's board it is, only the
    // passes that do. A practice pane after the marathon has a column too:
    // on 2927773950 an hour of nine-row passes, their totals past twenty
    // minutes, outnumbered the marathon's ten-row passes once the board was
    // taken up on its first row (the thirty quick passes after a take-up
    // then fall on a board of one row), and the key was read off a board of
    // nine rows that ended at 16:10, 16:44, 18:04 — nine recorded games "the
    // board does not account for". Its rows are stages, not games, and fit
    // no roster. A randomized draw fits none either, and is read as before.
    let named: Vec<&Pass> = mine
        .iter()
        .copied()
        .filter(|p| {
            let legible: Vec<String> = p
                .board
                .rows
                .iter()
                .filter_map(|r| r.name.as_deref().and_then(clean_name))
                .collect();
            let legible: Vec<&str> = legible.iter().map(String::as_str).collect();
            rosters.identify(&legible).is_some()
        })
        .collect();
    let mine = if named.len() >= NAMED_PASSES {
        named
    } else {
        mine
    };
    let mut widths: HashMap<usize, usize> = HashMap::new();
    for p in mine.iter().filter(|p| p.board.rows.len() >= 6) {
        *widths.entry(p.board.rows.len()).or_insert(0) += 1;
    }
    let Some((&width, _)) = widths.iter().max_by_key(|(w, n)| (**n, **w)) else {
        return (None, Vec::new());
    };
    let all: Vec<&Pass> = mine
        .into_iter()
        .filter(|p| p.board.rows.len() == width)
        .collect();
    let consensus = |rows: &[&Pass], i: usize| -> Option<String> {
        let mut names: HashMap<String, usize> = HashMap::new();
        for p in rows {
            if let Some(n) = p.board.rows[i].name.as_deref().and_then(clean_name) {
                *names.entry(n).or_insert(0) += 1;
            }
        }
        names
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(n, _)| n)
    };
    let carried: Vec<Option<String>> = (0..width).map(|i| consensus(&all, i)).collect();
    // And a pass counts only where a name on it is the name that row has been
    // carrying all day, so a shifted read is not laid over the board.
    let full: Vec<&Pass> = all
        .into_iter()
        .filter(|p| {
            p.board.rows.iter().enumerate().any(|(i, r)| {
                let (Some(read), Some(known)) =
                    (r.name.as_deref().and_then(clean_name), &carried[i])
                else {
                    return false;
                };
                game_matches(&read, known)
            })
        })
        .collect();
    let names: Vec<Option<String>> = (0..width).map(|i| consensus(&full, i)).collect();
    // Which event this is, and then which of its ten games each row holds —
    // the whole board at once, because no two rows of one event may be the
    // same game.
    let read: Vec<Option<&str>> = names.iter().map(Option::as_deref).collect();
    let legible: Vec<&str> = read.iter().flatten().copied().collect();
    let event = rosters.identify(&legible);
    let games: Vec<Option<String>> = rosters
        .assign(event, &read)
        .into_iter()
        .map(|g| g.map(str::to_string))
        .collect();
    // What each row settled on, in the order it settled, with the pass that
    // read it.
    let mut settled: Vec<Vec<(usize, i64)>> = (0..width)
        .map(|i| {
            let seen: Vec<(usize, i64, i64)> = full
                .iter()
                .enumerate()
                .filter_map(|(k, p)| row_cumulative_ms(&p.board.rows[i]).map(|c| (k, p.at_ms, c)))
                .collect();
            let mut spread: HashMap<i64, (i64, i64, usize)> = HashMap::new();
            for (_, t, c) in &seen {
                let e = spread.entry(*c).or_insert((*t, *t, 0));
                e.1 = *t;
                e.2 += 1;
            }
            seen.iter()
                .map(|(k, _, c)| (*k, *c))
                .filter(|(_, c)| {
                    spread[c].2 >= AGREE as usize && spread[c].1 - spread[c].0 >= AGREE_SPREAD_MS
                })
                .collect()
        })
        .collect();
    // The board put back to its comparisons when the run was over: what the
    // rows show from there on is the board before anything happened to it,
    // not what they came to rest on.
    let mut full = full;
    if let Some(k) = reset_at(&full, &settled) {
        full.truncate(k);
        for row in &mut settled {
            row.retain(|(at, _)| *at < k);
        }
    }
    let settled: Vec<Vec<i64>> = settled
        .into_iter()
        .map(|row| row.into_iter().map(|(_, c)| c).collect())
        .collect();
    // The column is cumulative, so what a row settled on has to be at least
    // what the row above settled on. That is what throws out a misreading
    // that settled: 51:15 read "1:15" on enough passes of one real board to
    // look settled, and it lands under the row above it.
    let (mut floor_first, mut floor_last) = (0, 0);
    let mut above: Option<i64> = None;
    let rows = (0..width)
        .map(|i| {
            let first = settled[i].iter().find(|&&v| v >= floor_first).copied();
            let over: Vec<i64> = settled[i]
                .iter()
                .copied()
                .filter(|v| *v >= floor_last)
                .collect();
            // A finish on the board's last pass has no second reading to
            // settle with, and is the row's last word all the same where
            // the board's own arithmetic says so.
            let last = full
                .last()
                .and_then(|p| last_pass_finish(&p.board.rows[i], above))
                .filter(|c| i > 0 && *c >= floor_last)
                .or_else(|| came_to_rest(&over));
            floor_first = first.unwrap_or(floor_first);
            floor_last = last.unwrap_or(floor_last);
            above = last;
            KeyRow {
                slot: i,
                read: names[i].clone(),
                game: games.get(i).cloned().flatten(),
                first,
                last,
                // Settled by the caller, which needs every broadcast.
                played: false,
            }
        })
        .collect();
    (event.map(|i| rosters.event_name(i).to_string()), rows)
}

/// How many rows must go back to what they first showed, on one pass, for
/// the pass to be the board reset rather than rows misread.
const RESET_ROWS: usize = 2;

/// The pass on which the board was put back to its comparisons, where the
/// log holds one and nothing was run after it.
///
/// A row keeps its result once it has one, and the key leans on that twice:
/// the last settled reading is what a row came to rest on, and a row that
/// goes back to an earlier value was misread (`came_to_rest`). Both fail at
/// the one moment LiveSplit itself takes the results away. When the run is
/// over he resets the splits, and every row shows its comparison again; a
/// replay that reads one pass of that board (or an hour of it) has each
/// played row "go back" to its first value. For the games finished early
/// the result still outvotes the comparison and nothing shows. For the last
/// ones it does not: on 2946322488 Robowarrior read its comparison on 247
/// passes and its result on 59, Rygar 286 and 27, the reset board was read
/// once, and the key called both "not played" —
/// two right rows "the board does not account for", and an import refused.
///
/// So: the first pass on which at least [`RESET_ROWS`] rows that had left
/// their first value read exactly that value again, and not one such row
/// still reads what it had come to. A misreading does that to one row at a
/// time. And only where no row settles afterwards on a value it had not
/// shown before, which is what a second run of the event would do; that
/// broadcast is read as it always was.
fn reset_at(full: &[&Pass], settled: &[Vec<(usize, i64)>]) -> Option<usize> {
    let firsts: Vec<Option<i64>> = {
        let mut floor = 0;
        settled
            .iter()
            .map(|row| {
                let first = row.iter().map(|(_, v)| *v).find(|v| *v >= floor);
                floor = first.unwrap_or(floor);
                first
            })
            .collect()
    };
    let mut next = vec![0usize; settled.len()];
    let mut current: Vec<Option<i64>> = vec![None; settled.len()];
    for (k, p) in full.iter().enumerate() {
        let (mut back, mut still) = (0, 0);
        for i in 0..settled.len() {
            while next[i] < settled[i].len() && settled[i][next[i]].0 < k {
                current[i] = Some(settled[i][next[i]].1);
                next[i] += 1;
            }
            let (Some(now), Some(first)) = (current[i], firsts[i]) else {
                continue;
            };
            if now == first {
                continue;
            }
            match row_cumulative_ms(&p.board.rows[i]) {
                Some(c) if c == first => back += 1,
                Some(c) if c == now => still += 1,
                _ => {}
            }
        }
        if back < RESET_ROWS || still > 0 {
            continue;
        }
        let nothing_new = settled.iter().all(|row| {
            row.iter()
                .filter(|(at, _)| *at >= k)
                .all(|(_, v)| row.iter().any(|(at, w)| *at < k && w == v))
        });
        // A pass that fails this is passed over, not the end of the search:
        // on 2960511150 two rows that had each settled on a misreading
        // ("1:51:38", "4:15:38") read right together seven minutes in,
        // before a game was finished. That looked like two rows going back,
        // everything he then played was "new", and the search stopped there,
        // four hours short of the reset it was written for.
        if nothing_new {
            return Some(k);
        }
    }
    None
}

/// What a row finished at on the board's last pass, where it did: the
/// cumulative it shows there, when its segment beside it is the difference
/// from what the row above came to rest on, to the second.
///
/// A value counts for the key once two passes a good minute apart agree on
/// it, and a game finished on the last pass the board was read has only the
/// one: on 2925072423 the scene changed within the minute of TMNT's finish
/// (24:45 / 4:30:23 under Rygar's 4:05:37), on 2946322488 the splits were
/// reset within it (22:48 / 4:30:42 under 4:07:54). One reading is a digit
/// slip as easily as a time, so it is taken only with the board's own
/// equation behind it: both columns would have to be damaged in ways that
/// cancel. The tracker files such a row on the same evidence and the total
/// (`Marathon::last_pass_finish`).
fn last_pass_finish(row: &BoardRow, above: Option<i64>) -> Option<i64> {
    let (above, cum, seg) = (above?, row_cumulative_ms(row)?, row_segment_ms(row)?);
    (cum > above && (cum - above - seg).abs() <= LAST_PASS_SLACK_MS).then_some(cum)
}

/// What a row came to rest on, from its settled readings in order. The last
/// of them, unless the row went back to another value after first showing
/// it: a finished row keeps its time, so two values that alternate are one
/// time and a misreading of it, and the one read more often since is the
/// time. Hebereke's 2:36:09 on 2926878392 came back "2:38:09" on 22 passes
/// of 116, all afternoon; whether the last pass of the broadcast was one of
/// them is a coin with a fifth of its weight on the wrong side, and on one
/// replay it was — a recorded game "the board does not account for".
fn came_to_rest(settled: &[i64]) -> Option<i64> {
    let last = *settled.last()?;
    let since = settled.iter().position(|v| *v == last)?;
    let mut counts: HashMap<i64, usize> = HashMap::new();
    for v in &settled[since..] {
        *counts.entry(*v).or_insert(0) += 1;
    }
    // Counted from the last value's first reading, which is its own: a tie
    // is the other value's.
    counts
        .into_iter()
        .max_by_key(|(v, n)| (*n, *v != last, *v))
        .map(|(v, _)| v)
}

/// A row that never changed was played unless another running of the same
/// event shows the same game standing at the same value — which is what a
/// comparison time does and a result does not.
fn mark_played(all: &mut [Broadcast]) {
    for v in 0..all.len() {
        for i in 0..all[v].rows.len() {
            let Some(last) = all[v].rows[i].last else {
                continue;
            };
            let changed = all[v].rows[i].first != Some(last);
            all[v].rows[i].played = changed || !shown_elsewhere(all, v, i, last);
        }
    }
}

/// Was broadcast `a` made after broadcast `b`? By their names, which are
/// Twitch's VOD ids (handed out in order) or dated labels; ids as numbers,
/// so a longer id is a later one.
fn later(a: &str, b: &str) -> bool {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x > y,
        _ => a > b,
    }
}

/// Does another running of this event show this row's game standing at this
/// value? Then it is the comparison time and not a result.
///
/// Not, though, a LATER running that played the game to that value: its
/// result was on no board before it was made, and a row here that stands
/// near it only says he ran the game twice in about the same time.
/// Arcathlon #1's Batman was 13:56 on 2026-11-09 and 13:58 on 11-30, inside
/// the tolerance; the first day's row never changes in its log (a row
/// exists there only once it has its time), so it was taken for a
/// comparison, its recorded run counted as one the board does not account
/// for, and the nightly import refuses a pass with one of those.
fn shown_elsewhere(all: &[Broadcast], v: usize, i: usize, value: i64) -> bool {
    (0..all.len()).any(|w| {
        w != v
            && same_board(&all[v], &all[w])
            && all[w].rows.iter().any(|r| {
                if later(&all[w].vod, &all[v].vod) && r.first != r.last {
                    return false;
                }
                let same_row = match (&all[v].rows[i].game, &r.game) {
                    // Named games are compared by name: a row that went
                    // unread on one broadcast shifts nothing.
                    (Some(a), Some(b)) => a == b,
                    // Nothing named them, so position is all there is.
                    _ => r.slot == i,
                };
                same_row && near(value, r.last)
            })
    })
}

/// Two broadcasts of one event. A numbered event says which it is; a
/// randomized draw names no roster and is compared row by row, where it
/// matches nothing but itself.
fn same_board(a: &Broadcast, b: &Broadcast) -> bool {
    if let (Some(x), Some(y)) = (&a.event, &b.event) {
        return x == y;
    }
    if a.event.is_some() || b.event.is_some() || a.rows.len() != b.rows.len() {
        return false;
    }
    a.rows
        .iter()
        .zip(b.rows.iter())
        .filter(|(p, q)| match (&p.read, &q.read) {
            (Some(m), Some(n)) => game_matches(m, n),
            _ => false,
        })
        .count()
        * 10
        >= a.rows.len() * SAME_BOARD_TENTHS
}

fn near(a: i64, b: Option<i64>) -> bool {
    b.is_some_and(|b| (a - b).abs() <= NEAR_MS)
}

// ---- the report ---------------------------------------------------------

/// Print one broadcast's table and add it to the totals.
fn score(b: &Broadcast, totals: &mut Totals) {
    let hit = |r: &KeyRow| b.recorded.iter().find(|c| near(c.cumulative_ms, r.last));
    let played: Vec<&KeyRow> = b.rows.iter().filter(|r| r.played).collect();
    let unsettled = b.rows.iter().filter(|r| r.unsettled()).count();
    // A roster's game whose row never read and that nothing was recorded on:
    // it is in neither `played` nor `found`, so a broadcast that lost its
    // last game still scores 9/9. Said beside the score, not counted in it —
    // a row he never reached reads the same way.
    let unread = b
        .rows
        .iter()
        .filter(|r| {
            r.unsettled() && r.game.is_some() && !b.recorded.iter().any(|c| c.slot == r.slot)
        })
        .count();
    let found = played.iter().filter(|r| hit(r).is_some()).count();
    // A completion no played row accounts for. A row that never settled is
    // not evidence either way, so a completion on one is not counted against
    // the tracker.
    let extra: Vec<&Completion> = b
        .recorded
        .iter()
        .filter(|c| {
            !played.iter().any(|r| near(c.cumulative_ms, r.last))
                && !b.rows.iter().any(|r| r.slot == c.slot && r.unsettled())
        })
        .collect();
    // Filed under a name that is not the key's for that row.
    let misfiled: Vec<(&KeyRow, &Completion)> = played
        .iter()
        .filter_map(|r| hit(r).map(|c| (*r, c)))
        .filter(|(r, c)| r.game.as_deref().is_some_and(|g| g != c.game))
        .collect();
    // Two runs of one broadcast under one name. An identified event holds ten
    // distinct games, so this is a defect on its own evidence — no answer key
    // has to be right for it to be one.
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for c in &b.recorded {
        by_name.entry(c.game.as_str()).or_default().push(c.slot + 1);
    }
    let mut duplicated: Vec<(&str, Vec<usize>)> = by_name
        .into_iter()
        .filter(|(_, slots)| slots.len() > 1)
        .collect();
    duplicated.sort();

    println!(
        "\n=== {} — event {}: {found} of {} played rows recorded, {} recorded the board does \
         not account for, {} row(s) never settled\n    {}",
        b.vod,
        b.event.as_deref().unwrap_or("(no roster fits)"),
        played.len(),
        extra.len(),
        unsettled,
        b.summary,
    );
    for r in &b.rows {
        let verdict = match (r.played, r.unsettled(), hit(r)) {
            (true, _, Some(c)) if r.game.as_deref().is_some_and(|g| g != c.game) => {
                format!("PLAYED — MISFILED as {:?} ({})", c.game, ms(c.segment_ms))
            }
            (true, _, Some(c)) => format!("PLAYED — recorded, {}", ms(c.segment_ms)),
            (true, _, None) => "PLAYED — NOT RECORDED".to_string(),
            (false, true, _) => match b.recorded.iter().find(|c| c.slot == r.slot) {
                Some(c) => format!("never settled; recorded {}", ms(c.cumulative_ms)),
                None => "never settled".to_string(),
            },
            (false, false, _) => "not played".to_string(),
        };
        println!(
            "  row {:2} {:24} {:>9} -> {:>9}  {verdict}",
            r.slot + 1,
            r.label(),
            r.first.map(ms).unwrap_or_else(|| "-".into()),
            r.last.map(ms).unwrap_or_else(|| "-".into()),
        );
    }
    for c in &extra {
        println!(
            "  !!! row {:2} {:24} {:>9}  RECORDED, and the board does not say it was played",
            c.slot + 1,
            c.game,
            ms(c.cumulative_ms),
        );
        println!(
            "BAD {} {} {} {} {}",
            b.vod,
            c.slot + 1,
            c.cumulative_ms,
            c.segment_ms,
            c.game
        );
    }
    for (name, slots) in &duplicated {
        let rows: Vec<String> = slots.iter().map(usize::to_string).collect();
        println!(
            "  !!! {name:?} recorded {} times in one broadcast, off rows {}",
            slots.len(),
            rows.join(" and "),
        );
    }
    // One machine-readable line per broadcast and per completion, for diffing
    // two runs of this against each other.
    println!(
        "SUM {} {} {found}/{} unread={unread} extra={} misfiled={} dup={} unsettled={unsettled} recorded={}",
        b.vod,
        b.event.as_deref().unwrap_or("-"),
        played.len(),
        extra.len(),
        misfiled.len(),
        duplicated.len(),
        b.recorded.len(),
    );
    for c in &b.recorded {
        println!(
            "REC {} {} {} {} {}",
            b.vod,
            c.slot + 1,
            c.cumulative_ms,
            c.segment_ms,
            c.game
        );
    }

    totals.played += played.len();
    totals.found += found;
    totals.missing += played.len() - found;
    totals.extra += extra.len();
    totals.misfiled += misfiled.len();
    totals.duplicated += duplicated.len();
    totals.unsettled += unsettled;
    totals.unread += unread;
    totals.recorded += b.recorded.len();
    for c in &b.recorded {
        if c.unmatched {
            totals.unmatched += 1;
        } else {
            totals.canonical += 1;
        }
        totals.names.insert(c.game.clone());
    }
}

/// The way a board prints a time: whole seconds.
fn ms(v: i64) -> String {
    format_ms_seconds(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marathon::Pass;

    fn pass(at_ms: i64, rows: &[(&str, &str)]) -> Pass {
        Pass {
            at_ms,
            total_ms: None,
            watched_from_ms: None,
            board: Board {
                title: Some("Arcathlon".into()),
                subtitle: None,
                counter: None,
                rows: rows
                    .iter()
                    .map(|(name, cum)| BoardRow {
                        name: Some((*name).to_string()),
                        cells: vec!["1:00".into(), (*cum).to_string()],
                        y: 0,
                    })
                    .collect(),
            },
        }
    }

    fn shipped() -> Rosters {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        Rosters::load(&path).expect("assets/arcathlon-rosters.toml")
    }

    /// The change test, on a board written for the purpose: nine rows hold
    /// the comparison time they opened with and one changes, so exactly one
    /// game was played and the key says which.
    #[test]
    fn the_row_that_changed_is_the_game_he_played() {
        let board = [
            ("Batman", "11:53"),
            ("Castlevania", "26:44"),
            ("Ninja Gaiden", "38:45"),
            ("Ninja Gaiden Il", "49:33"),
            ("Ninja Gaiden Ill", "1:05:01"),
            ("Super Mario Bros", "1:11:19"),
            ("Super Mario Bros 2", "1:24:06"),
            ("Super Mario Bros 3", "2:28:07"),
            ("Zelda", "3:05:22"),
            ("Zelda", "4:34:10"),
        ];
        // The board as it opened, read often enough and long enough to
        // settle, and then the last row's comparison replaced by his result.
        let mut passes: Vec<Pass> = (0..4).map(|n| pass(n * 60_000, &board)).collect();
        let mut done = board;
        done[9].1 = "5:59:54";
        passes.extend((4..8).map(|n| pass(n * 60_000, &done)));
        let (event, rows) = read_board(&passes, &shipped());
        assert_eq!(event.as_deref(), Some("#1"));
        // One game per row, so the two "Zelda" rows are the two Zeldas.
        assert_eq!(rows[8].game.as_deref(), Some("Zelda"));
        assert_eq!(rows[9].game.as_deref(), Some("Zelda II"));
        // And only the last row changed.
        assert_eq!(rows[9].first, Some(4 * 3_600_000 + 34 * 60_000 + 10_000));
        assert_eq!(rows[9].last, Some(5 * 3_600_000 + 59 * 60_000 + 54_000));
        for r in &rows[..9] {
            assert_eq!(r.first, r.last, "row {} changed", r.slot + 1);
        }
    }

    /// A reading that appeared once is not a change. The board is static text
    /// and a digit slips on one pass in a few, so a value counts only once
    /// two passes a good minute apart have agreed on it.
    #[test]
    fn a_single_misreading_is_not_a_change() {
        let board = [
            ("Batman", "11:53"),
            ("Castlevania", "26:44"),
            ("Ninja Gaiden", "38:45"),
            ("Ninja Gaiden Il", "49:33"),
            ("Ninja Gaiden Ill", "1:05:01"),
            ("Zelda", "4:34:10"),
        ];
        let mut passes: Vec<Pass> = (0..4).map(|n| pass(n * 60_000, &board)).collect();
        let mut slipped = board;
        slipped[5].1 = "4:39:10";
        passes.push(pass(4 * 60_000, &slipped));
        passes.extend((5..8).map(|n| pass(n * 60_000, &board)));
        let (_, rows) = read_board(&passes, &Rosters::default());
        assert_eq!(rows[5].first, rows[5].last, "one slip is not a change");
        assert_eq!(rows[5].last, Some(4 * 3_600_000 + 34 * 60_000 + 10_000));
        // Nothing to canonicalise against, so a row is known by its reading.
        assert_eq!(rows[5].game, None);
        assert_eq!(rows[5].read.as_deref(), Some("Zelda"));
    }

    /// One pass of a board of six, each row with its segment and cumulative.
    fn timed(at_ms: i64, rows: &[(&str, &str, &str)]) -> Pass {
        Pass {
            at_ms,
            total_ms: None,
            watched_from_ms: None,
            board: Board {
                title: Some("Arcathlon".into()),
                subtitle: None,
                counter: None,
                rows: rows
                    .iter()
                    .map(|(name, seg, cum)| BoardRow {
                        name: Some((*name).to_string()),
                        cells: vec![(*seg).to_string(), (*cum).to_string()],
                        y: 0,
                    })
                    .collect(),
            },
        }
    }

    const COMPARISONS: [(&str, &str, &str); 6] = [
        ("Battletoads", "10:00", "10:00"),
        ("Blaster Master", "10:00", "20:00"),
        ("Contra", "10:00", "30:00"),
        ("Guerrilla War", "10:00", "40:00"),
        ("Rygar", "10:00", "50:00"),
        ("TMNT 1", "10:00", "1:00:00"),
    ];
    const RESULTS: [(&str, &str, &str); 6] = [
        ("Battletoads", "9:00", "9:00"),
        ("Blaster Master", "10:00", "19:00"),
        ("Contra", "10:00", "29:00"),
        ("Guerrilla War", "10:00", "39:00"),
        ("Rygar", "10:30", "49:30"),
        ("TMNT 1", "9:30", "59:00"),
    ];

    /// A broadcast of that board, a pass a minute: the comparisons for ten
    /// passes, then the first `n` rows at their results from the passes in
    /// `from` on, to pass `len`.
    fn played(from: &[usize], len: usize) -> Vec<Pass> {
        (0..len)
            .map(|k| {
                let mut rows = COMPARISONS;
                for (i, f) in from.iter().enumerate() {
                    if k >= *f {
                        rows[i] = RESULTS[i];
                    }
                }
                timed(k as i64 * 60_000, &rows)
            })
            .collect()
    }

    fn mins(m: i64, s: i64) -> Option<i64> {
        Some(m * 60_000 + s * 1000)
    }

    /// The splits reset when the run is over, and every row shows its
    /// comparison again. A row finished late in the event has then stood at
    /// its comparison for longer than at its result, and "went back to a
    /// value it showed before, so the other was a misreading" called it
    /// not played: Robowarrior and Rygar on 2946322488, both recorded
    /// right, both "the board does not account for". What the rows came to
    /// rest on is what they showed before the reset.
    #[test]
    fn a_board_reset_at_the_end_is_not_what_its_rows_came_to_rest_on() {
        let from = [10, 12, 14, 16, 18, 20];
        let mut passes = played(&from, 22);
        // One row misread as its comparison mid-event, the rest holding:
        // not a reset, and what follows it still counts.
        passes[19].board.rows[0].cells = vec!["10:00".into(), "10:00".into()];
        let n = passes.len() as i64;
        passes.push(timed(n * 60_000, &COMPARISONS));
        let (_, rows) = read_board(&passes, &Rosters::default());
        assert_eq!(rows[0].last, mins(9, 0));
        assert_eq!(rows[4].first, mins(50, 0));
        assert_eq!(rows[4].last, mins(49, 30), "four passes against nineteen");
        assert_eq!(rows[5].last, mins(59, 0));

        // An hour of the reset board changes nothing.
        passes.extend((1..60).map(|k| timed((n + k) * 60_000, &COMPARISONS)));
        let (_, rows) = read_board(&passes, &Rosters::default());
        assert_eq!(rows[4].last, mins(49, 30));
        assert_eq!(rows[5].last, mins(59, 0));

        // Two rows that settled on a misreading before anything was played,
        // then read right on one pass: they "went back" with no row holding
        // a result, and the games that follow are all new. Not the reset,
        // and not the end of looking for it (2960511150, four right rows
        // "the board does not account for" and a night's import refused).
        let mut early = passes.clone();
        for p in &mut early[2..8] {
            p.board.rows[3].cells = vec!["10:00".into(), "40:08".into()];
            p.board.rows[5].cells = vec!["10:00".into(), "1:00:08".into()];
        }
        early[0].board.rows[3].cells = vec!["10:00".into(), "40:08".into()];
        early[0].board.rows[5].cells = vec!["10:00".into(), "1:00:08".into()];
        let (_, rows) = read_board(&early, &Rosters::default());
        assert_eq!(rows[4].last, mins(49, 30));
        assert_eq!(rows[5].last, mins(59, 0));

        // A second run after the reset is a broadcast read as it always
        // was: its first game's new time is the row's last word.
        let n = passes.len() as i64;
        let mut again = COMPARISONS;
        again[0] = ("Battletoads", "8:00", "8:00");
        passes.extend((0..3).map(|k| timed((n + k) * 60_000, &again)));
        let (_, rows) = read_board(&passes, &Rosters::default());
        assert_eq!(rows[0].last, mins(8, 0));
    }

    /// A game finished on the last pass the board was read has one reading
    /// and no second to settle with. It is the row's last word where its
    /// segment is its cumulative less what the row above came to rest on;
    /// a reading the arithmetic does not bear out is a digit slipped, as
    /// one reading always was.
    #[test]
    fn a_finish_on_the_boards_last_pass_counts_with_the_arithmetic_behind_it() {
        let from = [10, 12, 14, 16, 18];
        let rest = |last: (&'static str, &'static str, &'static str)| {
            let mut passes = played(&from, 22);
            let mut rows = RESULTS;
            rows[5] = last;
            passes.push(timed(22 * 60_000, &rows));
            read_board(&passes, &Rosters::default()).1[5].clone()
        };
        let row = rest(RESULTS[5]);
        assert_eq!((row.first, row.last), (mins(60, 0), mins(59, 0)));
        // Rounded apart by a second, as the board prints them.
        assert_eq!(rest(("TMNT 1", "9:31", "59:00")).last, mins(59, 0));
        // And then the splits were reset: the pass before is the last.
        let mut passes = played(&from, 22);
        passes.push(timed(22 * 60_000, &RESULTS));
        passes.push(timed(23 * 60_000, &COMPARISONS));
        let (_, rows) = read_board(&passes, &Rosters::default());
        assert_eq!(rows[4].last, mins(49, 30));
        assert_eq!(rows[5].last, mins(59, 0));
        // Either column a digit off: one misreading, and no change.
        assert_eq!(rest(("TMNT 1", "9:30", "59:08")).last, mins(60, 0));
        assert_eq!(rest(("TMNT 1", "9:38", "59:00")).last, mins(60, 0));
    }

    /// The value a row came to rest on: the last, for a row that changed
    /// and stayed changed, however late; the one read more often, for a row
    /// whose last reading is a misreading it has come back from before.
    #[test]
    fn a_misreading_on_the_last_pass_is_not_what_the_row_came_to() {
        let (t, m, c) = (9_369_000, 9_489_000, 9_000_000);
        assert_eq!(came_to_rest(&[]), None);
        assert_eq!(came_to_rest(&[t, t, t]), Some(t));
        // A comparison all day and the result on the last two passes.
        assert_eq!(came_to_rest(&[c, c, c, c, c, t, t]), Some(t));
        // The result, and a misreading of it that comes and goes.
        assert_eq!(came_to_rest(&[c, c, t, t, m, t, t, m, t, m]), Some(t));
        assert_eq!(came_to_rest(&[c, c, t, m, t, t, m, t, t]), Some(t));
    }

    fn key(vod: &str, first: i64, last: i64) -> Broadcast {
        Broadcast {
            vod: vod.into(),
            event: Some("#1".into()),
            rows: vec![KeyRow {
                slot: 0,
                read: Some("Batman".into()),
                game: Some("Batman".into()),
                first: Some(first),
                last: Some(last),
                played: false,
            }],
            recorded: Vec::new(),
            summary: String::new(),
        }
    }

    /// A row that never changed is a comparison where another running of the
    /// event shows the game at that value — but a later running's RESULT is
    /// not something an earlier board could have shown. Arcathlon #1 on two
    /// days: Batman in 13:56, then three weeks later 13:56 as the comparison
    /// and 13:58 as the result, two seconds from the first day's and inside
    /// the tolerance. The first day's row was played.
    #[test]
    fn a_later_runs_result_is_not_an_earlier_boards_comparison() {
        let (a, b) = (13 * 60_000 + 56_000, 13 * 60_000 + 58_000);
        let mut all = vec![key("2924192300", a, a), key("2945411961", a, b)];
        mark_played(&mut all);
        assert!(all[0].rows[0].played, "the first day's result");
        assert!(all[1].rows[0].played, "the row that changed");

        // The other way round it is a comparison still: a row standing all
        // day at what an EARLIER running ended on, or at what another
        // running shows unchanged, whichever of the two came first.
        let mut all = vec![key("2924192300", b, a), key("2945411961", a, a)];
        mark_played(&mut all);
        assert!(
            !all[1].rows[0].played,
            "the earlier result, shown as it was"
        );
        let mut all = vec![key("2924192300", a, a), key("2945411961", a, a)];
        mark_played(&mut all);
        assert!(!all[0].rows[0].played && !all[1].rows[0].played);
    }
}
