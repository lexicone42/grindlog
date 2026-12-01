//! Offline review of collected data: PBs, today's stats, recent runs.
//! `--json` emits the document the records site is built from
//! (scripts/build-site.sh): every run and split, per-day stats, sessions
//! with capture health, finishes, golds, and the reference times. Values
//! read off the layout win over configured ones: its WR and lifetime PB
//! replace the references of the same label, and its season best replaces
//! `baseline_best_ms`. `--api-dir` writes the per-day feed instead (api.rs):
//! one file per broadcast day behind a manifest, for readers that want to
//! fetch only what changed.

use std::path::Path;

use anyhow::Result;

use crate::config::Config;
use crate::timeparse::format_ms;
use crate::{api, app, db, roster, stats, util};

/// How far an event's total may run past the time between its first start
/// and its last end before it is taken for overlapping rows, not an event:
/// start times are stamped when a row is filed, a pass or two late.
const TOTAL_SLACK_MS: i64 = 60_000;

/// Group the runs of every other game into the broadcasts they belong to,
/// and name each broadcast from the games it holds.
///
/// A marathon is ten games in one session, so the session IS the event.
/// Which event it was comes from the ten names rather than from the tag:
/// the tag is what the board's title row happened to read, and the board
/// of the first event titles itself "Arcathlon" with no number, exactly
/// like a randomized draw does. The roster tells them apart for free —
/// the ten games of a numbered event all fit one roster, and a randomized
/// draw crosses all nine and fits none.
///
/// A session holding one game is not an event and is emitted as itself,
/// which is what a day of practising a single game looks like.
///
/// One correction to "the session IS the event": a broadcast can be cut in
/// two. Twitch split 2026-07-23 across two VODs over a 39-second drop, so
/// its Arcathlon #4 arrived as a nine-game session and a one-game session,
/// and the page showed a spurious one-game "Astyanax" event beside a #4
/// that looked incomplete. Neither was true and no data was missing.
///
/// So adjacent sessions of the same day carrying the same tag are joined,
/// but only when no game appears in both. That last condition is what
/// makes it safe: an event is ten DISTINCT games, so two genuine events
/// can never merge without colliding, and the audit leans on the same
/// invariant. Over the whole corpus this fires exactly once.
///
/// Only marathons and full runs of the race are events; every other session
/// is practice, labelled by its games, with no running total (see below).
fn other_events(
    runs: &[db::OtherRun],
    rosters: &roster::Rosters,
    practice_cats: &[&str],
) -> Vec<serde_json::Value> {
    // Session boundaries first, then the joins.
    let mut groups: Vec<Vec<&db::OtherRun>> = Vec::new();
    let mut i = 0;
    while i < runs.len() {
        let session = runs[i].session;
        let j = runs[i..].partition_point(|r| r.session == session) + i;
        groups.push(runs[i..j].iter().collect());
        i = j;
    }
    let joinable = |a: &Vec<&db::OtherRun>, b: &Vec<&db::OtherRun>| {
        a[0].day == b[0].day
            && a[0].tag.is_some()
            && a[0].tag == b[0].tag
            && !b
                .iter()
                .any(|r| a.iter().any(|x| x.game.eq_ignore_ascii_case(&r.game)))
    };
    let mut joined: Vec<Vec<&db::OtherRun>> = Vec::new();
    for g in groups {
        match joined.last() {
            Some(prev) if joinable(prev, &g) => joined.last_mut().unwrap().extend(g),
            _ => joined.push(g),
        }
    }

    // A full run of the race is filed under a practice category with a word
    // after it ("Big 20 #23 run"): the [[games]] entry that tracks that
    // board names it, not the pane.
    let run_cat = |c: &str| {
        practice_cats.iter().any(|p| {
            c.len() > p.len() && c.is_char_boundary(p.len()) && c[..p.len()].eq_ignore_ascii_case(p)
        })
    };
    let mut out: Vec<serde_json::Value> = Vec::new();
    for group in &joined {
        let names: Vec<&str> = group.iter().map(|r| r.game.as_str()).collect();
        // A PRACTICE session is not an event and must never be identified as
        // one. A marathon is one run of each of ten games; a practice day is
        // many attempts at one or two, and the two arrive here as the same
        // shape — a session holding several runs of several games. Without
        // this test the "more than one game, fits no roster" branch below
        // takes over and a Big 20 practice day is published as "Randomized
        // Arcathlon", which is not a thing that happened.
        //
        // The category is what separates them, because it is what separates
        // them in the database: `follow_title = "track"` files practice
        // under the category the roster that named the game gives ("Big 20
        // #23"), or `game.other_category` when it gives none, and a
        // marathon import files completions under the board's own name.
        //
        // And only two kinds of session are events at all: a marathon (its
        // completions filed under "Arcathlon" by the board import) and a
        // full run of the race (filed under the race's run category). Any
        // other session is him playing other games on his own splits, under
        // whatever category the pane's header read — "NTSC Glitchless",
        // "Any%", "NISC Glitchless f" — and is practice whatever it is
        // called. Before this, such a session was published as an event
        // named after its first row's category, so the page listed "Other",
        // "Ghite nless" and "10 games" as marathons, the first with a
        // 1014-hour total summed from 352 overlapping misreads.
        let arcathlon = group[0].category.eq_ignore_ascii_case("Arcathlon");
        let race_run = !arcathlon && group.iter().any(|r| run_cat(&r.category));
        let practice = !arcathlon && !race_run;
        let distinct: Vec<&str> = {
            let mut v: Vec<&str> = names.clone();
            v.sort_unstable();
            v.dedup();
            v
        };
        // A board tracked by its rows under a category of its own — his full
        // runs of the race, filed as "Big 20 #23 run" by the [[games]] entry
        // that tracks that board — is labelled by that category and never
        // identified against the Arcathlon rosters: six of the twenty are
        // Arcathlon games, and a run-through would come out "Randomized
        // Arcathlon". Only the Arcathlon's own completions are identified.
        // One game is a practice day, not an event to identify.
        let event = (arcathlon && group.len() > 1)
            .then(|| rosters.identify(&names))
            .flatten();
        // The rows that ARE the event: the marathon's completions, or the
        // full run's games — not the practice attempts the same session
        // holds beside them.
        let own: Vec<&&db::OtherRun> = group
            .iter()
            .filter(|r| {
                if race_run {
                    run_cat(&r.category)
                } else {
                    r.category.eq_ignore_ascii_case("Arcathlon")
                }
            })
            .collect();
        let label = match (practice, event, distinct.len()) {
            // Named by what he actually practised. Beyond three the names
            // stop being a label and become a list, and the page has the
            // games themselves right underneath.
            (true, _, n) if n > 3 => format!("{n} games"),
            (true, _, _) => distinct.join(", "),
            (false, _, _) if race_run => own[0].category.clone(),
            (_, Some(e), _) => format!("Arcathlon {}", rosters.event_name(e)),
            (_, None, n) if n > 1 => "Randomized Arcathlon".to_string(),
            _ => group[0].game.clone(),
        };
        // The event's running total: what the board timed, added up. Its
        // games are played one after another, so the sum cannot exceed the
        // time from the first game's start to the last one's end; a sum that
        // does is rows that overlap, which no event produces, and is no
        // total of anything (2026-11-23: 352 "finishes", 1029 hours, inside
        // a 4.7-hour broadcast). Then there is no total rather than that one.
        let total_ms = (!practice)
            .then(|| {
                let sum: i64 = own.iter().filter_map(|r| r.final_time_ms).sum();
                let start = own.iter().map(|r| r.started_at_ms).min()?;
                let end = own
                    .iter()
                    .map(|r| r.started_at_ms + r.final_time_ms.unwrap_or(0))
                    .max()?;
                (sum <= end - start + TOTAL_SLACK_MS).then_some(sum)
            })
            .flatten();
        out.push(serde_json::json!({
            "day": group[0].day,
            "started_at_ms": group[0].started_at_ms,
            "label": label,
            // Whether the ten games fit one roster. A reader sorting for
            // the randomized draws wants this, not the label's spelling.
            // Never a practice session: it is not a draw of any kind.
            "randomized": arcathlon && event.is_none() && group.len() > 1,
            // And which of the two this is, said plainly rather than left
            // to be inferred from the absence of the other flag.
            "practice": practice,
            "tag": group[0].tag,
            // The event's running total, which a practice day does not have:
            // adding up five Die Hard finishes out of forty attempts gives a
            // number that is the sum of nothing anyone ran. Null too when
            // the rows cannot have been one event (see above).
            "total_ms": total_ms,
            "games": group.iter().map(|r| serde_json::json!({
                "game": r.game,
                "category": r.category,
                "started_at_ms": r.started_at_ms,
                "final_time_ms": r.final_time_ms,
                "outcome": r.outcome,
                "attempt_number": r.attempt_number,
                "ls_attempt": r.ls_attempt,
                "last_timer_ms": r.last_timer_ms,
            })).collect::<Vec<_>>(),
        }));
    }
    out.reverse(); // newest first, which is how the page reads them
    out
}

