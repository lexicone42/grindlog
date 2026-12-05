//! One canonical name per game, for a marathon board.
//!
//! A completed row is filed under the name the board printed as OCR read it,
//! and `runs.game` groups by exact string. Over 38 replayed broadcasts that
//! made 119 histories out of a pool of 90 games: completions filed under a
//! spelling missing its first character or two ("nax" for Astyanax, "aws" for
//! Jaws, "Harry" for Hammerin' Harry), under a damaged numeral ("Castlevania
//! Il", "TMNT Ill"), and under the runner's own abbreviation on a randomized
//! board ("SMB2", "Kabuki Q Fighter", "Leg of Wizard" for LOTW). Each variant
//! is a separate game on the site, which is worse than any reading error the
//! tracker still makes.
//!
//! So the readings are folded onto a list of names — the [`Rosters`] file the
//! configuration points at.
//!
//! # Why rosters and not a list of ninety names
//!
//! Matching a row against all ninety is ambiguous where it matters most:
//! "Castlevania" fits Castlevania, II and III, "Duck Tales" fits Duck Tales
//! and Duck Tales 2, "Mega Man" fits six. But each of his nine numbered
//! events holds exactly ONE of each family, so inside one roster of ten there
//! is nothing to confuse and a fragment of a name is enough to place a row.
//!
//! Hence: work out which roster a board is — by how many of its legible row
//! names fit each — and then canonicalise every row against those ten. The
//! alphabet shrinks from 90 to 10 and the collisions go with it.
//!
//! # Wide inside a roster, strict outside it
//!
//! Inside a roster the net is deliberately wide: a read name that is a
//! substring of a roster name (which is what recovers a name missing its
//! first characters, and a name missing its last), one that contains a roster
//! name, one whose initials agree ("Kabuki Q Fighter", "SMB2"), or one within
//! an edit or two of some stretch of it ("stievania Il", "Litthe Mermaid").
//!
//! When no roster fits — a "Randomized Arcathlon" board draws across all nine,
//! so none will — the fallback is the whole pool, and there a trailing sequel
//! number must agree EXACTLY, after normalising the ways OCR mangles numerals
//! (`Il` for `II`, `Ill` for `III`, `l` for `1`). Without that rule the same
//! wide net maps "Ninja Gaiden Ill" onto Ninja Gaiden II, which is the exact
//! failure this module exists to prevent.
//!
//! # One game per row
//!
//! An identified event holds ten DISTINCT games, and two rows of it therefore
//! cannot be the same one. Reading each row on its own ignores that, and OCR
//! does produce the collision: on VOD 2824740806 the board's last two rows
//! are Zelda and Zelda II, the `II` was lost on most passes, both rows read
//! "Zelda", and an 84-minute Zelda II was filed under Zelda. So inside a
//! roster the rows are assigned to games ONE-TO-ONE ([`Rosters::assign`]).
//!
//! Not across the pool: a randomized draw crosses every roster, nothing says
//! its ten are distinct families, and two of its rows naming the same game is
//! a thing that legitimately happens.
//!
//! A row that matches nothing — or that lost every game it could have had —
//! keeps the name as read: nothing is dropped and nothing is guessed at. The
//! caller counts those and puts them in the session's health events, so a
//! roster that has gone stale is visible rather than silent.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// How many of a roster's games a board must name before the board is taken
/// to BE that roster. A numbered event prints all ten from the first frame
/// and reads eight or nine of them; a randomized draw of ten from ninety
/// holds about one game of any given roster, so this sits far above chance.
const ROSTER_HITS: usize = 5;

/// And by how much the best roster must beat the second. The rosters are
/// disjoint, so a runner-up scores only on fuzzy cross-matches; two clear of
/// it is a board that is not in doubt.
const ROSTER_MARGIN: usize = 2;

/// The file as it is written: `[[event]]` blocks of `name` and `games`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default, rename = "event")]
    events: Vec<RawEvent>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEvent {
    name: String,
    games: Vec<String>,
    /// What each game has to be finished to, in the same order. Optional,
    /// and only a published race has them: an Arcathlon roster was
    /// reconstructed from boards by OCR and knows the names, never the
    /// goals. Nothing in the matcher reads these — they exist so the goals
    /// of a race live beside its games instead of in a comment nothing can
    /// use, and the page that tracks preparation for it can show them.
    #[serde(default)]
    goals: Option<Vec<String>>,
    /// What the BOARD prints for each game, in the same order, where that is
    /// not the game's name: his LiveSplit splits say "Flintstones" and "Kid
    /// Klown" and "Celeste Mario" for games whose names run to eight words.
    /// A damaged reading of a short split name is within a letter or two of
    /// the split name and nowhere near the full one ("Funtstones", "Kid
    /// Kiown", a bare "World"). Where
    /// given, an event's rows are matched against these; the full names are
    /// what the runs are filed under and the site shows. Optional, and by
    /// position like `goals`: same length or nothing.
    #[serde(default)]
    board: Option<Vec<String>>,
    /// The games are run in this order, and the board prints them in it —
    /// two rows a game, the game and its category under it. The tracker then
    /// places every row by its game's position in the list rather than by
    /// where it sits in a window that scrolls (see `Marathon::align_ordered`).
    /// An Arcathlon board is the whole event on screen at once and is not.
    #[serde(default)]
    ordered: bool,
    /// Where the list came from, and when it is run. Both optional and both
    /// only true of a published race: an Arcathlon is his own, has no page
    /// and happens when he says so. A page about preparing for a race wants
    /// to say how long is left and to link the source of its rules.
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    date: Option<String>,
    /// What runs of this event's games are FILED under — the category the
    /// tracker writes when `follow_title = "track"` records one of them.
    ///
    /// It belongs to the event and not to the config because the config has
    /// only one value for every board it will ever see, and the events do
    /// not share one: a Big 20 practice run and an Arcathlon game he is
    /// grinding on his own are different things and a single
    /// `game.other_category` would file them identically. An event without
    /// one falls back to that config value.
    #[serde(default)]
    category: Option<String>,
}

/// One event's ten games, with the comparison key of each worked out once.
#[derive(Debug, Clone)]
struct Event {
    name: String,
    games: Vec<Game>,
    /// One per game, in the same order, or empty when the file gave none.
    goals: Vec<String>,
    url: Option<String>,
    date: Option<String>,
    category: Option<String>,
    ordered: bool,
}

#[derive(Debug, Clone)]
struct Game {
    name: String,
    key: Key,
    /// The key of what the board prints for it, where the file says that
    /// differs from the name (see `RawEvent::board`).
    board: Option<Key>,
}

/// Every event's roster, and the pool they add up to.
#[derive(Debug, Clone, Default)]
pub struct Rosters {
    events: Vec<Event>,
    /// Every game of every event, which is what a board fitting no roster is
    /// matched against.
    pool: Vec<Game>,
}

impl Rosters {
    /// Read a roster file. An empty [`Rosters`] — the default, and what a
    /// deployment that configures none has — canonicalises nothing, so every
    /// row keeps the name as read exactly as it did before this existed.
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading roster file {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in roster file {}", path.display()))
    }