/// Which other games have enough evidence to get a page of their own and a
/// row in the index's table, and under which of their categories: game name
/// to the categories listed for it.
///
/// Since `follow_title = "any"` the pane's header and category line are
/// filed as whatever OCR made of them, and a left-clipped header comes out
/// as a "game" of its own: "te Mano s Za if Dashl" (24 attempts, none
/// finished, one evening) for Celeste Mario's Zap n Dash, "Kus Icarus",
/// "thion 2". The site published a page and a row for each, and counted
/// 283 games where there were about 115. A misreading is a burst inside one
/// broadcast; a game he plays comes back. So a game is listed when one of
/// these holds:
///
///   - it is on a shipped roster under exactly that name (the race's
///     twenty, the Arcathlon lineups);
///   - a marathon's board import filed a finish for it ("Arcathlon");
///   - it has finishes on at least two different days.
///
/// and never when its name is an event's ("Arcathlon"): the marathon's
/// running total filed as one game is not a game. A one-off real game (one
/// evening of Crystalis) waits for its second day; nothing is deleted, the
/// runs stay in the report and the feed, and the game's page appears the
/// day the evidence does.
///
/// Within a listed game, a category is listed when the tracker named it (a
/// roster's category, its run category, "Arcathlon", the deployment's
/// catch-all) or when it too has finishes on two days; the categories OCR
/// made of one bad pass ("Any 21", "Anys", "IP Ariy%e") are not, and a
/// listed game with none left keeps its most-attempted one.
fn listed_games(
    runs: &[db::OtherRun],
    rosters: &[roster::Rosters],
    practice_cats: &[&str],
) -> serde_json::Map<String, serde_json::Value> {
    use std::collections::{BTreeMap, BTreeSet};
    let marathon = |c: &str| c.eq_ignore_ascii_case("Arcathlon");
    let trusted = |c: &str| {
        marathon(c)
            || practice_cats.iter().any(|p| {
                c.len() >= p.len()
                    && c.is_char_boundary(p.len())
                    && c[..p.len()].eq_ignore_ascii_case(p)
            })
    };
    let on_roster = |g: &str| {
        rosters
            .iter()
            .any(|r| r.canonical(g).is_some_and(|c| c.eq_ignore_ascii_case(g)))
    };
    let finished_days = |rs: &[&db::OtherRun]| {
        rs.iter()
            .filter(|r| r.outcome == "finished")
            .map(|r| r.day.as_str())
            .collect::<BTreeSet<_>>()
            .len()
    };
    let mut by_game: BTreeMap<&str, Vec<&db::OtherRun>> = BTreeMap::new();
    for r in runs {
        by_game.entry(r.game.as_str()).or_default().push(r);
    }
    let mut out = serde_json::Map::new();
    for (game, rs) in by_game {
        if game.trim().is_empty()
            || game
                .get(..9)
                .is_some_and(|p| p.eq_ignore_ascii_case("arcathlon"))
        {
            continue;
        }
        let listed = on_roster(game)
            || rs
                .iter()
                .any(|r| marathon(&r.category) && r.outcome == "finished")
            || finished_days(&rs) >= 2;
        if !listed {
            continue;
        }
        let mut by_cat: BTreeMap<&str, Vec<&db::OtherRun>> = BTreeMap::new();
        for r in &rs {
            by_cat.entry(r.category.as_str()).or_default().push(r);
        }
        let mut cats: Vec<&str> = by_cat
            .iter()
            .filter(|(c, rs)| trusted(c) || finished_days(rs) >= 2)
            .map(|(c, _)| *c)
            .collect();
        if cats.is_empty() {
            if let Some((c, _)) = by_cat.iter().max_by_key(|(_, rs)| rs.len()) {
                cats.push(c);
            }
        }
        out.insert(game.to_string(), serde_json::json!(cats));
    }
    out
}

/// The per-(game, category) summaries of a set of runs: what
/// `db::summaries` computes over the whole table, over these rows only.
fn summarize(runs: &[db::OtherRun]) -> Vec<db::GameSummary> {
    let mut by: std::collections::BTreeMap<(&str, &str), db::GameSummary> =
        std::collections::BTreeMap::new();
    for r in runs {
        let s = by
            .entry((r.game.as_str(), r.category.as_str()))
            .or_insert_with(|| db::GameSummary {
                game: r.game.clone(),
                category: r.category.clone(),
                best_ms: None,
                finished: 0,
                attempts: 0,
                first_at_ms: None,
                last_at_ms: None,
            });
        s.attempts += 1;
        if r.outcome == "finished" {
            s.finished += 1;
            if let Some(ms) = r.final_time_ms {
                s.best_ms = Some(s.best_ms.map_or(ms, |b| b.min(ms)));
            }
        }
        s.first_at_ms = Some(
            s.first_at_ms
                .map_or(r.started_at_ms, |t| t.min(r.started_at_ms)),
        );
        s.last_at_ms = Some(
            s.last_at_ms
                .map_or(r.started_at_ms, |t| t.max(r.started_at_ms)),
        );
    }
    by.into_values().collect()
}

/// Every category that means "his own practice", as opposed to a completion
/// in one of his marathons: the category each shipped event files its games
/// under, plus the deployment's own catch-all.
///
/// Both, not one. `game.other_category` was what `track` wrote until
/// 2026-09-10, and the runs it wrote before the roster took the job over
/// are still in the database; dropping it here would strand them outside
/// every page that exists to show them.
fn practice_categories(cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = roster::bundled_all()
        .iter()
        .flat_map(|r| r.categories().into_iter().map(str::to_string))
        .collect();
    v.push(cfg.game.other_category.clone());
    v.sort();
    v.dedup();
    v
}

/// The Big 20 race lineup joined against what the database holds, for the
/// page that tracks his preparation for it.
///
/// Two numbers per game, kept apart on purpose:
///
///   **practice** — attempts under his own splits, which is what `track`
///   records and what preparing for the race actually looks like: forty
///   Die Hard attempts and five finishes.
///   **marathon** — his time for that game in one of his own Arcathlons.
///   Six of the twenty are also Arcathlon games, and a single completion
///   from a marathon two months ago is a real data point about the game
///   and is NOT practice for this race. Summing them together would make
///   an untouched game look prepared.
///
/// A game he has never played carries neither, which is the whole point:
/// the page is a list of twenty and the empty rows are the news.
///
/// `live` is the marathon board in force, if any (`now.marathon`): it says
/// which full run, if any, is the one being run right now (see `live` in
/// the block it returns).
///
/// `today` is the streamer's local day. Once it is past the race's `date`
/// the race is run and over (`over` in the block), and the block is as of
/// race day: rows filed after it are not practice for this race and not
/// runs of it. They were real all the same — he went on playing some of
/// the twenty, and the race's category stayed on his board — but on
/// 2026-11-24 an Arcathlon board was taken for the race's and filed two
/// one-game "runs of the twenty" whose times became the page's best run
/// and sum of bests. Before the date nothing is cut.
fn big20_prep(
    summaries: &[db::GameSummary],
    runs: &[db::OtherRun],
    cfg: &Config,
    live: Option<&db::MarathonNow>,
    today: &str,
) -> serde_json::Value {
    let Some((rosters, event)) = roster::big20() else {
        return serde_json::Value::Null;
    };
    let race_day = rosters.event_source(event).1;
    let over = race_day.is_some_and(|d| today > d);
    let (cut_runs, cut_summaries);
    let (summaries, runs) = match race_day.filter(|_| over) {
        Some(d) => {
            cut_runs = runs
                .iter()
                .filter(|r| r.day.as_str() <= d)
                .cloned()
                .collect::<Vec<_>>();
            cut_summaries = summarize(&cut_runs);
            (&cut_summaries[..], &cut_runs[..])
        }
        None => (summaries, runs),
    };
    // Practice is exactly what `follow_title = "track"` writes, which is
    // this category and nothing else. Everything else under one of these
    // names is an appearance somewhere else — an Arcathlon completion,
    // almost always.
    //
    // Asked the other way round first (marathon = a category naming a
    // `[[games]]` entry in board mode) it got every game wrong that
    // mattered: `mode = "board"` is not enabled in live.toml, so that list
    // was empty and Jaws' five Arcathlon completions read as five practice
    // attempts with a 100% finish rate. The categories runs are actually
    // filed under are the thing to ask about, not the config that would
    // have produced them.
    //
    // Since 2026-09-10 that is the race's own category ("Big 20 #23", from
    // the roster) rather than the config's catch-all, and the config value
    // is still accepted so the two rows recorded before that change are not
    // stranded outside the page that exists to show them.
    let practice_cats: Vec<&str> = rosters
        .categories()
        .into_iter()
        .chain(std::iter::once(cfg.game.other_category.as_str()))
        .collect();
    let (url, date) = rosters.event_source(event);
    // The race's last game: a run that reached it is a finished run, however
    // many of its games carry a time (a split he skipped keeps no time, and
    // the next game's segment spans both).
    let last_game = rosters
        .lineup(event)
        .last()
        .map(|(name, _)| name.to_string());
    let games: Vec<serde_json::Value> = rosters
        .lineup(event)
        .into_iter()
        .enumerate()
        .map(|(i, (name, goal))| {
            // Fold each summary's game name through the roster before
            // comparing: a run recorded from a board that read "aws" is
            // this race's Jaws, and a page that matched on the raw string
            // would call the game untouched while its runs sat on their
            // own per-game page.
            let mine_name = |g: &str| {
                rosters
                    .canonical(g)
                    .map(|c| c.eq_ignore_ascii_case(name))
                    .unwrap_or(false)
            };
            let practice_cat = |c: &str| practice_cats.iter().any(|p| c.eq_ignore_ascii_case(p));
            // His FULL RUNS of the race — every game on the race's own board,
            // filed by the board tracker under the race's category with a
            // word after it ("Big 20 #23 run"). Practice for the race in the
            // truest sense, and kept apart from the per-game attempts all the
            // same: a segment of a run-through is one game under race
            // conditions, not an attempt he could reset.
            let run_cat = |c: &str| {
                rosters
                    .categories()
                    .iter()
                    .any(|p| c.len() > p.len() && c[..p.len()].eq_ignore_ascii_case(p))
            };
            let mine = |s: &db::GameSummary| mine_name(&s.game);
            let is_practice = |s: &db::GameSummary| practice_cat(&s.category);
            // Every practice attempt at it, oldest first: what the page's
            // projection, trend and day log are computed from. A few
            // hundred rows across the twenty, and the alternative is a
            // summary field per question the page might ask.
            // Every attempt at it, oldest first — the per-game attempts and
            // the game's segment inside each full run, which is the same
            // game to the same goal and is what the page's projection,
            // trend and day log are computed from. A few hundred rows
            // across the twenty, and the alternative is a summary field per
            // question the page might ask.
            let mut log: Vec<&db::OtherRun> = runs
                .iter()
                .filter(|r| {
                    mine_name(&r.game) && (practice_cat(&r.category) || run_cat(&r.category))
                })
                .collect();
            log.sort_by_key(|r| r.started_at_ms);
            let practice: Vec<&db::GameSummary> = summaries
                .iter()
                .filter(|s| mine(s) && is_practice(s))
                .collect();
            let full_runs: Vec<&db::GameSummary> = summaries
                .iter()
                .filter(|s| mine(s) && run_cat(&s.category))
                .collect();
            // His time for it in one of his marathons: a row the board
            // import filed under "Arcathlon", and nothing else. "Everything
            // that is neither practice nor a full run" took in his own Mega
            // Man 6 Any% (42:55, against 48:14 in the marathon) and Moon
            // Crystal under a category OCR read as "Ary".
            let elsewhere: Vec<&db::GameSummary> = summaries
                .iter()
                .filter(|s| mine(s) && s.category.eq_ignore_ascii_case("Arcathlon"))
                .collect();
            let best = |v: &[&db::GameSummary]| v.iter().filter_map(|s| s.best_ms).min();
            // Practice and the full runs as one pool: his times for the
            // game to the race's goal, wherever he set them. The practice-only
            // figures stay as they were, so nothing reading them moves.
            let all: Vec<&db::GameSummary> =
                practice.iter().chain(full_runs.iter()).copied().collect();
            serde_json::json!({
                // Its place in the race, which is the order the page lists
                // them in and the order he will run them on the day.
                "n": i + 1,
                "game": name,
                "goal": goal,
                "attempts": practice.iter().map(|s| s.attempts).sum::<i64>(),
                "finished": practice.iter().map(|s| s.finished).sum::<i64>(),
                "best_ms": best(&practice),
                "first_at_ms": practice.iter().filter_map(|s| s.first_at_ms).min(),
                "last_at_ms": practice.iter().filter_map(|s| s.last_at_ms).max(),
                "all_attempts": all.iter().map(|s| s.attempts).sum::<i64>(),
                "all_finished": all.iter().map(|s| s.finished).sum::<i64>(),
                "all_best_ms": best(&all),
                "all_first_at_ms": all.iter().filter_map(|s| s.first_at_ms).min(),
                "all_last_at_ms": all.iter().filter_map(|s| s.last_at_ms).max(),
                // His Arcathlon time for it, where there is one.
                // His best for it inside a full run of the race, and how many
                // full runs reached it.
                "run_ms": best(&full_runs),
                "run_at_ms": full_runs.iter().filter_map(|s| s.last_at_ms).max(),
                "run_count": full_runs.iter().map(|s| s.finished).sum::<i64>(),
                "marathon_ms": best(&elsewhere),
                "marathon_at_ms": elsewhere.iter().filter_map(|s| s.last_at_ms).max(),
                "runs": log
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "t": r.started_at_ms,
                            "o": r.outcome,
                            "ms": r.final_time_ms,
                            "at": r.last_timer_ms,
                            "n": r.attempt_number,
                            "day": r.day,
                            // The game's segment inside a full run of the
                            // race, as opposed to an attempt on its own.
                            "run": run_cat(&r.category),
                        })
                    })
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    // The full runs, one per broadcast: how far each got (the cumulative
    // the last recorded row ended at) and over how many games. A run he
    // abandoned is a run he abandoned; the page says how far.
    let run_cat = |c: &str| {
        rosters
            .categories()
            .iter()
            .any(|p| c.len() > p.len() && c[..p.len()].eq_ignore_ascii_case(p))
    };
    // A run-through is one run of the race on one set of splits: its rows
    // in the order he made them, each with its place on the marathon clock.
    // Not grouped by session — a bot restart in the middle of a run opens a
    // new session, and grouping by session cut one evening's run into
    // three — and not by the clock going backwards between neighbours
    // either (see below).
    let mut race: Vec<&db::OtherRun> = runs.iter().filter(|r| run_cat(&r.category)).collect();
    race.sort_by_key(|r| (r.started_at_ms, r.last_timer_ms));
    // A run starts where the clock had nothing before the row — its
    // cumulative is its own segment, the first game of a fresh set of
    // splits — or after hours away from the board. Not where the clock goes
    // backwards from one row to the next: a row is filed a pass or two after
    // it ends, sometimes much later when its cells read badly, and then
    // sorts after a row that ended later on the clock; that rule cut one run
    // into three.
    const RUN_START_SLACK_MS: i64 = 60_000;
    const RUN_GAP_MS: i64 = 2 * 3_600_000;
    let mut groups: Vec<Vec<&db::OtherRun>> = Vec::new();
    let mut prev_at: Option<i64> = None;
    for r in race {
        let seg = r.final_time_ms.unwrap_or(0);
        // A row without a cumulative says nothing about where the run
        // starts; it joins the run in progress.
        let fresh = r
            .last_timer_ms
            .is_some_and(|cum| cum - seg < RUN_START_SLACK_MS)
            || prev_at.is_some_and(|p| r.started_at_ms - p > RUN_GAP_MS);
        if groups.is_empty() || fresh {
            groups.push(Vec::new());
        }
        groups.last_mut().expect("a group was just opened").push(r);
        prev_at = Some(r.started_at_ms);
    }
    let run_throughs: Vec<serde_json::Value> = groups
        .iter()
        .map(|rows| {
            // Every game of the run, in the order he reached them: its
            // segment and the clock it ended at. What the run-through page
            // lays out, one column per run.
            let mut ordered: Vec<&db::OtherRun> = rows.clone();
            ordered.sort_by_key(|r| r.last_timer_ms.unwrap_or(r.started_at_ms));
            let segments: Vec<serde_json::Value> = ordered
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "game": r.game,
                        "ms": r.final_time_ms,
                        "cum": r.last_timer_ms,
                    })
                })
                .collect();
            serde_json::json!({
                "day": rows[0].day,
                "started_at_ms": rows.iter().map(|r| r.started_at_ms).min(),
                "games": rows.len(),
                "reached_ms": rows.iter().filter_map(|r| r.last_timer_ms).max(),
                // Reached the race's last game: finished, whatever the count
                // (Monster Party's split skipped on 2026-09-28 left nineteen
                // times and a run of the twenty).
                "finished": last_game.as_deref().is_some_and(|last| {
                    rows.iter().any(|r| r.last_timer_ms.is_some() && r.game == last)
                }),
                "segments_ms": rows.iter().filter_map(|r| r.final_time_ms).sum::<i64>(),
                // Every game of the run, in the order he reached them: its
                // segment and the clock it ended at. What the run-through page
                // lays out, one column per run.
                "segments": segments,
                // Run on the race's own date: the race itself, filed under
                // the same category as every practice run of it (the board
                // and the tracker cannot tell the two apart; the calendar
                // can). The pages label it and keep it out of the practice
                // count and the best practice run.
                "race": date.is_some_and(|d| rows[0].day == d),
                "live": false,
            })
        })
        .collect();
    let mut run_throughs = run_throughs;
    // The run being run right now, if any. A marathon board of this race in
    // force says a run is on; which recorded run it is, is a separate
    // question, and "the newest" is the wrong answer until the new run has
    // filed a row: before that the newest is the PREVIOUS run, finished
    // days ago, and the page called it "in progress, 20 of 20". So the
    // newest run is the live one only when the live board has filed games
    // and that run is the board's: it started at or after the board was put
    // up, or — the bot restarted mid-run, and the newer session's "started"
    // or "board replaced" event postdates the run's first game — it is
    // unfinished and ends at the very clock the broadcast's rows reached.
    let live = live.filter(|m| run_cat(&m.category));
    // The board's run, whether or not it is still going.
    let boards_run = live.filter(|m| m.games > 0).and_then(|m| {
        let i = run_throughs.len().checked_sub(1)?;
        let r = &run_throughs[i];
        let since = r["started_at_ms"].as_i64().is_some_and(|t| t >= m.since_ms);
        let same_clock = m.reached_ms.is_some() && r["reached_ms"].as_i64() == m.reached_ms;
        (since || same_clock).then_some(i)
    });
    // In progress until its last game is filed: the board stays up after the
    // final until the stream ends, and the run is done, not in progress.
    let run_done = boards_run.is_some_and(|i| run_throughs[i]["finished"] == true);
    let live_run = boards_run.filter(|_| !run_done);
    if let Some(i) = live_run {
        run_throughs[i]["live"] = serde_json::Value::Bool(true);
    }
    serde_json::json!({
        "race": rosters.event_name(event),
        "url": url,
        "date": date,
        // The race is run: today is past its date, and everything in this
        // block is as of race day (see above).
        "over": over,
        "games": games,
        "run_throughs": run_throughs,
        // The race board in force, if any: the games its broadcast has
        // filed, the clock at the last of them and when it went up, and
        // whether one of `run_throughs` is that run (`run_live`). False with
        // the board up means the run is starting and has filed nothing.
        "live": live.map(|m| serde_json::json!({
            "category": m.category,
            "games": m.games,
            "reached_ms": m.reached_ms,
            "since_ms": m.since_ms,
            "run_live": live_run.is_some(),
            "run_done": run_done,
        })),
    })
}