    /// The rosters this build ships with, compiled in from `assets/`.
    ///
    /// The tracker takes its rosters from the config, because a different
    /// streamer's event is a different file. The report does not: it is
    /// naming the events in one deployment's own history, and reading a
    /// path at report time would make the site build depend on a file
    /// beside the binary. The two uses do not have to agree, and the
    /// tracker's configured file still wins wherever it is set.
    pub fn bundled() -> Result<Self> {
        Self::parse(include_str!("../assets/arcathlon-rosters.toml"))
            .context("in the bundled roster file")
    }

    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawFile = toml::from_str(text)?;
        let mut events = Vec::new();
        let mut pool: Vec<Game> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for e in raw.events {
            if e.name.trim().is_empty() {
                bail!("every [[event]] needs a name");
            }
            if e.games.is_empty() {
                bail!("event {:?} lists no games", e.name);
            }
            // Positional, so a goals list that has drifted out of step with
            // the games would silently attach every goal to the wrong game.
            // Same length or nothing.
            let goals = e.goals.unwrap_or_default();
            if !goals.is_empty() && goals.len() != e.games.len() {
                bail!(
                    "event {:?} lists {} games but {} goals; they are matched by position",
                    e.name,
                    e.games.len(),
                    goals.len()
                );
            }
            let board = e.board.unwrap_or_default();
            if !board.is_empty() && board.len() != e.games.len() {
                bail!(
                    "event {:?} lists {} games but {} board spellings; they are matched by position",
                    e.name,
                    e.games.len(),
                    board.len()
                );
            }
            let mut games = Vec::new();
            for (i, name) in e.games.into_iter().enumerate() {
                let key = Key::of(&name);
                if key.stem.is_empty() {
                    bail!("game {name:?} of event {:?} is not a name", e.name);
                }
                // Kept even where it equals the name: a fit through the
                // board spelling outranks one through another game's full
                // name, and that has to hold for "Parallel World" too.
                let board = board
                    .get(i)
                    .map(|b| Key::of(b))
                    .filter(|k| !k.stem.is_empty());
                // The pool is what a randomized board is matched against, and
                // one name in two events would make its rows ambiguous there
                // for no reason a reader of this file could see.
                if !seen.insert(crate::board::normalise_title(&name)) {
                    bail!("game {name:?} is listed under more than one event");
                }
                let game = Game { name, key, board };
                pool.push(game.clone());
                games.push(game);
            }
            events.push(Event {
                name: e.name,
                games,
                goals,
                url: e.url,
                date: e.date,
                category: e.category,
                ordered: e.ordered,
            });
        }
        Ok(Rosters { events, pool })
    }

    /// Is there anything here to canonicalise against?
    /// The canonical name for one damaged reading, matched across this
    /// file's pool with the sequel number kept strict. `None` when nothing
    /// fits.
    ///
    /// The same fold the tracker uses on a board row, exposed for a single
    /// name — the pane's header is read as "Kiown in Night Mayor World" and
    /// anything showing it to a person should say Kid Klown.
    pub fn canonical(&self, read: &str) -> Option<&str> {
        self.assign(None, &[Some(read)]).first().copied().flatten()
    }

    pub fn is_empty(&self) -> bool {
        self.pool.is_empty()
    }

    /// How many events, and how many games in all — for the startup log.
    pub fn size(&self) -> (usize, usize) {
        (self.events.len(), self.pool.len())
    }

    /// One event's games in the order the file lists them, each with its
    /// goal where the file gave one. The ORDER is the point: a race is run
    /// in a fixed sequence and a page about preparing for it wants the
    /// games in that sequence, not alphabetically and not by whichever he
    /// happened to practise first.
    pub fn lineup(&self, event: usize) -> Vec<(&str, Option<&str>)> {
        let Some(e) = self.events.get(event) else {
            return Vec::new();
        };
        e.games
            .iter()
            .enumerate()
            .map(|(i, g)| (g.name.as_str(), e.goals.get(i).map(String::as_str)))
            .collect()
    }

    /// Are this event's games run, and printed, in the order the file lists
    /// them (see `RawEvent::ordered`)?
    pub fn ordered(&self, event: usize) -> bool {
        self.events.get(event).is_some_and(|e| e.ordered)
    }
    /// Does any event of this file run in a fixed order? A board that may
    /// turn out to be one is not placed by position before it is identified.
    pub fn any_ordered(&self) -> bool {
        self.events.iter().any(|e| e.ordered)
    }
    /// Where a CANONICAL name — one `assign` gave — sits in the event's
    /// order, counting from zero.
    pub fn position(&self, event: usize, name: &str) -> Option<usize> {
        self.events
            .get(event)?
            .games
            .iter()
            .position(|g| g.name == name)
    }
    /// The event of this file whose name is `name` ("#23"), for a caller
    /// that knows which race it is asking about.
    pub fn event_by_name(&self, name: &str) -> Option<usize> {
        self.events.iter().position(|e| e.name == name)
    }

    /// What a run of `name` is filed under, when the event it belongs to
    /// says. `name` is a CANONICAL name — one this file lists — because
    /// the caller has just folded a damaged reading onto one.
    ///
    /// The pool is not consulted: an event's category is a property of the
    /// event, and a name that fits no event has none.
    pub fn category_of(&self, name: &str) -> Option<&str> {
        self.events
            .iter()
            .find(|e| e.games.iter().any(|g| g.name == name))
            .and_then(|e| e.category.as_deref())
    }

    /// Every category any event of this file files its runs under. What
    /// counts as HIS OWN PRACTICE, for a reader separating it from a
    /// marathon completion.
    pub fn categories(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self
            .events
            .iter()
            .filter_map(|e| e.category.as_deref())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Every event of the file is dated and has been run by `at_ms` (unix
    /// ms): from the day after the latest `date`, in UTC. A file of undated
    /// events (an Arcathlon's: it happens when he says so) is never over.
    pub fn over(&self, at_ms: i64) -> bool {
        !self.events.is_empty()
            && self.events.iter().all(|e| {
                e.date
                    .as_deref()
                    .and_then(day_after_ms)
                    .is_some_and(|end| at_ms >= end)
            })
    }

    /// Where the event's rules are published, and the day it is run.
    pub fn event_source(&self, event: usize) -> (Option<&str>, Option<&str>) {
        match self.events.get(event) {
            Some(e) => (e.url.as_deref(), e.date.as_deref()),
            None => (None, None),
        }
    }

    /// Which roster is this board? The one whose games most of these names
    /// fit, by [`ROSTER_HITS`] and [`ROSTER_MARGIN`], as an index into the
    /// file.
    ///
    /// Scored with the STRICT net — the one the pool fallback uses, where a
    /// trailing sequel number has to agree — because the wide net matches
    /// "Mega Man 5" to the Mega Man of another event, and a randomized board
    /// would then fit whichever roster its draw leaned towards. What is being
    /// asked here is which ten games are ON the board, and that question
    /// wants the strict answer.
    pub fn identify(&self, names: &[&str]) -> Option<usize> {
        let keys: Vec<Key> = names.iter().copied().map(Key::of).collect();
        let mut scores: Vec<(usize, usize)> = self
            .events
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut hit: HashSet<&str> = HashSet::new();
                for k in &keys {
                    if let Some(g) = pick(k, &e.games, true) {
                        hit.insert(g.name.as_str());
                    }
                }
                (hit.len(), i)
            })
            .collect();
        // Most hits first, and the earliest event of a tie, so the answer does
        // not depend on the order a sort happens to leave equal scores in.
        scores.sort_by_key(|&(hits, i)| (std::cmp::Reverse(hits), i));
        let (best, event) = *scores.first()?;
        // A file of one event is that event: the board was classified to
        // this file by its title (the `[[games]]` alias names the roster), so
        // one row naming one of its games settles it. The bar of five and
        // the margin are for telling nine Arcathlons apart, and a race board
        // shows five game names at most in its window, one of which is
        // usually damaged past matching.
        if self.events.len() == 1 {
            return (best >= 1).then_some(event);
        }
        let second = scores.get(1).map_or(0, |s| s.0);
        (best >= ROSTER_HITS && best >= second + ROSTER_MARGIN).then_some(event)
    }

    /// The name of the roster at that index, for the log ("#4"). A tracker
    /// read back from its checkpoint carries the index but not the rosters
    /// (they come from the config when it is resumed), and describing it
    /// before then panicked here and crash-looped the restarted bot: "?".
    pub fn event_name(&self, event: usize) -> &str {
        self.events.get(event).map_or("?", |e| e.name.as_str())
    }

    /// The canonical name for every row of a board at once, in row order.
    /// `None` for a row nothing fits, which then keeps the name as read.
    ///
    /// A row with no name yet — a slot the reader has never got a legible
    /// word out of — is passed as `None` and comes back as `None`. It still
    /// has to be passed, because it holds a place in the board.
    ///
    /// # Why every row together, and not one at a time
    ///
    /// Inside an identified roster the ten games are distinct, so no two rows
    /// may take the same one. That cannot be decided a row at a time: it is
    /// the rows CONTESTING a game that settles which of them gets it.
    ///
    /// They are assigned by descending confidence. The best (row, game) pair
    /// on the board — best by the same [`Rank`] a single row is matched
    /// by — takes its game; the game leaves the field; every row still open
    /// is read again against what is left, and the next-best pair goes, until
    /// nothing fits any more.
    ///
    /// Descending confidence, rather than walking the rows in order, is what
    /// keeps the answer from depending on which row is looked at first: the
    /// row that fits a game best gets it wherever on the board it sits, and a
    /// row that loses falls to its own next-best candidate. Two rows fitting
    /// one game EQUALLY well is the case that has no answer in the names —
    /// both of 2824740806's rows read exactly "Zelda" — and there the earlier
    /// row wins, because a roster lists its games in the order the board
    /// prints them.
    ///
    /// A greedy pass and not a full assignment solve: the ranks are ordinal
    /// (the shape of the match, then the sequel number, then the edits
    /// forgiven) and nothing sensible adds them up, so "the best pairing
    /// overall" is not a quantity this has. What it does have is a most
    /// confident pair, and that one is never wrong to take.
    ///
    /// Across the pool — a board no roster fits — the rows are independent,
    /// as they were: see the module docs.
    pub fn assign(&self, event: Option<usize>, reads: &[Option<&str>]) -> Vec<Option<&str>> {
        let keys: Vec<Key> = reads.iter().map(|r| Key::of(r.unwrap_or(""))).collect();
        let Some(e) = event.and_then(|i| self.events.get(i)) else {
            // Across the pool the sequel number has to agree exactly: three
            // Ninja Gaidens and six Mega Mans are told apart by nothing else.
            return keys
                .iter()
                .map(|k| pick(k, &self.pool, true).map(|g| g.name.as_str()))
                .collect();
        };
        let mut out: Vec<Option<&str>> = vec![None; keys.len()];
        let mut free = vec![true; e.games.len()];
        let mut open: Vec<usize> = (0..keys.len()).collect();
        while !open.is_empty() {
            // The most confident pair over every row still open and every
            // game still free. `min` on (rank, row, game) is best rank first,
            // then the earlier row, then the earlier game — the board's own
            // order, for a contest the names cannot settle.
            let Some((_, row, game)) = open
                .iter()
                .filter_map(|&r| {
                    // Inside a roster the net is wide and the sequel number
                    // is only a tie-break: an event holds one Castlevania, so
                    // "Castievania" is that one whether or not its numeral
                    // survived.
                    best(&keys[r], &e.games, false, &free).map(|(rank, g)| (rank, r, g))
                })
                .min()
            else {
                break;
            };
            out[row] = Some(e.games[game].name.as_str());
            free[game] = false;
            open.retain(|&r| r != row);
        }
        out
    }
}