pub async fn run(cfg: Config, json: bool, api_dir: Option<&Path>) -> Result<()> {
    let pool = db::open(&cfg.database.path).await?;
    let (game, category) = app::load_game(&pool, &cfg).await?;
    if let Some(dir) = api_dir {
        let opts = api::Options::from_config(&cfg);
        let today = db::local_today(&pool).await?;
        let feed = api::build(&pool, &game, &category, &opts, &today, util::unix_ms()).await?;
        let w = api::write(&feed, dir)?;
        println!(
            "wrote {} files ({} bytes) to {}: {} days, {} closed, today {}",
            w.files,
            w.bytes,
            dir.display(),
            feed.days.len(),
            feed.days.iter().filter(|d| d.closed).count(),
            today,
        );
        return Ok(());
    }
    let summaries = db::summaries(&pool).await?;
    // Every run of every OTHER game, once: the practice-day cards and the
    // race page both read it.
    let other_runs = db::other_runs(&pool, &game, &category).await?;
    let practice = practice_categories(&cfg);
    let today = db::today_stats(&pool, &game, &category, util::local_day_start_ms()).await?;
    // Every run and every split, for the site's per-day log.
    let all_runs = db::runs_since(&pool, &game, &category, 0).await?;
    let mut splits_by_run = serde_json::Map::new();
    for (run_id, split) in db::splits_since(&pool, &game, &category, 0).await? {
        splits_by_run
            .entry(run_id.to_string())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()))
            .as_array_mut()
            .unwrap()
            .push(serde_json::to_value(&split)?);
    }
    let daily = db::daily_stats(&pool, &game, &category).await?;
    // Every session: the site needs tags and capture health per day. Its
    // attempts, finishes and best are this game's, so a broadcast that also
    // recorded other games (a marathon day) still reads as what it did for
    // the game this page is about.
    let sessions = db::recent_sessions(&pool, &game, &category, 100_000).await?;
    // The whole JSON is embedded in a public page: a session's label is a
    // channel name for live capture but a local file path for source =
    // "file", which has no business being published.
    let public_sessions: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let mut v = serde_json::to_value(s).unwrap_or_default();
            if let Some(o) = v.as_object_mut() {
                o.remove("label");
                // A VOD id names the channel as surely as the label does;
                // the page and the feed name the game only, until the owner
                // says otherwise.
                if !cfg.game.public_vod_links {
                    o.remove("vod_id");
                    o.remove("vod_created_at_ms");
                }
            }
            v
        })
        .collect();
    let recent = db::recent_runs(&pool, &game, &category, 15).await?;
    let brief = db::runs_brief(&pool, &game, &category).await?;
    let acts = cfg.game.act_list();
    let deaths = stats::death_chart(&brief, &acts);
    let survival = stats::survival(&brief, &acts);
    let pbs = stats::pb_history(&brief);
    let streaks = stats::streaks(&brief);
    let golds = db::golds(&pool, &game, &category).await?;

    if json {
        // What the pane last read, with the game canonicalised before it is
        // shown to a person.
        //
        // The tracker now writes the canonical name onto the title event
        // itself and `now_playing` prefers it, so this is the fallback for
        // events written before it did — and for a board named on no pass at
        // all, where it will fail too and the raw reading stands.
        //
        // The stored title event is the RAW header —
        // that is where "Kiown in Night Mayor World" comes from, and the
        // twenty-one spellings of Double Dragon II. The tracker already
        // folds those onto canonical names; the page was not getting the
        // benefit and published the damaged reading. Falls back to the raw
        // text when nothing on the shipped rosters fits, which is the
        // honest answer: better a damaged name than a confident wrong one.
        let mut now = db::now_playing(&pool).await?;
        if let Some(raw) = now.game.as_deref() {
            now.game = Some(now_name(raw, &game));
        }
        // Every finished run, oldest first — the site's finish-times chart.
        let finishes: Vec<serde_json::Value> = brief
            .iter()
            .filter(|r| r.finished)
            .map(|r| {
                serde_json::json!({
                    "attempt_number": r.attempt_number,
                    "ls_attempt": r.ls_attempt,
                    "started_at_ms": r.started_at_ms,
                    "final_time_ms": r.final_time_ms,
                })
            })
            .collect();
        let mut references: Vec<serde_json::Value> = cfg
            .game
            .references
            .iter()
            .filter_map(|r| {
                r.ms()
                    .map(|ms| serde_json::json!({"label": r.label, "ms": ms}))
            })
            .collect();
        // Reference times read off the layout itself replace the configured
        // ones of the same name — the streamer keeps them current, we don't.
        for (key, label) in [("ls_wr_ms", "WR"), ("ls_pb_ms", "Lifetime PB")] {
            if let Some(ms) = db::get_setting(&pool, key)
                .await?
                .and_then(|s| s.parse::<i64>().ok())
            {
                references.retain(|r| r["label"] != label);
                references.push(serde_json::json!({"label": label, "ms": ms}));
            }
        }
        // The seasons, oldest first: the one tracking began in, then one
        // per configured start. Each carries what starts over with his
        // splits file: the record progression, the golds and the time to
        // beat from before the bot could see (the first season's configured
        // baseline, or a season best read off the layout during the season
        // it is listed under).
        let stored_best = db::get_setting(&pool, "ls_season_best_ms")
            .await?
            .and_then(|s| s.parse::<i64>().ok());
        let stored_at = db::get_setting(&pool, db::SEASON_BEST_AT_KEY)
            .await?
            .and_then(|s| s.parse::<i64>().ok());
        let stored_sob = db::get_setting(&pool, "ls_sob_ms")
            .await?
            .and_then(|s| s.parse::<i64>().ok());
        let stored_sob_at = db::get_setting(&pool, db::SOB_AT_KEY)
            .await?
            .and_then(|s| s.parse::<i64>().ok());
        let spans = season_spans(&cfg.game.season_starts_ms(), util::unix_ms());
        let mut seasons = Vec::new();
        for (i, (from, until)) in spans.iter().copied().enumerate() {
            let runs: Vec<stats::RunBrief> = brief
                .iter()
                .filter(|r| r.started_at_ms >= from && r.started_at_ms < until)
                .cloned()
                .collect();
            let baseline = season_baseline(
                i,
                (from, until),
                stored_best,
                stored_at,
                cfg.game.baseline_best_ms(),
            );
            seasons.push(serde_json::json!({
                "index": i,
                // Null for the first season: it began before tracking did.
                "start_ms": (i > 0).then_some(from),
                "end_ms": (until != i64::MAX).then_some(until),
                "first_run_ms": runs.first().map(|r| r.started_at_ms),
                "last_run_ms": runs.last().map(|r| r.started_at_ms),
                "attempts": runs.len(),
                "finished": runs.iter().filter(|r| r.finished).count(),
                "best_ms": runs.iter().filter(|r| r.finished).filter_map(|r| r.final_time_ms).min(),
                "baseline_best_ms": baseline,
                "pb_history": stats::pb_history(&runs),
                "golds": db::golds_between(&pool, &game, &category, from, until).await?,
                // The rest of what the page shows about the tracked game, of this
                // season's runs: the page swaps them in with the season on show,
                // so its attempt tiles, death chart and survival funnel are of
                // the same runs as its records.
                "streaks": stats::streaks(&runs),
                "death_chart": stats::death_chart(&runs, &acts),
                "survival": stats::survival(&runs, &acts),
                // His sum of best read off the layout, under the season it was
                // read in (see `sob_season`).
                "ls_sob_ms": stored_sob.filter(|_| sob_season(stored_sob_at, &spans) == Some(i)),
            }));
        }
        let current_baseline = seasons.last().and_then(|s| s["baseline_best_ms"].as_i64());
        let doc = serde_json::json!({
            "generated_at_ms": util::unix_ms(),
            "current_game": game,
            "current_category": category,
            "record_label": cfg.game.record_label,
            "references": references,
            // The layout's own season best outranks the configured baseline:
            // it is what his comparison column actually shows.
            // Of the season in force: with `game.seasons` configured, a
            // reading or a baseline from an earlier season is not it.
            "baseline_best_ms": current_baseline,
            "seasons": seasons,
            "ls_pb_ms": db::get_setting(&pool, "ls_pb_ms")
                .await?
                .and_then(|s| s.parse::<i64>().ok()),
            "ls_sob_ms": db::get_setting(&pool, "ls_sob_ms")
                .await?
                .and_then(|s| s.parse::<i64>().ok()),
            "summaries": summaries,
            // The twenty games of the Big 20 race, in race order, each with
            // whatever this database holds for it. Present whether or not he
            // has practised any of them: a prep page's job is to show what
            // is left as much as what is done.
            "big20": big20_prep(
                &summaries,
                &other_runs,
                &cfg,
                now.marathon.as_ref(),
                &db::local_today(&pool).await?,
            ),
            // What the pane last saw, whatever game it was. The page leads
            // with this rather than with the tracked game, because on a
            // Big 20 day the tracked game is not what is happening.
            "now": now,
            // The channel, so the live panel can link to the stream it is
            // reading.
            //
            // This NAMES THE STREAMER, which the page and the feed had
            // deliberately not done. The owner asked for the link, so the
            // decision is made and this is unconditional rather than a
            // flag — but it is deliberately NOT wired to
            // `public_vod_links`, which stays off. That flag publishes a
            // deep link to the moment of every individual run, which is a
            // much larger disclosure than naming the channel, and the two
            // should not ride together just because both mention Twitch.
            "channel": cfg.stream.channel,
            // Every other game, grouped back into the broadcasts it was
            // played in. The page pivots this both ways: by event, and by
            // game across events.
            "other_events": other_events(
                &other_runs,
                &roster::Rosters::bundled().unwrap_or_default(),
                &practice.iter().map(String::as_str).collect::<Vec<_>>(),
            ),
            // The other games with enough evidence for a page and a row in
            // the index's table, each with the categories listed for it
            // (see `listed_games`). The pages, the table and the game count
            // are built from this; the runs of the rest stay in the report.
            "listed_games": listed_games(
                &other_runs,
                &roster::bundled_all(),
                &practice.iter().map(String::as_str).collect::<Vec<_>>(),
            ),
            "today": today,
            "runs": all_runs,
            "splits_by_run": splits_by_run,
            "daily": daily,
            "sessions": public_sessions,
            // Days are the streamer's, not the reader's: the browser must not
            // re-derive them in its own timezone or a reader abroad sees a
            // broadcast split across two chips that the rest of the page
            // counts as one.
            "day_offset_minutes": util::local_utc_offset_minutes(),
            "death_chart": deaths,
            "survival": survival,
            "acts": cfg.game.acts,
            "golds": golds,
            "pb_history": pbs,
            "streaks": streaks,
            "finishes": finishes,
            "recent_runs": recent,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }

    println!("Currently tracking: {game} [{category}]\n");

    if summaries.is_empty() {
        println!("No runs recorded yet.");
        return Ok(());
    }

    println!("Personal bests:");
    for s in &summaries {
        println!(
            "  {} [{}] — best {}, {}/{} finished",
            s.game,
            s.category,
            s.best_ms.map(format_ms).unwrap_or_else(|| "—".into()),
            s.finished,
            s.attempts,
        );
    }

    println!("\nBy day ({game} [{category}]):");
    for d in &daily {
        println!(
            "  {}  {:>3} attempts, {:>2} finished, {:>3} resets{}",
            d.day,
            d.attempts,
            d.finished,
            d.resets,
            match d.best_ms {
                Some(b) => format!(", best {}", format_ms(b)),
                None => String::new(),
            }
        );
    }

    if !deaths.is_empty() {
        println!(
            "\nWhere runs die ({} resets):",
            streaks.attempts - streaks.finished
        );
        let max = deaths.iter().map(|d| d.deaths).max().unwrap_or(1).max(1);
        for d in &deaths {
            let bar = "#".repeat(((d.deaths * 30) / max) as usize);
            println!("  {:<8} {:>4}  {:>5.1}%  {bar}", d.label, d.deaths, d.pct);
        }
    }
    if !survival.is_empty() {
        let parts: Vec<String> = survival
            .iter()
            .map(|s| format!("{} {:.0}%", s.label, s.pct))
            .collect();
        println!("\nSurvival past each act: {}", parts.join(" | "));
    }
    if !golds.is_empty() {
        println!("\nGold segments:");
        for g in &golds {
            println!(
                "  {:<8} {}  ({} samples)",
                g.act_name,
                format_ms(g.gold_ms),
                g.samples
            );
        }
        if golds.len() == cfg.game.acts.len() && !cfg.game.acts.is_empty() {
            let sum: i64 = golds.iter().map(|g| g.gold_ms).sum();
            println!("  Sum of best: {}", format_ms(sum));
        }
    }
    if !pbs.is_empty() {
        println!("\nPB progression:");
        for p in &pbs {
            println!(
                "  {}  {}  (attempt #{})",
                util::date_of_ms(p.at_ms),
                format_ms(p.time_ms),
                p.attempt_number
            );
        }
    }
    println!(
        "\nGrind: {} attempts for {} finishes{}; longest reset streak {}, current {}",
        streaks.attempts,
        streaks.finished,
        match streaks.attempts_per_finish {
            Some(a) => format!(" ({a:.1} attempts/finish)"),
            None => String::new(),
        },
        streaks.longest_reset_streak,
        streaks.current_reset_streak,
    );

    if !sessions.is_empty() {
        println!("\nSessions:");
        for s in &sessions {
            let dur = match s.ended_at_ms {
                Some(end) => {
                    let mins = (end - s.started_at_ms).max(0) / 60_000;
                    format!("{}h{:02}m", mins / 60, mins % 60)
                }
                None => "live".to_string(),
            };
            println!(
                "  #{:<3} {}  {:>6}  {:>3} attempts, {:>2} finished{}  ({})",
                s.id,
                util::datetime_of_ms(s.started_at_ms),
                dur,
                s.attempts,
                s.finished,
                match s.best_ms {
                    Some(b) => format!(", best {}", format_ms(b)),
                    None => String::new(),
                },
                s.source,
            );
        }
    }

    println!(
        "\nToday ({game} [{category}]): {} attempts, {} finished, {} resets{}",
        today.attempts,
        today.finished,
        today.resets,
        match today.best_ms {
            Some(b) => format!(", best {}", format_ms(b)),
            None => String::new(),
        }
    );

    println!("\nRecent runs:");
    for r in &recent {
        let outcome = match r.final_time_ms {
            Some(ms) => format_ms(ms),
            None => format!(
                "reset @ {} ({})",
                r.last_timer_ms.map(format_ms).unwrap_or_else(|| "?".into()),
                r.reset_reason.as_deref().unwrap_or("?")
            ),
        };
        println!(
            "  #{:<4} {}  {} [{}]  {}",
            r.attempt_number,
            util::datetime_of_ms(r.started_at_ms),
            r.game,
            r.category,
            outcome,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(session: i64, game: &str, ms: i64) -> db::OtherRun {
        db::OtherRun {
            game: game.into(),
            category: "Arcathlon".into(),
            started_at_ms: 1_000 + session * 100 + ms / 1000,
            final_time_ms: Some(ms),
            outcome: "finished".into(),
            attempt_number: 1,
            last_timer_ms: Some(ms),
            ls_attempt: None,
            session,
            tag: Some("Arcathlon".into()),
            day: "2026-08-28".into(),
        }
    }

    /// The games of an event as they really ran: one after another, each
    /// starting where the previous one ended, so that the event's total fits
    /// the time it took.
    fn back_to_back(mut runs: Vec<db::OtherRun>) -> Vec<db::OtherRun> {
        let mut at = 1_000_000;
        for r in &mut runs {
            r.started_at_ms = at;
            at += r.final_time_ms.unwrap_or(30_000) + 20_000;
        }
        runs
    }

    /// The board of the FIRST event titles itself "Arcathlon" with no
    /// number, exactly as a randomized draw does, so the session tag
    /// cannot tell them apart and the games have to. Ten games that all
    /// belong to one roster are that event; ten drawn from across the
    /// pool are a random draw.
    #[test]
    fn an_event_is_named_by_its_games_not_by_its_tag() {
        let r = roster::Rosters::bundled().expect("the bundled rosters parse");

        // Event #1 as his board lists it, tagged only "Arcathlon".
        let one: Vec<db::OtherRun> = [
            "Batman",
            "Castlevania",
            "Ninja Gaiden",
            "Ninja Gaiden II",
            "Ninja Gaiden III",
            "Super Mario Bros",
            "Super Mario Bros 2",
            "Super Mario Bros 3",
            "Zelda",
            "Zelda II",
        ]
        .iter()
        .enumerate()
        .map(|(i, g)| run(1, g, 600_000 + i as i64 * 1000))
        .collect();

        // A draw crossing several events, tagged the same way.
        let rando: Vec<db::OtherRun> = [
            "Astyanax",
            "King Kong 2",
            "Super Mario Bros 3",
            "Batman: ROTJ",
            "Kabuki Quantum Fighter",
            "Hebereke",
            "Batman",
            "Super Mario Bros 2",
            "Metal Storm",
            "Chip N Dale",
        ]
        .iter()
        .enumerate()
        .map(|(i, g)| run(2, g, 700_000 + i as i64 * 1000))
        .collect();

        let mut runs = one;
        runs.extend(rando);
        let out = other_events(&back_to_back(runs), &r, &["Other"]);
        assert_eq!(out.len(), 2, "one event per session");

        // Newest first: session 2 leads.
        assert_eq!(out[0]["label"], "Randomized Arcathlon");
        assert_eq!(out[0]["randomized"], true);
        assert_eq!(out[1]["label"], "Arcathlon #1");
        assert_eq!(out[1]["randomized"], false);
        assert_eq!(out[1]["games"].as_array().unwrap().len(), 10);
        // The total is the sum of what the board timed, not a wall clock.
        assert_eq!(
            out[1]["total_ms"].as_i64().unwrap(),
            (0..10).map(|i| 600_000 + i * 1000).sum::<i64>()
        );
    }

    /// Twitch cut 2026-07-23 in two over a 39-second drop, so one Arcathlon
    /// #4 arrived as a nine-game session and a one-game session and the page
    /// showed a spurious "Astyanax" event beside an incomplete #4. Adjacent
    /// same-day, same-tag sessions rejoin.
    #[test]
    fn a_broadcast_split_across_two_vods_is_one_event() {
        let r = roster::Rosters::bundled().unwrap();
        let nine = [
            "Castlevania II",
            "Cowboy Kid",
            "Goonies II",
            "Hebereke",
            "Little Samson",
            "Panic Restaurant",
            "Shadowgate",
            "Solstice",
            "TMNT III",
        ];
        let mut runs: Vec<db::OtherRun> = nine
            .iter()
            .enumerate()
            .map(|(i, g)| run(1, g, 600_000 + i as i64 * 1000))
            .collect();
        runs.push(run(2, "Astyanax", 1_399_000)); // the tail VOD

        let out = other_events(&runs, &r, &["Other"]);
        assert_eq!(out.len(), 1, "one broadcast, not two");
        assert_eq!(out[0]["label"], "Arcathlon #4");
        assert_eq!(out[0]["games"].as_array().unwrap().len(), 10);
        assert_eq!(out[0]["randomized"], false);
    }

    /// The join must never fuse two genuine events. An Arcathlon is ten
    /// DISTINCT games, so a repeated name is proof the two halves are not
    /// one broadcast — which is the whole safety of the rule.
    #[test]
    fn sessions_sharing_a_game_are_never_joined() {
        let r = roster::Rosters::bundled().unwrap();
        // Two same-day, same-tag sessions that both hold Batman.
        let runs = vec![
            run(1, "Batman", 700_000),
            run(1, "Castlevania", 800_000),
            run(2, "Batman", 710_000),
            run(2, "Zelda", 900_000),
        ];
        let out = other_events(&runs, &r, &["Other"]);
        assert_eq!(out.len(), 2, "a shared game keeps them apart");
    }

    /// A tagless session joins nothing: without a tag there is no evidence
    /// the two halves belong together, and two practice sessions on one day
    /// are not a marathon.
    #[test]
    fn untagged_sessions_are_never_joined() {
        let r = roster::Rosters::bundled().unwrap();
        let mut a = run(1, "Solstice", 600_000);
        let mut b = run(2, "Hebereke", 700_000);
        a.tag = None;
        b.tag = None;
        let out = other_events(&[a, b], &r, &["Other"]);
        assert_eq!(out.len(), 2);
    }

    /// A day spent on one game is not a marathon and must not be named
    /// after an event it has nothing to do with.
    #[test]
    fn a_single_game_session_is_itself() {
        let r = roster::Rosters::bundled().unwrap();
        let out = other_events(&[run(9, "Die Hard (NES)", 142_000)], &r, &["Other"]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["label"], "Die Hard (NES)");
        assert_eq!(out[0]["randomized"], false);
    }

    /// Without rosters nothing can be identified, and every marathon has
    /// to read as a draw rather than as a wrong event.
    #[test]
    fn no_rosters_means_no_event_is_claimed() {
        let none = roster::Rosters::default();
        let runs: Vec<db::OtherRun> = ["Batman", "Castlevania", "Zelda"]
            .iter()
            .map(|g| run(1, g, 600_000))
            .collect();
        let out = other_events(&runs, &none, &["Other"]);
        assert_eq!(out[0]["label"], "Randomized Arcathlon");
        assert_eq!(out[0]["randomized"], true);
    }

    /// A day of Big 20 practice is several games and many attempts in one
    /// session, which is the SAME SHAPE a randomized marathon arrives in.
    /// Taken for an event it is published as "Randomized Arcathlon" — a
    /// marathon that never happened, on the page and in the feed — with a
    /// total that is the sum of whichever attempts he happened to finish.
    /// The category is what tells them apart.
    #[test]
    fn a_practice_day_is_not_a_marathon_however_many_games_it_holds() {
        let r = roster::Rosters::bundled().unwrap();
        let practice = |game: &'static str, ms: Option<i64>| db::OtherRun {
            category: "Other".into(),
            final_time_ms: ms,
            outcome: if ms.is_some() { "finished" } else { "reset" }.into(),
            tag: None,
            ..run(7, game, 0)
        };
        let out = other_events(
            &[
                practice("Die Hard", Some(142_000)),
                practice("Die Hard", None),
                practice("Die Hard", Some(121_000)),
                practice("Kid Klown in Night Mayor World", None),
            ],
            &r,
            &["Other"],
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["label"], "Die Hard, Kid Klown in Night Mayor World");
        assert_eq!(out[0]["practice"], true);
        assert_eq!(out[0]["randomized"], false, "not a draw of anything");
        assert!(
            out[0]["total_ms"].is_null(),
            "a practice day has no running total"
        );
        assert_eq!(out[0]["games"].as_array().unwrap().len(), 4);

        // Beyond three games the names stop being a label and become a list.
        let many: Vec<db::OtherRun> = ["Die Hard", "Jaws", "Faria", "Yoshi", "Hydlide"]
            .iter()
            .map(|g| practice(g, None))
            .collect();
        let out = other_events(&many, &r, &["Other"]);
        assert_eq!(out[0]["label"], "5 games");
        assert_eq!(out[0]["practice"], true);

        // And a real marathon is untouched: its runs are not in that
        // category, so it identifies exactly as it did before.
        let arca: Vec<db::OtherRun> = ["Batman", "Castlevania", "Zelda"]
            .iter()
            .map(|g| run(1, g, 600_000))
            .collect();
        let out = other_events(&back_to_back(arca), &r, &["Other"]);
        assert_eq!(out[0]["practice"], false);
        assert!(out[0]["total_ms"].is_number());
    }

    /// A game gets a page and a row only with evidence that it is one: on a
    /// roster under that name, a marathon finish, or finishes on two days.
    /// These are the strings the live site published pages for in November.
    #[test]
    fn a_game_is_listed_only_with_evidence_that_it_is_one() {
        let rosters = roster::bundled_all();
        let row = |game: &str, cat: &str, day: &str, finished: bool| db::OtherRun {
            game: game.into(),
            category: cat.into(),
            outcome: if finished { "finished" } else { "reset" }.into(),
            final_time_ms: finished.then_some(600_000),
            day: day.into(),
            tag: None,
            ..run(1, "x", 0)
        };
        let mut runs = Vec::new();
        // A left-clipped header: two dozen attempts, one evening, no finish.
        for _ in 0..24 {
            runs.push(row("te Mano s Za if Dashl", "Celuxe", "2026-10-27", false));
        }
        // One lucky finish under a damaged name, once.
        runs.push(row("Kus Icarus", "Other", "2026-11-16", true));
        // The marathon's running total filed as a game: many "finishes".
        for d in ["2026-11-12", "2026-11-23"] {
            runs.push(row("Arcathlon", "10 games", d, true));
        }
        // A real free game: finishes on two days, under a good category and
        // a few damaged ones read once.
        runs.push(row("Kid Icarus", "Any%", "2026-11-03", true));
        runs.push(row("Kid Icarus", "Any%", "2026-11-06", true));
        runs.push(row("Kid Icarus", "Any% c", "2026-11-06", true));
        runs.push(row("Kid Icarus", "Any %o", "2026-11-06", false));
        // A one-off Arcathlon game: one finish, filed by the board import.
        runs.push(row("Hammerin' Harry", "Arcathlon", "2026-07-20", true));
        // A race game practised on one day only, under the race's category.
        runs.push(row("Hydlide", "Big 20 #23", "2026-09-08", false));
        // A real game played on one evening only: not yet.
        for _ in 0..4 {
            runs.push(row("Crystalis", "Any% No Wild Warp", "2026-10-16", true));
        }
        let out = listed_games(&runs, &rosters, &["Other", "Big 20 #23"]);
        let names: Vec<&str> = out.keys().map(String::as_str).collect();
        assert_eq!(names, ["Hammerin' Harry", "Hydlide", "Kid Icarus"]);
        assert_eq!(out["Kid Icarus"], serde_json::json!(["Any%"]));
        assert_eq!(out["Hydlide"], serde_json::json!(["Big 20 #23"]));

        // A listed game whose every category is a one-off reading keeps its
        // most-attempted one rather than a page with no row.
        let runs = vec![
            row("Moon Crystal", "Any 21", "2026-10-29", false),
            row("Moon Crystal", "Anys", "2026-10-29", false),
            row("Moon Crystal", "Anys", "2026-10-29", false),
        ];
        let out = listed_games(&runs, &rosters, &["Other", "Big 20 #23"]);
        assert_eq!(out["Moon Crystal"], serde_json::json!(["Anys"]));
    }

    fn summary(
        game: &str,
        category: &str,
        attempts: i64,
        finished: i64,
        best: i64,
    ) -> db::GameSummary {
        db::GameSummary {
            game: game.into(),
            category: category.into(),
            best_ms: (finished > 0).then_some(best),
            finished,
            attempts,
            first_at_ms: Some(1_780_000_000_000),
            last_at_ms: Some(1_787_000_000_000),
        }
    }

    /// Practice for the race and an appearance in a marathon are different
    /// things and are counted apart. This is where the first version was
    /// wrong: it asked the CONFIG which categories were marathons, and
    /// `mode = "board"` is not enabled in the deployment, so the answer was
    /// "none" and Jaws' five Arcathlon completions read as five practice
    /// The page's projection, trend and day log are computed from each
    /// game's own attempts, so the block carries them: every practice run
    /// of the game, oldest first, folded through the roster like the
    /// summaries are — and never a marathon row, which is not practice.
    #[test]
    fn big20_prep_carries_each_games_attempts_oldest_first() {
        let cfg = Config::for_test_with_min_final(660_000);
        let at = |game: &'static str, t: i64, ms: Option<i64>| db::OtherRun {
            category: "Big 20 #23".into(),
            started_at_ms: t,
            final_time_ms: ms,
            outcome: if ms.is_some() { "finished" } else { "reset" }.into(),
            last_timer_ms: ms.or(Some(40_000)),
            attempt_number: 1,
            tag: None,
            day: "2026-09-16".into(),
            ..run(7, game, 0)
        };
        let out = big20_prep(
            &[],
            &[
                at("Die Hard", 3_000, Some(121_000)),
                at("Die Hard", 1_000, None),
                // Read off a damaged board: this race's Jaws all the same.
                at("aws", 2_000, Some(400_000)),
                // A marathon completion of Jaws is not practice for it.
                db::OtherRun {
                    day: "2026-07-04".into(),
                    ..run(3, "Jaws", 420_000)
                },
            ],
            &cfg,
            None,
            "2026-09-30",
        );
        let by = |name: &str| {
            out["games"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["game"] == name)
                .unwrap()
                .clone()
        };
        let dh = by("Die Hard");
        let log = dh["runs"].as_array().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0]["t"], 1_000, "oldest first");
        assert_eq!(log[0]["o"], "reset");
        assert_eq!(log[0]["at"], 40_000, "how far a reset got");
        assert_eq!(log[1]["ms"], 121_000);
        assert_eq!(log[1]["day"], "2026-09-16");
        let jaws = by("Jaws");
        assert_eq!(
            jaws["runs"].as_array().unwrap().len(),
            1,
            "the damaged spelling is folded in; the Arcathlon row is not"
        );
        assert!(by("Hydlide")["runs"].as_array().unwrap().is_empty());
    }

    /// attempts with a perfect finish rate. The categories runs are FILED
    /// under are what decides.
    #[test]
    fn big20_prep_counts_practice_apart_from_a_marathon_appearance() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.other_category = "Other".into();
        let out = big20_prep(
            &[
                // His practice for the race.
                summary("Die Hard", "Other", 10, 5, 121_400),
                // The same game read off a damaged board, which the roster
                // folds onto the race's name rather than leaving as a game
                // of its own.
                summary("aws", "Other", 3, 1, 400_000),
                // A full run of the race: Die Hard, under race conditions.
                summary("Die Hard", "Big 20 #23 run", 1, 1, 142_000),
                // A marathon completion of a game that is also in the race.
                summary("Jaws", "Arcathlon", 5, 5, 420_000),
                // Nothing to do with this race.
                summary("Ninja Gaiden (NES)", "Any%", 3137, 41, 695_100),
            ],
            // The full run's segments as the board tracker filed them: Die
            // Hard, then Pac-Mania from the NEXT session (the bot restarted
            // in the middle of the run; the marathon clock kept rising, so
            // it is the same run). Then Die Hard again with the clock back
            // near zero: a second run of the race.
            &[
                db::OtherRun {
                    category: "Big 20 #23 run".into(),
                    final_time_ms: Some(142_000),
                    last_timer_ms: Some(142_000),
                    tag: None,
                    day: "2026-09-17".into(),
                    ..run(5, "Die Hard", 142_000)
                },
                db::OtherRun {
                    category: "Big 20 #23 run".into(),
                    final_time_ms: Some(200_000),
                    last_timer_ms: Some(342_000),
                    tag: None,
                    day: "2026-09-17".into(),
                    ..run(6, "Pac-Mania", 200_000)
                },
                // Filed late — after Pac-Mania, though it ended earlier on
                // the clock. The clock going backwards is not a new run.
                db::OtherRun {
                    category: "Big 20 #23 run".into(),
                    final_time_ms: Some(120_000),
                    last_timer_ms: Some(300_000),
                    tag: None,
                    day: "2026-09-17".into(),
                    ..run(7, "Crisis Force", 120_000)
                },
                db::OtherRun {
                    category: "Big 20 #23 run".into(),
                    final_time_ms: Some(130_000),
                    last_timer_ms: Some(130_000),
                    tag: None,
                    day: "2026-09-17".into(),
                    ..run(7, "Die Hard", 130_000)
                },
            ],
            &cfg,
            None,
            "2026-09-30",
        );
        let by = |name: &str| {
            out["games"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["game"] == name)
                .unwrap()
                .clone()
        };
        let dh = by("Die Hard");
        assert_eq!(dh["n"], 1, "first in the race order");
        assert_eq!(dh["goal"], "Any% Beginner");
        assert_eq!(dh["attempts"], 10);
        assert_eq!(dh["best_ms"], 121_400);
        assert!(dh["marathon_ms"].is_null());
        // Practice and the full runs as one pool, beside the practice-only
        // figures.
        assert_eq!(dh["all_best_ms"], 121_400);
        assert_eq!(
            dh["all_attempts"], 11,
            "ten attempts and the full run's segment"
        );
        let log = dh["runs"].as_array().unwrap();
        assert_eq!(log.iter().filter(|r| r["run"] == true).count(), 2);
        assert!(
            log.windows(2)
                .all(|w| w[0]["t"].as_i64() <= w[1]["t"].as_i64()),
            "oldest first"
        );

        let dh = by("Die Hard");
        assert_eq!(dh["run_ms"], 142_000, "his best inside a full run");
        assert_eq!(dh["run_count"], 1);
        assert!(dh["marathon_ms"].is_null(), "a full run is not a marathon");
        let rt = out["run_throughs"].as_array().unwrap();
        assert_eq!(
            rt.len(),
            2,
            "a run spans the restart and a late-filed row; a fresh first game starts another"
        );
        assert_eq!(rt[0]["games"], 3);
        assert_eq!(rt[0]["reached_ms"], 342_000);
        assert_eq!(rt[0]["segments"][0]["game"], "Die Hard");
        assert_eq!(rt[0]["segments"][0]["ms"], 142_000);
        assert_eq!(
            rt[0]["segments"][1]["game"], "Crisis Force",
            "in clock order, not filing order"
        );
        assert_eq!(rt[0]["segments"][2]["game"], "Pac-Mania");
        assert_eq!(rt[0]["segments"][2]["cum"], 342_000);
        assert_eq!(rt[1]["games"], 1);
        assert_eq!(rt[1]["reached_ms"], 130_000);
        let jaws = by("Jaws");
        assert_eq!(
            jaws["attempts"], 3,
            "the damaged spelling is folded in; the Arcathlon row is not"
        );
        assert_eq!(jaws["best_ms"], 400_000);
        assert_eq!(
            jaws["marathon_ms"], 420_000,
            "his marathon time, kept apart"
        );

        // A game he has never touched is still listed, with nothing in it.
        let untouched = by("Moon Crystal");
        assert_eq!(untouched["attempts"], 0);
        assert!(untouched["best_ms"].is_null());
        assert!(untouched["last_at_ms"].is_null());
        assert_eq!(out["games"].as_array().unwrap().len(), 20);
    }
    /// His full runs of the race are a board tracked by its rows under a
    /// category of its own, and six of the twenty are Arcathlon games:
    /// identified against the Arcathlon rosters they would come out a
    /// randomized draw. The category is the label, and the total is real.
    #[test]
    fn a_run_of_the_race_is_labelled_by_its_category_and_not_identified() {
        let r = roster::Rosters::bundled().unwrap();
        let race = |game: &'static str, ms: i64| db::OtherRun {
            category: "Big 20 #23 run".into(),
            tag: None,
            ..run(9, game, ms)
        };
        let out = other_events(
            &back_to_back(vec![
                race("Die Hard", 142_000),
                race("Pac-Mania", 446_000),
                race("Double Dragon II: The Revenge", 1_749_000),
            ]),
            &r,
            &["Other", "Big 20 #23"],
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["label"], "Big 20 #23 run");
        assert_eq!(out[0]["randomized"], false);
        assert_eq!(out[0]["practice"], false);
        assert_eq!(out[0]["total_ms"], 142_000 + 446_000 + 1_749_000);
    }

    /// A session of other games on his own splits, filed under whatever the
    /// pane's category line read, is practice: labelled by its games, never
    /// by that category, and with no total. On the live page these were
    /// events called "NISC Glitchless f", "Ghite nless" and "Other".
    #[test]
    fn a_session_of_free_play_is_practice_whatever_its_category_reads() {
        let r = roster::Rosters::bundled().unwrap();
        let play = |game: &'static str, cat: &'static str, ms: Option<i64>| db::OtherRun {
            category: cat.into(),
            final_time_ms: ms,
            outcome: if ms.is_some() { "finished" } else { "reset" }.into(),
            tag: None,
            ..run(4, game, 0)
        };
        let out = other_events(
            &back_to_back(vec![
                play("Fester's Quest", "NISC Glitchless f", Some(2_400_000)),
                play("Fester's Quest", "NTSC Glitchless", None),
                play("Kid Icarus", "Any%", Some(1_800_000)),
            ]),
            &r,
            &["Other", "Big 20 #23"],
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["label"], "Fester's Quest, Kid Icarus");
        assert_eq!(out[0]["practice"], true);
        assert_eq!(out[0]["randomized"], false);
        assert!(out[0]["total_ms"].is_null());
    }

    /// A total the rows cannot add up to is no total: an event's games run
    /// one after another, so their sum fits between the first start and the
    /// last end. 2026-11-23 filed 352 overlapping "finishes" of one marathon
    /// clock, and the page printed a 1014-hour event.
    #[test]
    fn rows_that_overlap_have_no_total() {
        let r = roster::Rosters::bundled().unwrap();
        // Ten readings of one running clock, a few seconds apart, each
        // taken for a finish.
        let overlapping: Vec<db::OtherRun> = (0..10)
            .map(|i| db::OtherRun {
                started_at_ms: 1_000_000 + i * 5_000,
                ..run(3, "Batman", 3_600_000 + i * 60_000)
            })
            .collect();
        let out = other_events(&overlapping, &r, &["Other"]);
        assert_eq!(out[0]["practice"], false);
        assert!(out[0]["total_ms"].is_null(), "{}", out[0]["total_ms"]);

        // A full run of the race counts its own games, not the practice
        // attempts the same session holds beside them.
        let race = |game: &'static str, cat: &'static str, ms: i64| db::OtherRun {
            category: cat.into(),
            tag: None,
            ..run(9, game, ms)
        };
        let out = other_events(
            &back_to_back(vec![
                race("Die Hard", "Big 20 #23", 150_000),
                race("Die Hard", "Big 20 #23 run", 142_000),
                race("Pac-Mania", "Big 20 #23 run", 446_000),
            ]),
            &r,
            &["Other", "Big 20 #23"],
        );
        assert_eq!(out[0]["label"], "Big 20 #23 run");
        assert_eq!(out[0]["practice"], false);
        assert_eq!(out[0]["total_ms"], 142_000 + 446_000);
    }

    /// A row filed without a cumulative (its column never read) says
    /// nothing about where a run starts: it joins the run in progress.
    #[test]
    fn a_row_without_a_cumulative_does_not_start_a_run() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.other_category = "Other".into();
        let race = |game: &'static str, at: i64, seg: i64, cum: Option<i64>| db::OtherRun {
            category: "Big 20 #23 run".into(),
            started_at_ms: at,
            final_time_ms: Some(seg),
            last_timer_ms: cum,
            tag: None,
            day: "2026-09-17".into(),
            ..run(5, game, seg)
        };
        let out = big20_prep(
            &[],
            &[
                race("Die Hard", 10_000, 142_000, Some(142_000)),
                race("Pac-Mania", 20_000, 200_000, None),
                race("Crisis Force", 30_000, 120_000, Some(462_000)),
            ],
            &cfg,
            None,
            "2026-09-30",
        );
        let rt = out["run_throughs"].as_array().unwrap();
        assert_eq!(rt.len(), 1, "{rt:?}");
        assert_eq!(rt[0]["games"], 3);
        assert_eq!(
            rt[0]["finished"], false,
            "three games, the last not reached"
        );

        // A run that reached the race's last game is finished, however many
        // of its games carry a time.
        let out = big20_prep(
            &[],
            &[
                race("Die Hard", 10_000, 142_000, Some(142_000)),
                race("Pac-Mania", 20_000, 200_000, Some(372_000)),
                race("Moon Crystal", 30_000, 782_000, Some(14_684_000)),
            ],
            &cfg,
            None,
            "2026-09-30",
        );
        let rt = out["run_throughs"].as_array().unwrap();
        assert_eq!(rt.len(), 1, "{rt:?}");
        assert_eq!(rt[0]["games"], 3);
        assert_eq!(rt[0]["finished"], true, "{rt:?}");
        assert_eq!(rt[0]["reached_ms"], 14_684_000);
    }

    /// Once the race's date has passed the block is as of race day: a run
    /// filed after it (2026-11-24, an Arcathlon board taken for the race's)
    /// is not a run of the twenty, and an attempt filed after it is not
    /// practice for the race. Up to the day after, nothing is cut. And the
    /// Arcathlon column is a marathon's time only, never his own run of the
    /// game under another category.
    #[test]
    fn after_the_race_the_block_is_as_of_race_day() {
        let cfg = Config::for_test_with_min_final(660_000);
        let row = |day: &'static str, cat: &'static str, game: &'static str, at: i64, ms: i64| {
            db::OtherRun {
                category: cat.into(),
                started_at_ms: at,
                final_time_ms: Some(ms),
                last_timer_ms: Some(ms),
                tag: None,
                day: day.into(),
                ..run(5, game, ms)
            }
        };
        let rows = vec![
            row("2026-10-04", "Big 20 #23", "Die Hard", 1_000, 150_000),
            row("2026-10-10", "Big 20 #23 run", "Die Hard", 2_000, 140_000),
            // After the race: a quicker attempt, and a one-game "run".
            row("2026-10-20", "Big 20 #23", "Die Hard", 3_000, 120_000),
            row(
                "2026-11-24",
                "Big 20 #23 run",
                "New Ghostbusters II",
                4_000,
                2_678_000,
            ),
            // His own Mega Man 6 run and a marathon's.
            row("2026-10-21", "Any%", "Mega Man 6", 5_000, 2_575_000),
            row("2026-08-24", "Arcathlon", "Mega Man 6", 500, 2_894_000),
        ];
        let summaries = summarize(&rows);
        let game = |out: &serde_json::Value, name: &str| {
            out["games"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["game"] == name)
                .unwrap()
                .clone()
        };

        // On race day: not over, nothing cut.
        let before = big20_prep(&summaries, &rows, &cfg, None, "2026-10-10");
        assert_eq!(before["over"], false);
        assert_eq!(game(&before, "Die Hard")["attempts"], 2);
        assert_eq!(game(&before, "Die Hard")["best_ms"], 120_000);
        assert_eq!(before["run_throughs"].as_array().unwrap().len(), 2);
        assert_eq!(game(&before, "Mega Man 6")["marathon_ms"], 2_894_000);

        // The day after: over, and as of race day.
        let after = big20_prep(&summaries, &rows, &cfg, None, "2026-10-11");
        assert_eq!(after["over"], true);
        let dh = game(&after, "Die Hard");
        assert_eq!(
            dh["attempts"], 1,
            "the attempt after the race is not practice"
        );
        assert_eq!(dh["best_ms"], 150_000);
        assert_eq!(
            dh["runs"].as_array().unwrap().len(),
            2,
            "practice and the race"
        );
        let rt = after["run_throughs"].as_array().unwrap();
        assert_eq!(rt.len(), 1, "the November run is not a run of the twenty");
        assert_eq!(rt[0]["race"], true);
        assert!(game(&after, "New Ghostbusters II")["runs"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            game(&after, "Mega Man 6")["marathon_ms"],
            2_894_000,
            "the marathon's time, not his own Any% run"
        );
    }

    /// The race is filed under the same category as every practice run of
    /// it; the date is what tells them apart. And the run the live board is
    /// running is the newest one only once that board has filed a game of
    /// it: before then the newest is last week's finished run, which the
    /// page called "in progress, 20 of 20".
    #[test]
    fn the_race_is_known_by_its_date_and_the_live_run_by_its_board() {
        let cfg = Config::for_test_with_min_final(660_000);
        let row =
            |day: &'static str, game: &'static str, at: i64, seg: i64, cum: i64| db::OtherRun {
                category: "Big 20 #23 run".into(),
                started_at_ms: at,
                final_time_ms: Some(seg),
                last_timer_ms: Some(cum),
                tag: None,
                day: day.into(),
                ..run(5, game, seg)
            };
        let practice = row("2026-10-04", "Die Hard", 1_000_000, 142_000, 142_000);
        let practice_end = row("2026-10-04", "Moon Crystal", 1_500_000, 782_000, 14_684_000);
        let race_1 = row("2026-10-10", "Die Hard", 900_000_000, 140_000, 140_000);
        let race_2 = row("2026-10-10", "Pac-Mania", 900_200_000, 200_000, 352_000);
        let board = |games: i64, reached: Option<i64>, since: i64| db::MarathonNow {
            category: "Big 20 #23 run".into(),
            games,
            reached_ms: reached,
            since_ms: since,
        };
        let rts = |live: Option<&db::MarathonNow>, rows: &[db::OtherRun]| {
            big20_prep(&[], rows, &cfg, live, "2026-10-10")
        };

        // The race is the run on the race's date, and only that one.
        let out = rts(
            None,
            &[
                practice.clone(),
                practice_end.clone(),
                race_1.clone(),
                race_2.clone(),
            ],
        );
        let rt = out["run_throughs"].as_array().unwrap();
        assert_eq!(rt.len(), 2, "{rt:?}");
        assert_eq!(rt[0]["race"], false);
        assert_eq!(rt[1]["race"], true);
        assert!(out["live"].is_null(), "no board, nothing live");
        assert!(rt.iter().all(|r| r["live"] == false));

        // The board is up for the race and has filed nothing: the newest
        // run is last week's, finished, and is not the one in progress.
        let up = board(0, None, 800_000_000);
        let out = rts(Some(&up), &[practice.clone(), practice_end.clone()]);
        let rt = out["run_throughs"].as_array().unwrap();
        assert!(rt.iter().all(|r| r["live"] == false), "{rt:?}");
        assert_eq!(out["live"]["games"], 0);
        assert_eq!(out["live"]["run_live"], false);

        // Two games filed, the run started after the board went up: live.
        let on = board(2, Some(352_000), 800_000_000);
        let out = rts(
            Some(&on),
            &[
                practice.clone(),
                practice_end.clone(),
                race_1.clone(),
                race_2.clone(),
            ],
        );
        let rt = out["run_throughs"].as_array().unwrap();
        assert_eq!(rt[0]["live"], false);
        assert_eq!(rt[1]["live"], true);
        assert_eq!(out["live"]["run_live"], true);

        // The bot restarted mid-run, and the new session's event postdates
        // the run's first game: the run is still the board's, by its clock.
        let restarted = board(2, Some(352_000), 900_100_000);
        let out = rts(
            Some(&restarted),
            &[
                practice.clone(),
                practice_end.clone(),
                race_1.clone(),
                race_2.clone(),
            ],
        );
        assert_eq!(out["run_throughs"][1]["live"], true);

        // The final filed and the board still up: the run is done.
        let race_end = row(
            "2026-10-10",
            "Moon Crystal",
            900_900_000,
            782_000,
            14_600_000,
        );
        let done = board(3, Some(14_600_000), 800_000_000);
        let out = rts(
            Some(&done),
            &[
                practice.clone(),
                practice_end.clone(),
                race_1.clone(),
                race_2.clone(),
                race_end,
            ],
        );
        assert_eq!(out["run_throughs"][1]["finished"], true);
        assert_eq!(out["run_throughs"][1]["live"], false);
        assert_eq!(out["live"]["run_live"], false);
        assert_eq!(out["live"]["run_done"], true);

        // A board that is not this race's (an Arcathlon) is not the race's
        // live run, however many games it has filed.
        let other = db::MarathonNow {
            category: "Arcathlon".into(),
            ..board(2, Some(352_000), 800_000_000)
        };
        let out = rts(Some(&other), &[race_1, race_2]);
        assert!(out["live"].is_null());
        assert_eq!(out["run_throughs"][0]["live"], false);
    }
}

/// The name the live panel shows for a header: the tracked game's own when
/// the header is it, else the rosters' canonical name, else the reading.
/// The tracked game first, because the rosters hold a game of nearly the
/// same name: "Ninja Gaiden (NES)" folded onto the Arcathlon's "Ninja
/// Gaiden", the panel no longer matched the tracked game, and it linked
/// "its times" to a page of three marathon rows instead of his 3,200
/// attempts. A sequel is not it: "Ninja Gaiden II" stays Ninja Gaiden II.
/// The seasons as `[from, until)` spans of unix ms, oldest first: all time
/// before the first configured start, then one per start that has begun.
fn season_spans(starts: &[i64], now_ms: i64) -> Vec<(i64, i64)> {
    let begun: Vec<i64> = starts.iter().copied().filter(|s| *s <= now_ms).collect();
    let mut out = Vec::new();
    let mut from = 0;
    for s in begun {
        out.push((from, s));
        from = s;
    }
    out.push((from, i64::MAX));
    out
}

/// The time to beat that a season brought with it from outside the
/// tracked runs. A season best read off the layout belongs to the season it
/// was read in (a reading with no recorded time, to the first); the
/// configured baseline belongs to the first season, where it stands in
/// until the layout is read.
fn season_baseline(
    index: usize,
    span: (i64, i64),
    stored_best: Option<i64>,
    stored_at: Option<i64>,
    configured: Option<i64>,
) -> Option<i64> {
    let read_here = match stored_at {
        Some(at) => at >= span.0 && at < span.1,
        None => index == 0,
    };
    let read = stored_best.filter(|_| read_here);
    if index == 0 {
        read.or(configured)
    } else {
        read
    }
}