/// The best of `games` for `read`, or None when nothing fits or two things
/// fit equally well.
///
/// `strict` gates candidates on the sequel number agreeing exactly. Without
/// it the number is still a tie-break — it is the last field of the rank —
/// which is what lets "Zelda Il" pick Zelda II out of a roster holding both
/// Zeldas while "Castievania" still finds the only Castlevania of its own.
fn pick<'a>(read: &Key, games: &'a [Game], strict: bool) -> Option<&'a Game> {
    let free = vec![true; games.len()];
    best(read, games, strict, &free).map(|(_, i)| &games[i])
}

/// [`pick`] with the games already taken by another row struck out, and with
/// the winner's rank kept: [`Rosters::assign`] compares one row's best
/// against another's, so it needs to know how good the fit was.
fn best(read: &Key, games: &[Game], strict: bool, free: &[bool]) -> Option<(Rank, usize)> {
    if read.stem.is_empty() {
        return None;
    }
    let mut ranked: Vec<(Rank, usize)> = games
        .iter()
        .enumerate()
        .filter(|(i, g)| {
            free[*i]
                && (!strict
                    || g.key.sequel == read.sequel
                    || g.board.as_ref().is_some_and(|b| b.sequel == read.sequel))
        })
        .filter_map(|(i, g)| {
            // Both spellings, the better rank of the two. The pane's header
            // prints the full name and a board row the split name, and a
            // reading may be either. A tie between a board spelling and
            // some other game's full name goes to the board spelling: a
            // bare "World" is Parallel World's row, not the tail of "Kid
            // Klown in Night Mayor World".
            let by_name = rank(read, &g.key).map(|(a, b, c)| (a, b, c, 1));
            let by_board = g
                .board
                .as_ref()
                .and_then(|k| rank(read, k))
                .map(|(a, b, c)| (a, b, c, 0));
            match (by_name, by_board) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (x, y) => x.or(y),
            }
            .map(|r| (r, i))
        })
        .collect();
    ranked.sort();
    let (top, game) = *ranked.first()?;
    // Two roster names fitting a reading equally well identify neither. The
    // row stays open: taking a game away from the field can leave one of them
    // standing, and then the row is no longer in any doubt.
    match ranked.get(1) {
        Some((next, _)) if *next == top => None,
        _ => Some((top, game)),
    }
}

/// How well a reading fits a name. Ordered, best first: the shape of the
/// match, then whether the sequel number agrees, then how much damage the
/// match had to forgive.
/// How well a reading fits a name: the kind of fit, whether the sequel
/// number agrees, the edit distance where that decided it, and which
/// spelling it was against (0 the board's, 1 the full name), best first.
type Rank = (u8, u8, usize, u8);

fn rank(read: &Key, name: &Key) -> Option<(u8, u8, usize)> {
    let agree = u8::from(read.sequel != name.sequel);
    let (a, b) = (read.stem.as_str(), name.stem.as_str());
    if a == b {
        return Some((0, agree, 0));
    }
    // A substring either way: a name missing its first characters ("nax" for
    // Astyanax) or its last, and a reading that carried extra of the row with
    // it. Two characters is not a name, so it may not stand in for one.
    if a.chars().count() >= 3 && b.chars().count() >= 3 && (a.contains(b) || b.contains(a)) {
        return Some((1, agree, 0));
    }
    if initials_agree(read, name) {
        return Some((2, agree, 0));
    }
    // Damaged, and not enough of it lost to be a different name: the reading
    // is within a few edits of some stretch of the name.
    //
    // Only where the two are about as long as each other, which a whole name
    // and a damaged whole name are — "stievania" against "castlevania",
    // "Joumey to Silius" against "Journey to Silius". A short name inside a
    // much longer reading is a coincidence of letters and not a name: "Mega
    // Man" sits one edit inside "Some Game Nobody Played". A reading that
    // really is a fragment of its name is caught by the substring rule above,
    // which does not forgive damage and does not need to.
    let (la, lb) = (a.chars().count(), b.chars().count());
    if 3 * la.abs_diff(lb) > la.max(lb) {
        return None;
    }
    // A reading whose word came apart lost a letter or two at the break,
    // and that break is visible in the reading: "Moon C stal" is two edits
    // from Moon Crystal where nine letters forgive one. One break forgives
    // one more; a reading of several is not a name.
    let d = infix_distance(a, b).min(infix_distance(b, a));
    (d * 5 <= la.min(lb) + 5 * read.breaks.min(1)).then_some((3, agree, d))
}

/// Do two names abbreviate to the same thing?
///
/// Equal initials is the ordinary case: "Kabuki Q Fighter" and "Kabuki
/// Quantum Fighter" both make "kqf", "SMB2" and "Super Mario Bros 2" both
/// make "smb2".
///
/// The looser case needs one side to be an initialism already, and then one
/// string of initials standing inside the other in order is enough: "Leg of
/// Wizard" makes "low" and LOTW is "lotw", the two of them being the same
/// title initialised with and without its "the". Three letters minimum, and
/// no more than two apart, or the rule would marry any two acronyms.
fn initials_agree(a: &Key, b: &Key) -> bool {
    let (x, y) = (a.initials.as_str(), b.initials.as_str());
    if x.chars().count() < 3 || y.chars().count() < 3 {
        return false;
    }
    if x == y {
        return true;
    }
    if !a.acronym && !b.acronym {
        return false;
    }
    let (short, long) = if x.chars().count() <= y.chars().count() {
        (x, y)
    } else {
        (y, x)
    };
    long.chars().count() <= short.chars().count() + 2 && subsequence(short, long)
}

fn subsequence(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    needle.chars().all(|c| it.any(|h| h == c))
}