/// Which season (index into `spans`) his sum of best read off the layout
/// belongs to: the one it was read in. A reading with no recorded time
/// (stored before the bot kept one) is the latest season's, which is what
/// the page assumed before; the next reading stamps it. So when he resets
/// his splits file and a new season starts, last season's sum of best is
/// not shown beside this season's golds as "his season sum of best".
fn sob_season(read_at: Option<i64>, spans: &[(i64, i64)]) -> Option<usize> {
    match read_at {
        Some(at) => spans
            .iter()
            .position(|(from, until)| at >= *from && at < *until),
        None => spans.len().checked_sub(1),
    }
}

fn now_name(raw: &str, tracked: &str) -> String {
    let base = tracked.split(" (").next().unwrap_or(tracked).trim();
    if crate::board::game_matches(raw, tracked) {
        return tracked.to_string();
    }
    match roster::canonical_any(raw) {
        Some(c) if c.eq_ignore_ascii_case(base) => tracked.to_string(),
        Some(c) => c,
        None => raw.to_string(),
    }
}

#[cfg(test)]
mod season_tests {
    use super::{season_baseline, season_spans, sob_season};

    #[test]
    fn seasons_split_time_at_each_start_that_has_begun() {
        assert_eq!(season_spans(&[], 500), vec![(0, i64::MAX)]);
        assert_eq!(
            season_spans(&[100, 300], 500),
            vec![(0, 100), (100, 300), (300, i64::MAX)]
        );
        // A start still in the future is not a season yet.
        assert_eq!(
            season_spans(&[100, 900], 500),
            vec![(0, 100), (100, i64::MAX)]
        );
    }