/// Levenshtein between `a` and the closest stretch of `b`: the start and end
/// of `b` are free, so a reading that lost its first two characters and had a
/// third damaged still finds its name.
fn infix_distance(a: &str, b: &str) -> usize {
    let bs: Vec<char> = b.chars().collect();
    // Row 0 all zeroes: a match may begin anywhere in `b`.
    let mut prev: Vec<usize> = vec![0; bs.len() + 1];
    let mut cur = vec![0usize; bs.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in bs.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    // And it may end anywhere.
    prev.into_iter().min().unwrap_or(0)
}

/// A name reduced to what two readings of it have in common.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    /// Every alphanumeric of the name, lowercased, but the sequel number.
    stem: String,
    /// A trailing "2", "II", "Ill": the thing that tells three Ninja Gaidens
    /// apart, normalised through the ways OCR writes a numeral.
    sequel: Option<u32>,
    /// The name abbreviated: an initial per word, and the whole of a word
    /// that is an abbreviation already ("SMB", "2").
    initials: String,
    /// The name is one word, so it may BE an initialism ("LOTW", "SMB2").
    acronym: bool,
    /// A word came apart: a lone letter with the rest of its word after it
    /// ("Moon C stal"), where the tall pane's header loses a letter or two
    /// to the break. Each is a place the edit rule forgives one more edit.
    breaks: usize,
}

impl Key {
    fn of(name: &str) -> Key {
        // A category in brackets is not part of the game's name: his board
        // prints "SMB3 (Warpless)" where the roster says Super Mario Bros 3.
        let words: Vec<&str> = name
            .split_whitespace()
            .filter(|w| !w.starts_with('('))
            .collect();
        let mut parts: Vec<String> = words.iter().map(|w| normal(w)).collect();
        parts.retain(|p| !p.is_empty());
        let acronym = parts.len() == 1;
        let initials: String = words
            .iter()
            .filter(|w| !normal(w).is_empty())
            .map(|w| {
                let n = normal(w);
                // A word already abbreviated keeps its letters: "SMB", "RAH",
                // "2". A word spelled out gives up its first.
                if w.chars()
                    .filter(|c| c.is_alphabetic())
                    .all(char::is_uppercase)
                {
                    n
                } else {
                    n.chars().take(1).collect()
                }
            })
            .collect();
        let breaks = parts
            .windows(2)
            .filter(|w| w[0].chars().count() == 1 && w[0].chars().all(char::is_alphabetic))
            .count();
        let sequel = split_sequel(&mut parts);
        Key {
            stem: parts.concat(),
            sequel,
            initials,
            acronym,
            breaks,
        }
    }
}

/// Every alphanumeric of a word, lowercased. Accents are kept: "Déjà Vu"
/// against "Déja Vu" is one edit, where dropping both would leave "djvu".
fn normal(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Take the sequel number off the end of a name, if it has one, and say what
/// it was. A name that is ONLY its number — which a row read as "Ill" is — is
/// left with no stem at all, and nothing matches a name that is not one: "Il"
/// stands inside "Guerrilla War" and a three-letter fragment has to be
/// allowed to match, so the guard belongs here.
fn split_sequel(parts: &mut Vec<String>) -> Option<u32> {
    let last = parts.last()?.clone();
    // "Super Mario Bros 2", "Mega Man 6".
    if let Some(n) = arabic(&last) {
        parts.pop();
        return Some(n);
    }
    // "Zelda II", and the same read as "Zelda Il" — tesseract writes a roman
    // numeral's I as l and 1 about as often as it gets it right.
    if let Some(n) = roman(&last) {
        parts.pop();
        return Some(n);
    }
    // Fused, the way he writes it himself: "SMB2".
    let digits: String = last
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() || digits.len() == last.len() {
        return None;
    }
    let n = digits.chars().rev().collect::<String>().parse().ok()?;
    let keep = last.len() - digits.len();
    parts.pop();
    parts.push(last[..keep].to_string());
    Some(n)
}

fn arabic(t: &str) -> Option<u32> {
    (!t.is_empty() && t.chars().all(|c| c.is_ascii_digit()))
        .then(|| t.parse().ok())
        .flatten()
        .filter(|n| (1..=99).contains(n))
}

/// A roman numeral up to five, read through OCR: `l` and `1` are `I`.
fn roman(t: &str) -> Option<u32> {
    let repaired: String = t
        .chars()
        .map(|c| if c == 'l' || c == '1' { 'i' } else { c })
        .collect();
    match repaired.as_str() {
        "i" => Some(1),
        "ii" => Some(2),
        "iii" => Some(3),
        "iv" => Some(4),
        "v" => Some(5),
        "vi" => Some(6),
        "vii" => Some(7),
        "viii" => Some(8),
        _ => None,
    }
}

/// Every roster this build ships, in one place.
///
/// There are two files and they must stay separate — `identify` assumes a
/// game belongs to exactly one event in a file, and Mega Man 6 is in both
/// Arcathlon #9 and the Big 20 race. But anything asking "what game is
/// this reading?" has to consult both, and getting that wrong is silent:
/// the site published "Kiown in Night Mayor World" for an afternoon
/// because it canonicalised against the Arcathlon file alone, where Kid
/// Klown does not appear.
/// The Big 20 race this build carries a list for, if it carries one. The
/// prep page asks for it by name rather than by position, so adding a race
/// or reordering the file cannot silently repoint the page at another one.
pub fn big20() -> Option<(Rosters, usize)> {
    let r = Rosters::parse(include_str!("../assets/big20-roster.toml")).ok()?;
    let i = r.event_by_name(BIG20_RACE)?;
    Some((r, i))
}

/// Which race the prep page is about. One line to change when he starts
/// preparing for the next one — and `assets/big20-roster.toml` is where the
/// games change with it.
pub const BIG20_RACE: &str = "#23";

pub fn bundled_all() -> Vec<Rosters> {
    [
        include_str!("../assets/arcathlon-rosters.toml"),
        include_str!("../assets/big20-roster.toml"),
    ]
    .iter()
    .filter_map(|t| Rosters::parse(t).ok())
    .collect()
}

/// A damaged reading folded onto a name the way a FOREIGN board's header is,
/// with what it is filed under.
///
/// The race he is practising for is tried first, with the wide net the
/// matcher uses INSIDE a roster — where the sequel number is only a
/// tie-break, because an event holds one of each family. The race holds
/// one Mega Man and one Ghostbusters, so a header that lost its numeral
/// ("Mega Man" for Mega Man 6, "New Ghostbusters" for New Ghostbusters II)
/// still lands on the right one. Against the whole pool those same readings
/// were refused or misfiled: the pool holds six Mega Mans and keeps the
/// number strict, which is what stops "Ninja Gaiden Ill" becoming Ninja
/// Gaiden II — and it stays strict here for everything the race does not
/// name. The Arcathlon pool comes second, on those terms.
///
/// Cached: the identity gate asks once a pane pass, and the files do not
/// change while the bot runs.
/// The shipped rosters, read once: the race first, then the pools.
type Shipped = (Option<(Rosters, usize)>, Vec<Rosters>);
static SHIPPED: std::sync::OnceLock<Shipped> = std::sync::OnceLock::new();

pub fn canonical_foreign(read: &str) -> Option<(String, Option<String>)> {
    let (race, pool) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    if let Some((r, e)) = race {
        if let Some(g) = r.assign(Some(*e), &[Some(read)]).first().copied().flatten() {
            if !header_fits(read, g) {
                return None;
            }
            return Some((g.to_string(), r.category_of(g).map(str::to_string)));
        }
    }
    pool.iter().find_map(|r| {
        let g = r.assign(None, &[Some(read)]).first().copied().flatten()?;
        if !header_fits(read, g) {
            return None;
        }
        Some((g.to_string(), r.category_of(g).map(str::to_string)))
    })
}

/// Does a header read look like the game the matcher placed it on? The
/// row matcher forgives a lot, because a race board's rows are one of ten
/// known names and a wrong answer is caught by the row's own time; a pane
/// header under `any` has no such check, and "a Mini" (the top of a Mini
/// Putt header read mid-switch) was placed on Mega Man 6 and a run filed
/// under it. The read must share a word of four or more letters with the
/// name, or its stem must sit inside the name's (or the reverse), or be
/// within a third of the longer in edits, the sequel equal when both have
/// one — "vited" is Uninvited, "ible Dragon Il" is Double Dragon II,
/// "Kiown in Night Mayor World" is Kid Klown, "a Mini" is nobody.
fn header_fits(read: &str, game: &str) -> bool {
    let (rs, rq) = fold_title(read);
    let (gs, gq) = fold_title(game);
    if rs.chars().count() < 4 {
        return false;
    }
    if let (Some(a), Some(b)) = (rq, gq) {
        if a != b {
            return false;
        }
    }
    // A piece of the name needs five letters, as in `known::PIECE_MIN`:
    // four fit somewhere in half the pool. On 2026-12-04 a marathon board's
    // header read "Lema", "vite" and "in tS" on three passes, which sit
    // inside marbLEMAdness, unINVITEd and flINTStones, and the page's panel
    // said Marble Madness for 71 minutes of Kirby's Adventure.
    if (rs.chars().count() >= 5 && gs.contains(&rs)) || rs.contains(&gs) {
        return true;
    }
    if edit_distance(&rs, &gs) * 3 <= rs.chars().count().max(gs.chars().count()) {
        return true;
    }
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 4)
            .map(str::to_string)
            .collect()
    };
    let gw = words(game);
    words(read)
        .iter()
        .any(|w| gw.iter().any(|g| g == w || edit_distance(w, g) <= 1))
}