    /// The 11:35.1 read off the layout before seasons were recorded belongs
    /// to the first season; the season that began on 2026-11-25 has no
    /// outside time to beat until its own row is read.
    #[test]
    fn a_layout_reading_belongs_to_the_season_it_was_read_in() {
        let (first, second) = ((0, 100), (100, i64::MAX));
        let read = Some(695_100);
        assert_eq!(season_baseline(0, first, read, None, Some(700_000)), read);
        assert_eq!(season_baseline(1, second, read, None, Some(700_000)), None);
        assert_eq!(season_baseline(1, second, read, Some(150), None), read);
        assert_eq!(
            season_baseline(0, first, read, Some(150), Some(700_000)),
            Some(700_000)
        );
        assert_eq!(
            season_baseline(0, (0, i64::MAX), None, None, Some(700_000)),
            Some(700_000)
        );
    }

    /// His sum of best goes with the season it was read in: read last
    /// season, it is not "his season sum of best" in this one. A reading
    /// from before the bot stamped them stays with the latest season.
    #[test]
    fn a_sum_of_best_belongs_to_the_season_it_was_read_in() {
        let spans = [(0, 100), (100, i64::MAX)];
        assert_eq!(sob_season(Some(50), &spans), Some(0));
        assert_eq!(sob_season(Some(150), &spans), Some(1));
        assert_eq!(sob_season(None, &spans), Some(1));
        assert_eq!(sob_season(None, &[(0, i64::MAX)]), Some(0));
    }
}