/// The one game of the race within a third of its length in edits of a
/// reading the matcher could not place, the sequel number equal: for a
/// title the vote has already read the same way three times. On
/// 2026-10-20 the pane read Monster Party's header as "MONSIer rary" for
/// an hour (three edits in twelve letters, one more than the matcher
/// forgives), the roster named nothing, and the vote minted a game of it.
/// A third of the length is far too loose for one reading, and about
/// right for a spelling three readings agree on; "Dragon Warrior II" is
/// nowhere near "Double Dragon II" by it.
pub fn near_race_game(name: &str) -> Option<(String, Option<String>)> {
    let (race, _) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    let (r, e) = race.as_ref()?;
    let (stem, sequel) = fold_title(name);
    if stem.chars().count() < 5 {
        return None;
    }
    let mut hits = r.lineup(*e).into_iter().filter(|(g, _)| {
        let (gs, gq) = fold_title(g);
        gq == sequel
            && edit_distance(&stem, &gs) * 3 <= stem.chars().count().max(gs.chars().count())
    });
    let (g, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some((g.to_string(), r.category_of(g).map(str::to_string)))
}

/// The goal a game is finished to in the race (the Big 20's `goals`, by
/// position), when the race lists it: "Beat X4 Password Start" for Mega
/// Man 6, whose full game is a different category.
pub fn race_goal_of(name: &str) -> Option<String> {
    let (race, _) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    let (r, e) = race.as_ref()?;
    r.lineup(*e)
        .into_iter()
        .find(|(g, _)| *g == name)
        .and_then(|(_, goal)| goal.map(str::to_string))
}

/// Is the race run and over at `at_ms` (unix ms)? The day after its `date`,
/// in UTC: a run of one of its games on a practice pane is practice for the
/// race before that and his own game after it.
pub fn race_over(at_ms: i64) -> bool {
    let (race, _) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    let Some((r, e)) = race.as_ref() else {
        return false;
    };
    let Some(date) = r.event_source(*e).1 else {
        return false;
    };
    day_after_ms(date).is_some_and(|end| at_ms >= end)
}

/// Midnight UTC after a `YYYY-MM-DD` date, in unix ms: when an event run on
/// that day is over.
fn day_after_ms(date: &str) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let next = d.succ_opt().unwrap_or(d);
    next.and_hms_opt(0, 0, 0)
        .map(|t| t.and_utc().timestamp_millis())
}

/// What the pane's header reads on a board of the shipped events:
/// "Arcathlon", "Arcathlon #6", "Randomized Arcathlon", and what OCR makes of
/// them ("Arcathion", "Areathion"; on the 1080p board the second word falls
/// under the confidence gate and only "Randomized" is read; a crop that
/// starts inside the pane clips it to "athion", "thion #2", "thlon #2").
/// Lowercase fragments, matched like a `[[games]]` entry's `match` list, a
/// word within a fifth of its length in edits counting.
///
/// Here and not in assets/arcathlon-rosters.toml, which is where they were
/// first written: the rosters are compiled in, so a new wording needs a
/// rebuild either way, and the file is also read from disk, strictly
/// (`deny_unknown_fields`), by whatever binary `replay-arcathlon.sh` and
/// `audit-arcathlon.sh` are handed. A key the deployed build does not know
/// would have stopped both between a merge and the rollout after it.
const EVENT_TITLES: [&str; 4] = ["arcath", "randomized", "athlon", "thlon"];

/// Does a header read as the title of a board of one of the shipped events
/// ("Arcathlon #6", "Randomized Areathion")? [`EVENT_TITLES`].
pub fn event_title(read: &str) -> bool {
    let norm = crate::board::normalise_title(read);
    EVENT_TITLES
        .iter()
        .any(|m| crate::board::word_matches(&norm, m))
}

/// The shipped game a board ROW names, when it carries a name: five letters
/// at least, the bar `marathon::classify` sets for recognising a board by
/// its rows (the matcher's leniency is for a row of a board already known;
/// three-letter fragments of a Crystalis pane's rows named three games).
pub fn row_game(read: &str) -> Option<String> {
    if read.chars().filter(|c| c.is_alphabetic()).count() < 5 {
        return None;
    }
    let (_, pool) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    pool.iter()
        .find_map(|r| r.canonical(read).map(str::to_string))
}

/// Do a header's two lines read as two shipped games? A header is a game
/// and its category; two games there are the last two rows of an event
/// board under crops that sit low on it ("Rygar" over "TMNT"). Either both
/// lines name a game against the whole pool, on a row's terms, or they are
/// two different games of ONE event by the wide net an event's own rows are
/// read with, where "TMNT" is that event's one TMNT and "inch Out" its
/// Punch Out. The title has to carry four letters and the second line three.
pub fn header_pair(title: &str, subtitle: &str) -> bool {
    let letters = |s: &str| s.chars().filter(|c| c.is_alphabetic()).count();
    if letters(title) < 4 || letters(subtitle) < 3 {
        return false;
    }
    if row_game(title).is_some() && row_game(subtitle).is_some() {
        return true;
    }
    let (_, pool) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    pool.iter().any(|r| {
        (0..r.events.len()).any(|e| {
            r.assign(Some(e), &[Some(title), Some(subtitle)])
                .iter()
                .all(|g| g.is_some())
        })
    })
}

/// Every goal the race lists, by spelling: a header that reads as one of
/// them is a category line read as the title, not a game.
pub fn race_goals() -> Vec<String> {
    let (race, _) = SHIPPED.get_or_init(|| (big20(), bundled_all()));
    let Some((r, e)) = race.as_ref() else {
        return Vec::new();
    };
    r.lineup(*e)
        .into_iter()
        .filter_map(|(_, g)| g.map(str::to_string))
        .collect()
}

/// Plain Levenshtein distance.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The canonical name for a damaged reading, across every shipped roster.
pub fn canonical_any(read: &str) -> Option<String> {
    canonical_foreign(read).map(|(g, _)| g)
}

/// A title reduced to what two readings of it share, for callers outside
/// this module: the stem (every alphanumeric but the sequel number, in
/// lowercase) and the sequel number, normalised through the ways OCR writes
/// a numeral ("II", "Il", "ll", "2"). "Dragon Warrior Il" and "Dragon
/// Warnor II" fold to stems two edits apart with the same sequel.
pub fn fold_title(name: &str) -> (String, Option<u32>) {
    let k = Key::of(name);
    (k.stem, k.sequel)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The race has a goal per game and a date: Mega Man 6's goal is not its
    /// full game, and 2026-10-10's race is over from the 11th.
    #[test]
    fn the_race_has_a_goal_per_game_and_a_day_it_is_over() {
        assert_eq!(
            race_goal_of("Mega Man 6").as_deref(),
            Some("Beat X4 Password Start")
        );
        assert_eq!(race_goal_of("Crystalis"), None);
        let oct10 = chrono::NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
        let at = |d: chrono::NaiveDate, h: u32| {
            d.and_hms_opt(h, 0, 0).unwrap().and_utc().timestamp_millis()
        };
        assert!(!race_over(at(oct10, 23)));
        assert!(race_over(at(oct10.succ_opt().unwrap(), 0)));
        assert!(race_over(at(
            chrono::NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(),
            17
        )));
    }

    fn shipped() -> Rosters {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/arcathlon-rosters.toml");
        Rosters::load(&path).expect("assets/arcathlon-rosters.toml")
    }

    /// A board of one row, which is what most of these tests are about: a row
    /// on its own has nothing to contest a game with, so it gets the game it
    /// fits best whatever the rest of the board says.
    fn one<'a>(r: &'a Rosters, event: Option<usize>, name: &str) -> Option<&'a str> {
        r.assign(event, &[Some(name)]).into_iter().next().flatten()
    }

    /// A whole board at once, for the tests that are about the contest.
    fn all<'a>(r: &'a Rosters, event: Option<usize>, names: &[&str]) -> Vec<Option<&'a str>> {
        let read: Vec<Option<&str>> = names.iter().map(|n| Some(*n)).collect();
        r.assign(event, &read)
    }

    /// The file the deployment ships is ten events of ten distinct games:
    /// the nine of the summer and #10, new in November.
    #[test]
    fn the_shipped_rosters_are_a_hundred_games_in_ten_events() {
        let r = shipped();
        assert_eq!(r.size(), (10, 100));
        for e in &r.events {
            assert_eq!(e.games.len(), 10, "event {} is not ten games", e.name);
        }
    }

    /// Arcathlon #10 as the live layouts read its board on 2026-11-24 (the
    /// commonest reading of each row in that broadcast's board log, the first
    /// letters clipped by the crop): the board is #10, and every row folds
    /// onto the name the board prints.
    #[test]
    fn the_november_board_is_event_ten() {
        let r = shipped();
        let read = [
            "slifomia Raisins",
            "ster\u{2019}s Quest",
            "argoyle's Quest II",
            "d Icarus",
            "ini Putt",
            "onster Party",
            "Crystal",
            "C. Pro-Am",
            "tris",
            "linvited",
        ];
        let e = r.identify(&read);
        assert_eq!(e.map(|i| r.event_name(i)), Some("#10"));
        assert_eq!(
            all(&r, e, &read),
            [
                "California Raisins",
                "Fester's Quest",
                "Gargoyle's Quest II",
                "Kid Icarus",
                "Mini Putt",
                "Monster Party",
                "Moon Crystal",
                "R.C. Pro-Am",
                "Tetris",
                "Uninvited",
            ]
            .map(Some)
        );
        // Read whole, off the replay's crop, each is itself in the pool too.
        for g in ["Kid Icarus", "R.C. Pro-Am", "Gargoyle's Quest II", "Tetris"] {
            assert_eq!(one(&r, None, g), Some(g));
        }
    }

    /// Nothing configured canonicalises nothing: a deployment without a
    /// roster file files every row under the name as read, as it always did.
    #[test]
    fn no_rosters_canonicalise_nothing() {
        let r = Rosters::default();
        assert!(r.is_empty());
        assert_eq!(r.identify(&["Astyanax", "Hebereke"]), None);
        assert_eq!(one(&r, None, "nax"), None);
    }

    #[test]
    fn a_duplicated_game_is_a_mistake_in_the_file() {
        let err = Rosters::parse(
            "[[event]]\nname = \"a\"\ngames = [\"Jaws\"]\n\
             [[event]]\nname = \"b\"\ngames = [\"jaws\"]\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("more than one event"), "{err}");
        assert!(Rosters::parse("[[event]]\nname = \"a\"\ngames = []\n").is_err());
        assert!(Rosters::parse("[[event]]\nname = \"\"\ngames = [\"Jaws\"]\n").is_err());
    }

    /// The board is read as the roster it holds ten of, and a randomized draw
    /// across all nine is read as none of them.
    #[test]
    fn a_board_is_the_roster_its_rows_fit() {
        let r = shipped();
        let named = |e: Option<usize>| e.map(|i| r.event_name(i).to_string());
        let numbered = [
            "Astyanax",
            "Castlevania Il",
            "Cowboy Kid",
            "nies Il",
            "Hebereke",
            "Little Samson",
            "anic Restaurant",
            "hadowgate",
            "olstice",
            "MNT Ill",
        ];
        assert_eq!(named(r.identify(&numbered)).as_deref(), Some("#4"));
        // The randomized day of 2026-07-17, ten games over five events.
        let drawn = [
            "Chip 'n Dale 2",
            "Blaster Master",
            "DuckTales",
            "Arkista's Ring",
            "Jaws",
            "Shadowgate",
            "D.S. Indy Heat",
            "River City Ransom",
            "Harry",
            "Super C",
        ];
        assert_eq!(r.identify(&drawn), None);
        // And a board nothing has been read off yet is nothing.
        assert_eq!(r.identify(&[]), None);
        assert_eq!(r.identify(&["Astyanax"]), None);
    }

    /// Inside a roster the net is wide: a fragment of a name is enough,
    /// because the ten hold one of each family.
    #[test]
    fn a_fragment_of_a_name_finds_it_inside_its_roster() {
        let r = shipped();
        let e4 = r.identify(&[
            "Astyanax",
            "Hebereke",
            "Cowboy Kid",
            "Solstice",
            "Shadowgate",
        ]);
        assert_eq!(e4.map(|i| r.event_name(i)), Some("#4"));
        for (read, want) in [
            ("nax", "Astyanax"),
            ("bereke", "Hebereke"),
            ("hadowgate", "Shadowgate"),
            ("olstice", "Solstice"),
            ("y Kid", "Cowboy Kid"),
            ("nies Il", "Goonies II"),
            ("tie Samson", "Little Samson"),
            ("anic Restaurant", "Panic Restaurant"),
            ("stievania Il", "Castlevania II"),
            ("MNT Ill", "TMNT III"),
            ("Castievania", "Castlevania II"),
            ("TMNT II", "TMNT III"),
        ] {
            assert_eq!(one(&r, e4, read), Some(want), "{read:?}");
        }
        // And a name off some other board is still nothing.
        assert_eq!(one(&r, e4, "Jurassic Park"), None);
    }

    /// The one roster holding a whole family is told apart by the numeral,
    /// even inside it, because the numeral is the rank's last word.
    #[test]
    fn the_event_that_holds_a_whole_family_still_reads_it_right() {
        let r = shipped();
        let e1 = r.identify(&[
            "Batman",
            "Castlevania",
            "Ninja Gaiden",
            "Ninja Gaiden II",
            "Ninja Gaiden Ill",
            "Super Mario Bros",
            "SMB2",
            "SMB3 (Warpless)",
            "Zelda",
            "Zelda Il",
        ]);
        assert_eq!(e1.map(|i| r.event_name(i)), Some("#1"));
        for (read, want) in [
            ("Ninja Gaiden", "Ninja Gaiden"),
            ("Ninja Gaiden Il", "Ninja Gaiden II"),
            ("Ninja Gaiden Ill", "Ninja Gaiden III"),
            ("inja Gaiden Ill", "Ninja Gaiden III"),
            ("Zelda", "Zelda"),
            ("Zelda Il", "Zelda II"),
            ("SMB2", "Super Mario Bros 2"),
            ("SMB 2", "Super Mario Bros 2"),
            ("SMB3 (Warpless)", "Super Mario Bros 3"),
        ] {
            assert_eq!(one(&r, e1, read), Some(want), "{read:?}");
        }
    }

    /// The event's ten games are distinct, so two of its rows may not come
    /// out as the same one.
    ///
    /// VOD 2824740806, verbatim: the last two rows are Zelda and Zelda II,
    /// the numeral survived on a minority of passes, and both rows settled on
    /// "Zelda". Read a row at a time they are both Zelda, and an 84:44 Zelda
    /// II went into Zelda's history.
    #[test]
    fn two_rows_of_one_event_may_not_be_the_same_game() {
        let r = shipped();
        let board = [
            "Batman",
            "Castlevania",
            "Ninja Gaiden",
            "Ninja Gaiden I!",
            "Ninja Gaiden Ill",
            "Super Mario Bros",
            "Super Mario Bros 2",
            "Super Marlo Bros 3",
            "Zelda",
            "Zelda",
        ];
        let e1 = r.identify(&board);
        assert_eq!(e1.map(|i| r.event_name(i)), Some("#1"));
        assert_eq!(
            all(&r, e1, &board),
            [
                Some("Batman"),
                Some("Castlevania"),
                Some("Ninja Gaiden"),
                Some("Ninja Gaiden II"),
                Some("Ninja Gaiden III"),
                Some("Super Mario Bros"),
                Some("Super Mario Bros 2"),
                Some("Super Mario Bros 3"),
                Some("Zelda"),
                Some("Zelda II"),
            ]
        );
        // Read a row at a time — which is what it did before — they are one
        // game twice.
        assert_eq!(one(&r, e1, "Zelda"), Some("Zelda"));
    }

    /// The game goes to the row that fits it best, wherever on the board that
    /// row sits, and the row that loses falls to its own next-best candidate.
    /// The answer does not depend on which row is looked at first.
    #[test]
    fn the_better_reading_takes_the_game_and_the_loser_takes_the_next() {
        let r = shipped();
        let e1 = r.identify(&["Batman", "Castlevania", "Zelda", "Zelda Il", "SMB2"]);
        assert_eq!(e1.map(|i| r.event_name(i)), Some("#1"));
        // "Zelda Il" is the exact reading of Zelda II and takes it; the bare
        // "Zelda" is left with Zelda — in either order.
        assert_eq!(
            all(&r, e1, &["Zelda", "Zelda Il"]),
            [Some("Zelda"), Some("Zelda II")]
        );
        assert_eq!(
            all(&r, e1, &["Zelda Il", "Zelda"]),
            [Some("Zelda II"), Some("Zelda")]
        );
        // A real contest, with a fallback: both rows want Zelda, the whole
        // name beats the fragment, and the fragment falls to Zelda II —
        // whichever end of the board it sits at.
        assert_eq!(
            all(&r, e1, &["Zelda", "elda"]),
            [Some("Zelda"), Some("Zelda II")]
        );
        assert_eq!(
            all(&r, e1, &["elda", "Zelda"]),
            [Some("Zelda II"), Some("Zelda")]
        );
    }

    /// A row that loses its game does not then take just anything: what is
    /// left has to fit it better than everything else left, or the row keeps
    /// the name as read. "inja Gaiden Ill" is a fragment of Ninja Gaiden and
    /// of Ninja Gaiden II alike, and with Ninja Gaiden III gone it is not a
    /// reading of either.
    #[test]
    fn a_loser_whose_next_two_candidates_are_level_takes_neither() {
        let r = shipped();
        let e1 = r.identify(&["Batman", "Castlevania", "Zelda", "Zelda Il", "SMB2"]);
        assert_eq!(
            all(&r, e1, &["Ninja Gaiden III", "inja Gaiden Ill"]),
            [Some("Ninja Gaiden III"), None]
        );
        assert_eq!(
            all(&r, e1, &["inja Gaiden Ill", "Ninja Gaiden III"]),
            [None, Some("Ninja Gaiden III")]
        );
    }

    /// A row with nothing acceptable left keeps the name as read rather than
    /// taking a game that is not its own. Three rows reading "Zelda" is two
    /// Zeldas and one row the caller records under the reading and counts.
    #[test]
    fn a_row_that_loses_every_game_keeps_the_name_as_read() {
        let r = shipped();
        let e1 = r.identify(&["Batman", "Castlevania", "Ninja Gaiden", "Zelda", "SMB2"]);
        assert_eq!(
            all(&r, e1, &["Zelda", "Zelda", "Zelda"]),
            [Some("Zelda"), Some("Zelda II"), None]
        );
        // A row with no legible name at all holds its place and takes
        // nothing, so the rows after it are not shifted onto its game.
        assert_eq!(
            r.assign(e1, &[None, Some("Zelda Il"), Some("Zelda")]),
            [None, Some("Zelda II"), Some("Zelda")]
        );
    }

    /// One game per row inside a roster, and NOT across the pool: a
    /// randomized draw is ten games out of ninety with no roster to say they
    /// are distinct, and rows that name the same family there are legitimate.
    #[test]
    fn a_board_no_roster_fits_may_name_one_game_twice() {
        let r = shipped();
        assert_eq!(
            all(&r, None, &["Jaws", "aws", "Jaws"]),
            [Some("Jaws"), Some("Jaws"), Some("Jaws")]
        );
    }

    /// Across the pool the sequel number has to agree exactly, which is the
    /// whole reason the roster is worked out first.
    #[test]
    fn across_the_pool_a_sequel_number_may_not_be_guessed() {
        let r = shipped();
        assert_eq!(one(&r, None, "Ninja Gaiden Ill"), Some("Ninja Gaiden III"));
        assert_eq!(one(&r, None, "Ninja Gaiden Il"), Some("Ninja Gaiden II"));
        assert_eq!(one(&r, None, "Ninja Gaiden"), Some("Ninja Gaiden"));
        assert_eq!(one(&r, None, "TMNT Ill"), Some("TMNT III"));
        assert_eq!(one(&r, None, "Duck Tales"), Some("Duck Tales"));
        assert_eq!(one(&r, None, "DuckTales"), Some("Duck Tales"));
        assert_eq!(one(&r, None, "Duck Tales 2"), Some("Duck Tales 2"));
        assert_eq!(one(&r, None, "Mega Man 5"), Some("Mega Man 5"));
        // A fragment with no number of its own belongs to whichever game has
        // none either, and there is one of those per family.
        assert_eq!(one(&r, None, "Castievania"), Some("Castlevania"));
        // The abbreviations he writes on a randomized board.
        assert_eq!(one(&r, None, "SMB2"), Some("Super Mario Bros 2"));
        assert_eq!(one(&r, None, "Leg of Wizard"), Some("LOTW"));
        assert_eq!(
            one(&r, None, "Kabuki Q Fighter"),
            Some("Kabuki Quantum Fighter")
        );
        assert_eq!(one(&r, None, "Harry"), Some("Hammerin' Harry"));
        assert_eq!(one(&r, None, "Kong 2"), Some("King Kong 2"));
        assert_eq!(one(&r, None, "aws"), Some("Jaws"));
        assert_eq!(one(&r, None, "Déja Vu"), Some("Déjà Vu"));
    }

    /// A reading that fits nothing, or two things equally, keeps the name as
    /// read: the row is recorded and reported, never guessed at.
    #[test]
    fn a_reading_that_fits_nothing_is_left_alone() {
        let r = shipped();
        assert_eq!(one(&r, None, "Previous Segment"), None);
        assert_eq!(one(&r, None, "Sum of Best Segments"), None);
        assert_eq!(one(&r, None, "Act 1"), None);
        assert_eq!(one(&r, None, "Ill"), None);
        assert_eq!(one(&r, None, "Some Game Nobody Played"), None);
    }

    #[test]
    fn a_name_is_reduced_to_its_stem_its_number_and_its_initials() {
        let k = Key::of("Ninja Gaiden Ill");
        assert_eq!(k.stem, "ninjagaiden");
        assert_eq!(k.sequel, Some(3));
        let k = Key::of("SMB3 (Warpless)");
        assert_eq!(k.stem, "smb");
        assert_eq!(k.sequel, Some(3));
        assert_eq!(k.initials, "smb3");
        assert!(k.acronym);
        assert_eq!(Key::of("Super Mario Bros 3").initials, "smb3");
        assert_eq!(Key::of("Kabuki Q Fighter").initials, "kqf");
        assert_eq!(Key::of("Kabuki Quantum Fighter").initials, "kqf");
        assert_eq!(Key::of("Leg of Wizard").initials, "low");
        assert_eq!(Key::of("LOTW").initials, "lotw");
        // A name that is only a numeral is not a name: nothing is left of it.
        let k = Key::of("Ill");
        assert_eq!(k.stem, "");
        assert_eq!(k.sequel, Some(3));
    }

    #[test]
    fn a_stretch_of_a_name_is_found_through_the_damage() {
        assert_eq!(infix_distance("nax", "astyanax"), 0);
        assert_eq!(infix_distance("stievania", "castlevania"), 1);
        assert_eq!(infix_distance("joumeytosilius", "journeytosilius"), 2);
        assert_eq!(infix_distance("", "astyanax"), 0);
        assert_eq!(infix_distance("zzzz", "astyanax"), 4);
    }

    /// The tall practice pane's header reads "Moon C stal": the word came
    /// apart and lost its letters at the break, one edit more than a name
    /// of nine letters forgives. The visible break buys that edit.
    #[test]
    fn a_word_that_came_apart_at_a_lost_letter_still_folds() {
        assert_eq!(
            canonical_any("Moon C stal").as_deref(),
            Some("Moon Crystal")
        );
        assert_eq!(
            canonical_any("Moon Crystal").as_deref(),
            Some("Moon Crystal")
        );
        // Without the break the same letters are just a damaged reading
        // that lost too much.
        assert_eq!(Key::of("Moon Cstal").breaks, 0);
        assert_eq!(rank(&Key::of("Moon Cstal"), &Key::of("Moon Crystal")), None);
        assert_eq!(Key::of("A Boy and His Blob").breaks, 1);
    }

    /// The shipped Big 20 list, as the prep page reads it: twenty games in
    /// race order, each with the goal beside it, plus where the rules are
    /// published and when the race is run.
    #[test]
    fn the_big20_race_ships_with_its_goals_in_race_order() {
        let (r, e) = super::big20().expect("the build ships a Big 20 roster");
        let lineup = r.lineup(e);
        assert_eq!(lineup.len(), 20, "twenty games make a Big 20");
        // Order is load-bearing: the page lists them as he will run them.
        assert_eq!(lineup[0].0, "Die Hard");
        assert_eq!(lineup[0].1, Some("Any% Beginner"));
        assert_eq!(lineup[19].0, "Moon Crystal");
        assert!(
            lineup.iter().all(|(_, goal)| goal.is_some()),
            "every game of a published race has a goal"
        );
        let (url, date) = r.event_source(e);
        assert!(url.is_some_and(|u| u.starts_with("https://")));
        assert_eq!(date, Some("2026-10-10"));
    }

    /// Goals are matched to games BY POSITION, so a list of the wrong
    /// length would attach each goal to a game it does not belong to —
    /// silently, and every one of them wrong from the first mismatch.
    /// It is refused instead.
    #[test]
    fn a_goals_list_of_the_wrong_length_is_refused() {
        // r##, not r#: the event name is "#1" and the `"#` in it would
        // close a single-hash raw string right there.
        let bad = r##"
            [[event]]
            name = "#1"
            games = ["Die Hard", "Jaws", "Faria"]
            goals = ["Any%", "Any%"]
        "##;
        let e = Rosters::parse(bad).expect_err("must not parse");
        assert!(format!("{e}").contains("by position"), "got: {e}");
        // And no goals at all stays fine: an Arcathlon roster has none.
        let ok = Rosters::parse(
            r##"
            [[event]]
            name = "#1"
            games = ["Die Hard", "Jaws"]
        "##,
        )
        .unwrap();
        assert_eq!(ok.lineup(0), vec![("Die Hard", None), ("Jaws", None)]);
    }

    /// A header the matcher places has to resemble the game it names: the
    /// row matcher's forgiveness is for a board of ten known names, and
    /// "a Mini" — the top of a Mini Putt header read mid-switch — was
    /// Mega Man 6 by it, with a run filed under that name.
    #[test]
    fn a_clipped_header_names_only_a_game_it_resembles() {
        let name = |s: &str| canonical_foreign(s).map(|(g, _)| g);
        assert_eq!(name("a Mini"), None);
        assert_eq!(name("Putt").as_deref(), Some("Mini Putt"));
        assert_eq!(name("Mint Putt").as_deref(), Some("Mini Putt"));
        assert_eq!(name("vited").as_deref(), Some("Uninvited"));
        // Four letters from the middle of a name are anybody's: what a
        // marathon board's header read on 2026-12-04.
        assert_eq!(name("Lema"), None);
        assert_eq!(name("vite"), None);
        assert_eq!(name("in tS"), None);
        assert_eq!(name("Megs Man").as_deref(), Some("Mega Man 6"));
        assert_eq!(
            name("ible Dragon Il").as_deref(),
            Some("Double Dragon II: The Revenge")
        );
        assert_eq!(
            name("Kiown in Night Mayor World").as_deref(),
            Some("Kid Klown in Night Mayor World")
        );
    }

    /// A foreign header with its numeral lost lands on the race's one game of
    /// that family; a name the race does not hold still goes through the
    /// pool with the sequel kept strict.
    #[test]
    fn a_foreign_header_is_folded_against_the_race_first() {
        let name = |s: &str| canonical_foreign(s).map(|(g, _)| g);
        assert_eq!(name("Mega Man").as_deref(), Some("Mega Man 6"));
        assert_eq!(
            name("New Ghostbusters").as_deref(),
            Some("New Ghostbusters II")
        );
        assert_eq!(
            name("New Ghostbusters Ii").as_deref(),
            Some("New Ghostbusters II")
        );
        assert_eq!(
            canonical_foreign("Mega Man")
                .and_then(|(_, c)| c)
                .as_deref(),
            Some("Big 20 #23"),
            "and it carries the race's category"
        );
        // Not in the race: the pool, strict. Zelda is Zelda, not Zelda II.
        assert_eq!(name("Zelda").as_deref(), Some("Zelda"));
        assert_eq!(canonical_foreign("Zelda").and_then(|(_, c)| c), None);
        assert_eq!(name("Some Game Nobody Listed"), None);
    }

    /// The Arcathlon rosters and the Big 20 list are separate files because
    /// `identify` assumes a game belongs to one event, and Mega Man 6 is in
    /// both. Nothing here may quietly merge them.
    #[test]
    fn the_two_shipped_lists_stay_separate() {
        let arca = Rosters::bundled().unwrap();
        let (big, e) = super::big20().unwrap();
        assert!(arca.event_by_name(super::BIG20_RACE).is_none());
        assert_eq!(big.size().0, 1, "the race file holds one event");
        // The overlap is real, which is why they are apart.
        assert!(big
            .lineup(e)
            .iter()
            .any(|(g, _)| arca.canonical(g) == Some("Mega Man 6")));
    }
    /// The board prints his split names, not the games' names: a damaged
    /// reading of "Flintstones" is within a letter of the split name and
    /// nowhere near "The Flintstones: Surprise at Dinosaur Peak". Measured:
    /// "Funtstones", "Kid Kiown" and a bare "World" filed as read.
    #[test]
    fn the_boards_own_spelling_names_the_game() {
        let r = Rosters::parse(include_str!("../assets/big20-roster.toml")).unwrap();
        let e = r.event_by_name("#23").unwrap();
        let name = |read: &str| r.assign(Some(e), &[Some(read)])[0];
        assert_eq!(
            name("Funtstones"),
            Some("The Flintstones: Surprise at Dinosaur Peak")
        );
        assert_eq!(name("Kid Kiown"), Some("Kid Klown in Night Mayor World"));
        assert_eq!(
            name("World"),
            Some("Parallel World"),
            "the board's row, not the tail of Kid Klown's name"
        );
        assert_eq!(name("Celeste Mario"), Some("Celeste Mario's Zap n Dash"));
        assert_eq!(name("Mydlide"), Some("Hydlide"));
        // The pane's header prints the full name, and that still fits.
        assert_eq!(
            name("Kiown in Night Mayor World"),
            Some("Kid Klown in Night Mayor World")
        );
        assert!(r.ordered(e), "the race is run in the order listed");
        assert_eq!(r.position(e, "Jaws"), Some(18));
        assert_eq!(r.position(e, "Die Hard"), Some(0));
        assert!(r.any_ordered());
    }

    /// The board spellings are matched to the games by position, like the
    /// goals: a list of another length is refused rather than misaligned.
    #[test]
    fn a_board_list_of_the_wrong_length_is_refused() {
        let text = r#"
[[event]]
name = "one"
games = ["Die Hard", "Pac-Mania"]
board = ["Die Hard"]
"#;
        let err = Rosters::parse(text).unwrap_err().to_string();
        assert!(err.contains("board spellings"), "{err}");
    }

    /// The shipped Arcathlon file is read from disk, strictly, by whatever
    /// binary the replay and audit scripts are handed, and between a merge
    /// and the rollout after it that is the build before. So the file keeps
    /// to the keys every build since the rosters were written has known: a
    /// top-level `titles` list stopped `replay-arcathlon.sh` and
    /// `audit-arcathlon.sh` under the deployed build until this moved to
    /// [`EVENT_TITLES`]. A new key ships in the binary first and in the file
    /// after a rollout, like a field of `live.toml`.
    #[test]
    fn the_shipped_arcathlon_file_keeps_to_keys_an_older_build_reads() {
        let file: toml::Table = include_str!("../assets/arcathlon-rosters.toml")
            .parse()
            .expect("toml");
        assert_eq!(file.keys().collect::<Vec<_>>(), ["event"]);
        for e in file["event"].as_array().expect("events") {
            let keys: Vec<&String> = e.as_table().expect("an event").keys().collect();
            assert!(
                keys.iter().all(|k| ["name", "games"].contains(&k.as_str())),
                "{keys:?}"
            );
        }
        for t in ["Arcathlon #6", "Randomized Areathion", "thion #2"] {
            assert!(event_title(t), "{t}");
        }
        assert!(!event_title("Ninja Gaiden (NES)"));
    }
}