#[cfg(test)]
mod now_name_tests {
    use super::now_name;

    #[test]
    fn the_tracked_game_is_not_folded_onto_a_roster_namesake() {
        let t = "Ninja Gaiden (NES)";
        assert_eq!(now_name("Ninja Gaiden (NES)", t), t);
        assert_eq!(now_name("Ninja Gaiden", t), t);
        assert_eq!(now_name("Ninja Gaiden II", t), "Ninja Gaiden II");
        assert_eq!(now_name("Megs Man", t), "Mega Man 6");
        assert_eq!(
            now_name("Some Game Nobody Listed", t),
            "Some Game Nobody Listed"
        );
    }
}

#[cfg(test)]
mod feed_format_tests {
    use crate::timeparse::format_ms;

    /// latest.json's formatted twins (scripts/api-latest.jq) say a time the
    /// way the page and LiveSplit do: cut to the tenth, not rounded. They
    /// rounded, so 11:49.16 was "11:49.1" on the page and "11:49.2" in the
    /// feed, and the world record differed by a tenth between the two.
    /// Only times between a minute and an hour, where the two formats agree
    /// on shape (under a minute and over an hour they lay digits out
    /// differently); runs jq when it is installed (CI has it), else passes.
    #[test]
    fn the_feed_cuts_a_time_of_minutes_to_the_tenth_as_the_page_does() {
        let src = include_str!("../scripts/api-latest.jq");
        let start = src.find("def fmt:").expect("api-latest.jq defines fmt");
        let end = src[start..].find(" end) end;").expect("fmt ends") + start + " end) end;".len();
        let times = [709_160_i64, 692_183, 695_100, 735_499, 60_050];
        let program = format!("{} {:?} | map(fmt)", &src[start..end], times);
        let out = match std::process::Command::new("jq")
            .arg("-nc")
            .arg(&program)
            .output()
        {
            Ok(o) if o.status.success() => o,
            Ok(o) => panic!("jq failed: {}", String::from_utf8_lossy(&o.stderr)),
            Err(_) => {
                eprintln!("jq not installed; skipping");
                return;
            }
        };
        let got: Vec<String> = serde_json::from_slice(&out.stdout).expect("jq printed a list");
        let want: Vec<String> = times.iter().map(|&ms| format_ms(ms)).collect();
        assert_eq!(got, want);
        assert_eq!(got[0], "11:49.1");
    }
}
