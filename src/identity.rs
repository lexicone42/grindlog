//! Whether the pane is showing the tracked game's board.
//!
//! The bot used to take this on trust. It watched one channel, the channel
//! ran one game, and the stream's title was there to confirm it. Both
//! premises are gone: he streams a twenty-game rotation, and the title he
//! types ("Big 20 practice") names no game at all. On the first such
//! broadcast the bot filed another game's resets as Ninja Gaiden attempts
//! 3138 and 3139, having already read and logged the pane saying it was
//! timing something else.
//!
//! So ask the board, which is the machine's own record rather than the
//! streamer's prose. It carries four things that say what it is timing,
//! and each of them is wrong sometimes:
//!
//! * **The header.** LiveSplit prints the game above the category, and
//!   [`board::title_lines`](crate::board::title_lines) reads it. But it
//!   comes back "Ninja Garden", "Ninja Gaiden (NES", "Ninja (NES)", or
//!   below the confidence gate and not at all. A replay of one real
//!   twenty-minute Ninja Gaiden window read it wrong four times.
//! * **The category** under it, which is a field of its own: "Any%
//!   (Beginner)" is not "Any%". But it goes illegible with the header it
//!   shares a corner with.
//! * **The attempt counter.** LiveSplit counts attempts per splits file
//!   and only ever counts up, so the highest attempt a game has reached is
//!   a floor under any later reading of that game's board: a pane counting
//!   28971 for a game that reached 97080 is a different file. But a runner
//!   who starts a fresh splits file drops his own counter to 1, and that
//!   is a new season, not a new game — and a fresh replay database has no
//!   floor to compare against at all.
//! * **The row names.** "Act 1" through "Act 6" is what this game's board
//!   says down its left edge. But the name column is the first thing to go
//!   illegible, and a board read through a scene change has no names at
//!   all.
//!
//! Each failure above trips exactly one of the four, so none of them
//! convicts alone and any two convict together. That is the whole rule.
//! Silence is not evidence: a board nobody can read leaves the verdict
//! where it stood, which is what an ad break, a scene change and a webcam
//! over the pane all look like.
//!
//! Two signals is not a number picked for comfort. On the Big 20 board the
//! header, the category and the counter all disagree with Ninja Gaiden at
//! once, while every way the pane has been seen to lie disagrees in one
//! field only.
//!
//! One case defeated that rule and had to be answered differently. A board
//! whose category is the same generic "Any%" the tracked game uses, and
//! whose counter and rows are illegible, disagrees on its header alone —
//! and so does a REAL broadcast whose header came back "With)" or "Ninja
//! Gasden (NES)". Same shape, opposite meaning, so no threshold separates
//! them; counting the passes is what showed that, before a threshold was
//! changed on a guess.
//!
//! What separates them is not how many signals but WHICH game. "Klown in
//! Night Mayor World" is a game on a list this build ships; "With)" is
//! nothing at all. So a header matching a known other game contributes a
//! second signal of its own ([`Signal::NamedAnother`]), and recognising
//! the other game is positive evidence where failing to recognise this one
//! is only an absence. The lists are the Arcathlon rosters and the Big 20
//! race; a deployment with neither simply never fires that signal.

use crate::board::{self, Board};
use crate::config::Config;
use crate::signature::same_label;

/// One thing the board says about what it is timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Signal {
    /// The game named in the pane's header.
    Header,
    /// The category named under it.
    Category,
    /// LiveSplit's per-splits-file attempt counter.
    Counter,
    /// The names down the left edge of the split rows.
    Rows,
    /// The header names a game we have a list for, and it is not this
    /// one. Distinct from Header so a log line says which happened.
    NamedAnother,
}

impl Signal {
    pub fn label(self) -> &'static str {
        match self {
            Signal::Header => "header",
            Signal::Category => "category",
            Signal::Counter => "counter",
            Signal::Rows => "rows",
            Signal::NamedAnother => "names a known game",
        }
    }
}

/// What one pane pass makes of the board, as the signals that spoke for
/// the tracked game and the signals that spoke against it. A signal that
/// could not be read appears in neither.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    pub for_it: Vec<Signal>,
    pub against: Vec<Signal>,
    /// The known game the header matched, canonically spelled, when it
    /// matched one that is not the tracked game. This is what makes
    /// tracking another game possible rather than merely refusing to
    /// mis-record it: the board says "ible Dragon Il: The Revenge" and the
    /// roster says that is Double Dragon II: The Revenge.
    pub named: Option<String>,
    /// What a run of that game is filed under, when the roster that named
    /// it says (an event's `category`). None means the deployment's
    /// `game.other_category` — the fallback for a rostered game whose event
    /// does not name one.
    pub named_category: Option<String>,
}

impl Reading {
    /// Whether this pass speaks for the tracked game with nothing against.
    pub fn acquits(&self) -> bool {
        !self.for_it.is_empty() && self.against.is_empty()
    }

    /// The signals against, for a log line: "header, counter".
    pub fn describe_against(&self) -> String {
        self.against
            .iter()
            .map(|s| s.label())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The whole pass in one line: "header, category against; counter
    /// for". Stable for a given set of signals, so the caller can log it
    /// once per distinct shape instead of once a minute.
    pub fn describe(&self) -> String {
        let side = |v: &[Signal], word| {
            (!v.is_empty()).then(|| {
                format!(
                    "{} {word}",
                    v.iter().map(|s| s.label()).collect::<Vec<_>>().join(", ")
                )
            })
        };
        match (side(&self.against, "against"), side(&self.for_it, "for")) {
            (None, None) => "nothing legible".to_string(),
            (a, f) => [a, f].into_iter().flatten().collect::<Vec<_>>().join("; "),
        }
    }
}

/// What one pass amounts to once the threshold is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing legible said anything either way.
    Silent,
    /// Spoke for the tracked game with nothing against it.
    Clear,
    /// Enough against to suspend, on its own or with the pass before it.
    Convicting,
    /// Something against, but not enough to act on.
    ///
    /// The one worth counting. A board whose category is the generic
    /// "Any%" the tracked game also uses, and whose rows and counter are
    /// illegible, disagrees on its header alone and lands here — and
    /// until this existed it left no trace in the log at all, so the one
    /// shape that can quietly record another game as this one was also
    /// the one shape nothing reported.
    Undecided,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Silent => "silent",
            Verdict::Clear => "clear",
            Verdict::Convicting => "convicting",
            Verdict::Undecided => "undecided",
        }
    }
}

/// How the passes of one session came out, for the closing line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub silent: u32,
    pub clear: u32,
    pub convicting: u32,
    pub undecided: u32,
}

impl Tally {
    pub fn describe(&self) -> String {
        format!(
            "{} clear, {} convicting, {} undecided, {} silent",
            self.clear, self.convicting, self.undecided, self.silent
        )
    }
}

/// The tracked game as its board looks: what the header should say, what
/// the rows should be called, and the highest attempt the game has already
/// reached.
#[derive(Debug, Clone)]
pub struct Fingerprint {
    game: String,
    category: String,
    acts: Vec<String>,
    attempts: Option<i64>,
}

impl Fingerprint {
    /// Take the fingerprint from the config and the game's own history.
    /// `attempts` is the highest attempt counter this game has been seen
    /// at — `MAX(ls_attempt)` for it — and None before it has been seen at
    /// all, which mutes the counter signal rather than guessing.
    pub fn of(cfg: &Config, attempts: Option<i64>) -> Self {
        Self {
            game: cfg.game.name.clone(),
            category: cfg.game.category.clone(),
            acts: cfg.game.acts.iter().map(|a| a.name.clone()).collect(),
            attempts: attempts.filter(|&n| n > 0),
        }
    }

    /// Read one pane pass. `title` and `category` are the header's two
    /// lines as the pane reader got them, either of which is None when it
    /// was unreadable.
    pub fn read(&self, title: Option<&str>, category: Option<&str>, b: &Board) -> Reading {
        self.read_voted(title, category, b, None)
    }

    /// [`read`](Self::read), with the game a [`TitleVote`] has settled the
    /// header on, if any: a header the rosters cannot place but the vote
    /// has, which then names another game as a roster match would.
    pub fn read_voted(
        &self,
        title: Option<&str>,
        category: Option<&str>,
        b: &Board,
        voted: Option<&(String, Option<String>)>,
    ) -> Reading {
        let mut r = Reading::default();
        self.header(title, voted, &mut r);
        self.category(category, &mut r);
        self.counter(b, &mut r);
        self.rows(b, &mut r);
        r
    }

    /// The category under the header is a field of its own, and the one
    /// that carries a fresh replay through: a per-VOD database has no
    /// attempt history to compare a counter against, and a board caught
    /// at 480p often has no legible row names, which on the Big 20 stream
    /// left the header alone against the whole rule.
    ///
    /// Compared on edit distance and never on containment, because
    /// containment is what makes "Any% (Beginner)" look like "Any%" — the
    /// exact pair this has to tell apart. OCR's damage to a category is
    /// its punctuation ("Any“", "Any’:"), which survives the comparison
    /// because punctuation is stripped before it.
    fn category(&self, read: Option<&str>, r: &mut Reading) {
        let norm = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let (Some(seen), want) = (read.map(norm), norm(&self.category)) else {
            return;
        };
        if seen.is_empty() || want.is_empty() {
            return;
        }
        if seen == want || board::edit_close(&seen, &want) {
            r.for_it.push(Signal::Category);
        } else {
            r.against.push(Signal::Category);
        }
    }

    /// The header names this game, or names another one. A header that
    /// reads as a category names no game and says nothing: "Any%
    /// (Beginner)" is true of a thousand boards.
    ///
    /// A header that matches a game on the KNOWN list is worth more than
    /// one that merely fails to match this game, and the difference is the
    /// whole reason the list is loaded. Counting passes showed why: a real
    /// Ninja Gaiden broadcast produces "header against" all by itself,
    /// from readings like "With)" and "Ninja Gasden (NES)", and so does a
    /// board that is genuinely another game. Same shape, opposite meaning,
    /// so no threshold can separate them — but "Klown in Night Mayor
    /// World" IS Kid Klown, and "With)" is nothing at all. Recognising the
    /// other game is positive evidence where failing to recognise this one
    /// is only an absence.
    fn header(
        &self,
        title: Option<&str>,
        voted: Option<&(String, Option<String>)>,
        r: &mut Reading,
    ) {
        let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) else {
            return;
        };
        if t.chars().filter(|c| c.is_alphabetic()).count() < 3 {
            return;
        }
        if board::game_matches(t, &self.game) {
            r.for_it.push(Signal::Header);
            return;
        }
        r.against.push(Signal::Header);
        if let Some((g, cat)) = self.recognise(t) {
            r.against.push(Signal::NamedAnother);
            r.named = Some(g);
            r.named_category = cat;
        } else if let Some((g, cat)) = voted {
            r.against.push(Signal::NamedAnother);
            r.named = Some(g.clone());
            r.named_category = cat.clone();
        }
    }

    /// Which known game this header is, canonically spelled.
    ///
    /// Through the ROSTER's matcher rather than a name comparison, because
    /// the damage is severe and structured: the pane clips leading
    /// characters, so "Double Dragon II: The Revenge" arrives as "ible
    /// Dragon Il: The Revenge" and "ble Dragon ll; The Revenge" — 21
    /// spellings in one afternoon. A plain edit-distance test folds the
    /// mild ones and misses the rest. The roster net was built for exactly
    /// this and keeps the sequel number strict, so it will not quietly
    /// turn a II into a III.
    ///
    /// The tracked game is excluded: it appears on these lists too (Ninja
    /// Gaiden is one of Arcathlon #1's ten), and its own name must never
    /// come back as "another game".
    ///
    /// Returns the name AND what a run of that game is filed under, both
    /// from the SAME roster: an event's category is a property of the event
    /// that lists the game, so it has to be read off whichever roster
    /// actually matched rather than looked up again afterwards.
    fn recognise(&self, t: &str) -> Option<(String, Option<String>)> {
        // The race roster first, inside-roster, then the pools strict: see
        // `roster::canonical_foreign` for why that order and those terms.
        crate::roster::canonical_foreign(t).filter(|(g, _)| !board::game_matches(g, &self.game))
    }

    /// The counter sits at or above the floor this game has already
    /// reached, or far below it. "Far" is half, which no misread of a
    /// five-digit counter reaches by dropping a digit's value and every
    /// change of splits file clears by a mile.
    fn counter(&self, b: &Board, r: &mut Reading) {
        let (Some(floor), Some(seen)) = (self.attempts, counter_value(b)) else {
            return;
        };
        if seen * 2 < floor {
            r.against.push(Signal::Counter);
        } else {
            r.for_it.push(Signal::Counter);
        }
    }

    /// The rows are called what this game's acts are called. One row
    /// matching is enough to speak for it; speaking against it takes two
    /// legible names that match nothing, because a single stray word read
    /// off the gameplay behind a transparent pane is not a board.
    fn rows(&self, b: &Board, r: &mut Reading) {
        if self.acts.is_empty() {
            return;
        }
        let names: Vec<&str> = b
            .rows
            .iter()
            .filter_map(|row| row.name.as_deref())
            .map(str::trim)
            .filter(|n| n.chars().filter(|c| c.is_alphabetic()).count() >= 2)
            .collect();
        let hits = names
            .iter()
            .filter(|n| self.acts.iter().any(|a| same_label(&norm(n), &norm(a))))
            .count();
        if hits > 0 {
            r.for_it.push(Signal::Rows);
        } else if names.len() >= 2 {
            r.against.push(Signal::Rows);
        }
    }
}

/// A row name or act name reduced for comparison: lowercase, its
/// punctuation gone, its trailing number kept because "Act 1" and "Act 2"
/// are the same label to [`same_label`] either way.
fn norm(s: &str) -> String {
    let mut out = String::new();
    let mut space = true;
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    out.trim_end().to_string()
}

/// The attempt counter as a number. It is read as text and comes back with
/// stray punctuation, so take the digits; a reading with none is no
/// reading.
fn counter_value(b: &Board) -> Option<i64> {
    let digits: String = b
        .counter
        .as_deref()?
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().ok().filter(|&n: &i64| n > 0)
}

/// The standing verdict on the pane, with the hysteresis that keeps one
/// bad pass from costing a broadcast.
///
/// Recording starts allowed: a bot that has read nothing yet must not sit
/// out the run it was started for. It stops after two consecutive passes
/// that convict, so a single frame caught mid-scene-change is not enough,
/// and starts again on the first pass that speaks for the game with
/// nothing against it — the same shape as the title check it replaces,
/// which was written after one garbled read took a whole broadcast with
/// it.
/// `game.require_title_match` lives on as the strict setting: it lowers
/// the bar to one signal, so a header naming another game suspends on its
/// own. Off — the default, and what the reference deployment runs — two
/// signals must agree.
/// Convicting passes, with no acquittal between, that suspend the gate. The
/// same at either strictness: `threshold` is signals per pass, not passes.
const CONVICTING_PASSES: u32 = 2;

#[derive(Debug, Clone)]
pub struct Identity {
    ok: bool,
    convicting: u32,
    threshold: usize,
    tally: Tally,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            ok: true,
            convicting: 0,
            threshold: 2,
            tally: Tally::default(),
        }
    }
}

impl Identity {
    pub fn new(cfg: &Config) -> Self {
        Self {
            threshold: if cfg.game.require_title_match { 1 } else { 2 },
            ..Self::default()
        }
    }

    /// Whether the pane may be recorded from.
    pub fn ok(&self) -> bool {
        self.ok
    }

    /// Whether one pass is enough to convict at this strictness.
    pub fn convicts(&self, r: &Reading) -> bool {
        r.against.len() >= self.threshold
    }

    /// What this pass amounts to, before any hysteresis.
    pub fn verdict(&self, r: &Reading) -> Verdict {
        if self.convicts(r) {
            Verdict::Convicting
        } else if !r.against.is_empty() {
            Verdict::Undecided
        } else if r.acquits() {
            Verdict::Clear
        } else {
            Verdict::Silent
        }
    }

    /// How this session's passes have come out so far.
    pub fn tally(&self) -> Tally {
        self.tally
    }

    /// How far the convicting passes have gone toward suspending: (passes
    /// counted since the last acquittal, capped at the passes it takes; the
    /// passes it takes). Read-only, for the log: on 2026-12-15 the one record
    /// that a pass at 23:42:27 had convicted was a session event, and nothing
    /// said it was 1 of the 2 that suspend.
    ///
    /// Not `threshold`: that is how many SIGNALS make one pass convict (one
    /// under `require_title_match`), and the passes are two at either
    /// strictness. Reporting it would have said "1/1 toward suspending" of a
    /// strict gate's first pass, which suspends nothing.
    pub fn conviction(&self) -> (u32, u32) {
        (self.convicting.min(CONVICTING_PASSES), CONVICTING_PASSES)
    }

    /// Fold in one pane pass. Returns the new verdict when it changed, so
    /// the caller logs a transition and not a heartbeat.
    pub fn observe(&mut self, r: &Reading) -> Option<bool> {
        match self.verdict(r) {
            Verdict::Silent => self.tally.silent += 1,
            Verdict::Clear => self.tally.clear += 1,
            Verdict::Convicting => self.tally.convicting += 1,
            Verdict::Undecided => self.tally.undecided += 1,
        }
        if self.convicts(r) {
            self.convicting += 1;
        } else if r.acquits() {
            self.convicting = 0;
        }
        let ok = if self.convicting >= CONVICTING_PASSES {
            false
        } else if r.acquits() {
            true
        } else {
            self.ok
        };
        let changed = ok != self.ok;
        self.ok = ok;
        changed.then_some(ok)
    }
}

/// How many passes a title has to read as one game before it names it.
/// Passes are a minute apart; a game he plays for an evening reads its
/// header hundreds of times.
const TITLE_VOTES: u32 = 3;

/// How long a title not seen again keeps its votes. A twenty-game day puts
/// a new header up every ten minutes, and an earlier game's cluster must
/// not be revived by one stray misread of a later one.
const TITLE_MEMORY_MS: i64 = 15 * 60 * 1000;

/// How many passes a category line nobody has met — not the game's own, not
/// a spelling in use — has to read on before it is believed.
const MET_PASSES: i64 = 3;

/// Words a header prints when it is a category and not a game: a pane of
/// one row read "Traditional" for its title (Mini Putt's), and a title
/// that reads as a category names no game.
const CATEGORY_WORDS: [&str; 10] = [
    "any",
    "traditional",
    "warpless",
    "glitchless",
    "nmg",
    "lowpercent",
    "allbosses",
    "beginner",
    "sandbox",
    "practice",
];

/// A header read the same way on several passes, for `follow_title = "any"`:
/// what names a game no roster lists. The readings cluster by what two
/// readings of one name share (`roster::fold_title`: the stem within a
/// fifth of its length in edits, the sequel number equal), so "Dragon
/// Warrior II", "Dragon Warrior Il" and "Dragon Warnor II" are one game; the
/// game's spelling is the one read most, longer and then alphabetical on a
/// tie, with its sequel printed as the roman numeral the readings agree on;
/// its category is the line under the header read most, when that line
/// reads at all.
///
/// What it refuses, each the way a misread of the tracked game's own header
/// (or of a board that is nothing) would otherwise have become a game:
/// a title that matches the tracked game or is a fragment of it ("Nin
/// Gaid"); one that names a `[[games]]` alias (the race, an Arcathlon); one
/// the rosters already name (the roster's answer wins); one under five
/// letters or without a three-letter word; one that reads as a category
/// ("Traditional", anything with a percent sign); and any header over
/// fewer than two split rows.
///
/// A reading the dictionary of known games (`crate::known`) can place is a
/// vote for that game under the dictionary's spelling, whatever the pane
/// did to it: "te Mano s Za if Dashl" is Celeste Mario's Zap n Dash,
/// "Foster s Quast" is Fester's Quest. A reading two known games fit
/// ("Quest"), or one too weak for the dictionary ("to Za fu Dashl"), is the
/// game this pane was last named as when it fits that one, and nothing
/// otherwise; a `[[games]]` board's clipped name ("thion 2") is nothing.
#[derive(Debug, Default)]
pub struct TitleVote {
    clusters: Vec<Cluster>,
    /// The game the rosters last named on this pane, and when: a pane the
    /// rosters named Kid Klown in Night Mayor World ten minutes ago and now
    /// read "Mayor vvorid" is still that pane. See [`TitleVote::continuity`].
    roster_seen: Option<(String, Option<String>, i64)>,
    /// The line read under that header, as read, for filing: "Any%",
    /// Excitebike's "Selection A".
    roster_line: Option<String>,
    /// Every category the database already holds a run under, by spelling,
    /// and the race's goals: what a line read off a pane is snapped to, and
    /// what a header that is really a category line is refused as.
    known_categories: Vec<(String, i64)>,
    /// The games a damaged header may be read as: the rosters', the curated
    /// list's and the database's well-evidenced names, so one game keeps
    /// one history across days however the pane damaged its header today.
    games: crate::known::Known,
    /// The known game the dictionary last placed a settled reading on, and
    /// when: what a reading too weak for the dictionary is measured against.
    /// Only a reading the dictionary placed, or all but placed, renews it,
    /// so a pane that moved on to a game nobody lists is not held for longer
    /// than the vote's memory by readings that merely resemble the old one.
    pane: Option<(String, i64)>,
}

#[derive(Debug)]
struct Cluster {
    /// The dictionary's name, when the readings are a known game's.
    known: Option<String>,
    stem: String,
    sequel: Option<u32>,
    spellings: std::collections::HashMap<String, u32>,
    categories: std::collections::HashMap<String, u32>,
    votes: u32,
    /// The passes the rosters named this game on the pane, for a game its
    /// roster gives no category: counted with the votes for naming the game
    /// and for what its category is, so a game's clean reads (the roster's
    /// road) and its damaged ones (the vote's) are one tally. Not for
    /// [`TitleVote::settled`], which is the vote's own word against the
    /// matcher's.
    roster_votes: u32,
    last_ms: i64,
}

impl TitleVote {
    /// Fold in one pane pass. Returns the game and category the header
    /// names, once it has named them on enough passes.
    pub fn observe(
        &mut self,
        title: Option<&str>,
        subtitle: Option<&str>,
        rows: usize,
        cfg: &Config,
        at_ms: i64,
    ) -> Option<(String, Option<String>)> {
        self.clusters
            .retain(|c| at_ms - c.last_ms <= TITLE_MEMORY_MS);
        let title = title.map(str::trim).filter(|t| !t.is_empty())?;
        if !could_be_another_game(title, rows, cfg) {
            return None;
        }
        // A header that reads as a category the database holds or a goal of
        // the race is a category line read as the title ("Tradrional" over
        // Mini Putt's pane), not a game.
        if self
            .known_categories
            .iter()
            .any(|(c, _)| same_category(title, c))
        {
            return None;
        }
        use crate::known::Snap;
        let pane = self.pane_game(at_ms);
        // A name the database gave is evidence, not a spelling anybody
        // checked: what the rosters or the dictionary named this pane
        // minutes ago speaks before it.
        let snap = match self.games.snap(title) {
            Snap::Whole(i) | Snap::Piece(i)
                if self.games.game(i).database
                    && (self.continuity(title, at_ms).is_some()
                        || pane.is_some_and(|p| p != i && self.games.still(title, p))) =>
            {
                Snap::Unknown
            }
            snap => snap,
        };
        // A known game's name read whole is that game, whatever the rosters
        // named this pane before; anything less and the rosters' memory of
        // the pane speaks first.
        if !matches!(snap, Snap::Whole(_)) && self.continuity(title, at_ms).is_some() {
            return None;
        }
        // The known game the reading is a vote for, and whether the
        // dictionary placed it alone or the pane's memory had to.
        let (known, by_memory) = match snap {
            Snap::Whole(i) | Snap::Piece(i) => (Some(i), false),
            // Damage, and nobody's in particular unless the pane says whose.
            Snap::Several(fits) => (Some(pane.filter(|p| fits.contains(p))?), true),
            Snap::Unknown => {
                match pane.filter(|p| {
                    self.games.still(title, *p) || self.games.is_category_line_of(title, *p)
                }) {
                    Some(p) => (Some(p), true),
                    // Some known game's category line, on a pane not named
                    // as it: still a category line, and no game.
                    None if self.games.category_line(title).is_some() => return None,
                    None => (None, false),
                }
            }
        };
        let known = match known {
            // A board's name, clipped ("thion 2"): the board, not a game.
            Some(i) if self.games.game(i).alias => return None,
            Some(i) => Some(self.games.game(i).name.clone()),
            None if !plausible_spelling(title) => return None,
            None => None,
        };
        let (stem, sequel) = crate::roster::fold_title(known.as_deref().unwrap_or(title));
        if stem.is_empty() {
            return None;
        }
        let spelling = known
            .clone()
            .unwrap_or_else(|| display_spelling(title, sequel));
        // The category as it will be filed: letters, digits and the percent
        // sign, single spaces. OCR's damage to a category is its punctuation
        // ("Any% No 'Wild Warp"), and a stray mark must not make a spelling
        // of its own that wins a tie by being longer. Then snapped to a
        // spelling in use, the game's own first: the vote's categories were
        // the one place a line was filed as read, and "NTSC Giitchless is",
        // "Any% c" and "Celuxe" were each a category of their game.
        let category = self.vote_line(known.as_deref(), subtitle);
        // Within a fifth of its length of any spelling the cluster has seen:
        // a header clipped at the left ("rystalis", "ystalis", "ystalls")
        // drifts two edits from the first reading and one from the last, and
        // compared with the first alone the clipped readings of one game made
        // three games of it. A known game's readings are one cluster by name.
        let i = match self.clusters.iter().position(|c| match &known {
            Some(k) => c.known.as_ref() == Some(k),
            None => {
                c.known.is_none()
                    && c.sequel == sequel
                    && (c.stem == stem
                        || board::edit_close(&c.stem, &stem)
                        || c.spellings
                            .keys()
                            .any(|s| board::edit_close(&crate::roster::fold_title(s).0, &stem)))
            }
        }) {
            Some(i) => i,
            None => {
                self.clusters.push(Cluster {
                    known: known.clone(),
                    stem: stem.clone(),
                    sequel,
                    spellings: Default::default(),
                    categories: Default::default(),
                    votes: 0,
                    roster_votes: 0,
                    last_ms: at_ms,
                });
                self.clusters.len() - 1
            }
        };
        let c = &mut self.clusters[i];
        *c.spellings.entry(spelling).or_insert(0) += 1;
        if let Some(cat) = category {
            *c.categories.entry(cat).or_insert(0) += 1;
        }
        c.votes += 1;
        // The pane was named as this game minutes ago: that stands in for
        // the passes a reading otherwise has to repeat on.
        if by_memory {
            c.votes = c.votes.max(TITLE_VOTES);
        }
        c.last_ms = at_ms;
        if c.votes + c.roster_votes < TITLE_VOTES {
            return None;
        }
        // The memory runs from a reading the dictionary placed, or one it
        // all but did (`Known::nearly`): on 2026-10-27 the pane read
        // Celeste Mario's Zap n Dash clean four times in seven hours, and
        // a memory only those renewed ran out between them.
        if let Some(k) = &known {
            if !by_memory
                || self
                    .games
                    .named(k)
                    .is_some_and(|i| self.games.nearly(title, i))
            {
                self.pane = Some((k.clone(), at_ms));
            }
        }
        let c = &self.clusters[i];
        Some(self.resolve(c))
    }

    /// The known game this pane was last named as within the vote's memory,
    /// by the dictionary or by the rosters, whichever was later.
    fn pane_game(&self, at_ms: i64) -> Option<usize> {
        let fresh = |t: i64| at_ms - t <= TITLE_MEMORY_MS;
        let voted = self.pane.as_ref().filter(|(_, t)| fresh(*t));
        let roster = self.roster_seen.as_ref().filter(|(_, _, t)| fresh(*t));
        let name = match (voted, roster) {
            (Some((v, vt)), Some((r, _, rt))) => {
                if vt >= rt {
                    v
                } else {
                    r
                }
            }
            (Some((v, _)), None) => v,
            (None, Some((r, _, _))) => r,
            (None, None) => return None,
        };
        self.games.named(name)
    }

    /// What a cluster with enough votes names. A known game is itself,
    /// spelled as the dictionary spells it — filed as the rosters file it
    /// when they list it under a category of their own (the race), so a
    /// game has one answer whether its header read clean (the roster
    /// matcher) or damaged (here), and under the line read below the header
    /// otherwise: a curated title, and a game of an Arcathlon, whose roster
    /// has no category to give and whose clean header the gate files under
    /// that line too (`app::apply_identity`). A spelling nobody knows, three
    /// readings agreeing on it, within a third of its length of exactly one
    /// game of the race, is that game ("MONSIer rary" is Monster Party,
    /// which the matcher could not place from one read); else it is the
    /// spelling read most. One answer for the pass that settles the vote
    /// and for every later pass that asks what settled: the second Monster
    /// Party run was filed under the raw spelling by the latter while the
    /// first had the game.
    fn resolve(&self, c: &Cluster) -> (String, Option<String>) {
        if let Some(i) = c.known.as_deref().and_then(|k| self.games.named(k)) {
            let g = self.games.game(i);
            return match &g.roster {
                // A roster with a category of its own (the race) files the
                // game under it; an event that gives its games none (an
                // Arcathlon) leaves the game under the line his pane prints,
                // as a curated title is. One of the game's own categories
                // is never noise, on however few of the passes it read: a
                // damaged Kid Icarus header whose "Any%" stopped reading
                // went to `other_category` once the passes without it
                // outnumbered the passes with.
                Some(Some(category)) => (g.name.clone(), Some(category.clone())),
                Some(None) | None => (g.name.clone(), Self::line_read(g, c)),
            };
        }
        let name = c.name();
        if let Some(near) = crate::roster::near_race_game(&name) {
            return near;
        }
        (name, c.category())
    }

    /// The line a known game's cluster has read under its header: the one
    /// read most, or the game's own category read most.
    fn line_read(g: &crate::known::Game, c: &Cluster) -> Option<String> {
        c.category().or_else(|| {
            let mut own = c.categories.clone();
            own.retain(|k, _| g.categories.contains(k));
            most_read(&own)
        })
    }

    /// The line under a header as a vote for the game's category: letters,
    /// digits and the percent sign, single spaces, three letters at least,
    /// snapped to a spelling in use, the game's own first.
    fn vote_line(&self, known: Option<&str>, subtitle: Option<&str>) -> Option<String> {
        subtitle
            .map(|s| {
                s.chars()
                    .map(|c| {
                        if c.is_alphanumeric() || c == '%' {
                            c
                        } else {
                            ' '
                        }
                    })
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| s.chars().filter(|c| c.is_alphabetic()).count() >= 3)
            .map(|s| self.settle_line(known, &s, false))
    }

    /// The category the passes so far have read under the header of known
    /// game `game`, whose roster gives it none — the roster's passes and
    /// the vote's in one tally, once there are enough of them. What the
    /// gate files such a game under whichever road named it this pass: on
    /// 2026-11-05 a Gargoyle's Quest II header the matcher read clean stood
    /// over "Ary", "Ary is" and "Ary%" on two dozen passes, each a category
    /// of the run that closed on it, while the same line under a damaged
    /// header was outvoted to the game's "Any%".
    pub fn tallied_category(&self, game: &str) -> Option<String> {
        let g = self.games.game(self.games.named(game)?);
        if matches!(g.roster, Some(Some(_))) {
            return None;
        }
        let c = self
            .clusters
            .iter()
            .find(|c| c.known.as_deref() == Some(game))?;
        (c.votes + c.roster_votes >= TITLE_VOTES)
            .then(|| Self::line_read(g, c))
            .flatten()
    }

    /// The game the latest cluster with enough votes names, if any, whether
    /// or not this pass voted: what a clipped read of it is measured against.
    pub fn settled(&self) -> Option<(String, Option<String>)> {
        let c = self
            .clusters
            .iter()
            .filter(|c| c.votes >= TITLE_VOTES)
            .max_by_key(|c| c.last_ms)?;
        Some(self.resolve(c))
    }

    /// The rosters named `name` on this pane at `at_ms`.
    pub fn saw_roster(
        &mut self,
        name: &str,
        category: Option<&str>,
        subtitle: Option<&str>,
        at_ms: i64,
    ) {
        // Another game than the one last named: the line under the last
        // one's header is not this one's. Fester's Quest's "NTSC
        // Glitchless" was Kid Icarus's category until its own line read.
        if self.roster_seen.as_ref().is_some_and(|(n, _, _)| n != name) {
            self.roster_line = None;
        }
        self.roster_seen = Some((name.to_string(), category.map(str::to_string), at_ms));
        // A game the roster gives no category (an Arcathlon's) is filed
        // under the line his pane prints: this pass is a vote for the game
        // and for that line, beside the passes the vote placed itself.
        if category.is_none()
            && self
                .games
                .named(name)
                .is_some_and(|i| !self.games.game(i).alias)
        {
            let line = self.vote_line(Some(name), subtitle);
            let i = match self
                .clusters
                .iter()
                .position(|c| c.known.as_deref() == Some(name))
            {
                Some(i) => i,
                None => {
                    let (stem, sequel) = crate::roster::fold_title(name);
                    self.clusters.push(Cluster {
                        known: Some(name.to_string()),
                        stem,
                        sequel,
                        spellings: Default::default(),
                        categories: Default::default(),
                        votes: 0,
                        roster_votes: 0,
                        last_ms: at_ms,
                    });
                    self.clusters.len() - 1
                }
            };
            let c = &mut self.clusters[i];
            *c.spellings.entry(name.to_string()).or_insert(0) += 1;
            if let Some(line) = line {
                *c.categories.entry(line).or_insert(0) += 1;
            }
            c.roster_votes += 1;
            c.last_ms = at_ms;
        }
        if subtitle
            .map(board::normalise_title)
            .is_some_and(|s| !s.is_empty())
        {
            // Settled through the dictionary first: a session whose first
            // legible read was "Tradrional" must not remember that spelling.
            let line = subtitle
                .map(display_category)
                .filter(|l| !l.is_empty())
                .map(|l| self.settle_line(Some(name), &l, true));
            // And a line nobody has met does not displace the one this
            // pane has been reading (`file_category`, which asks for that
            // line on the same pass, after this): "ott" under a clean R.C.
            // Pro-Am header was remembered here first and handed back there.
            // This reading is the one `file_category` is about to count.
            let unmet = |l: &String| {
                let i = self.games.named(name);
                i.is_some_and(|i| !self.games.game(i).categories.is_empty())
                    && i.and_then(|i| self.own_category(i, l)).is_none()
                    && !self
                        .known_categories
                        .iter()
                        .any(|(k, n)| k == l && n.saturating_add(1) >= MET_PASSES)
            };
            if self.roster_line.is_none() || !line.as_ref().is_some_and(unmet) {
                self.roster_line = line;
            }
        }
    }

    /// [`roster_line`](Self::roster_line), when the rosters' memory of the
    /// pane is of `game`: the line under another game's header is no
    /// category of this one.
    pub fn line_of(&self, game: &str, at_ms: i64) -> Option<&str> {
        self.roster_seen
            .as_ref()
            .filter(|(n, _, _)| n == game)
            .and_then(|_| self.roster_line(at_ms))
    }

    /// The game this pane was last named as, when `title` is a piece of
    /// several known games and that game is one of them: "Quest" is Fester's
    /// Quest and Gargoyle's Quest II alike, the roster matcher answers with
    /// the one that has no numeral to lose, and on a pane named Gargoyle's
    /// Quest II a minute ago that answer moved an open run to another game.
    /// With what the rosters file the game under.
    pub fn remembered(&self, title: &str, at_ms: i64) -> Option<(String, Option<String>)> {
        let crate::known::Snap::Several(fits) = self.games.snap(title) else {
            return None;
        };
        let g = self
            .games
            .game(self.pane_game(at_ms).filter(|p| fits.contains(p))?);
        (!g.alias).then(|| (g.name.clone(), g.roster.clone().flatten()))
    }

    /// The line read under the roster-named header, as read: what a run of
    /// one of the race's games is filed under once the race is over. Sticky
    /// across passes that cannot read the line, so a run does not flap
    /// between "Any%" and the fallback.
    pub fn roster_line(&self, at_ms: i64) -> Option<&str> {
        let (_, _, seen) = self.roster_seen.as_ref()?;
        if at_ms - seen > TITLE_MEMORY_MS {
            return None;
        }
        self.roster_line.as_deref()
    }

    /// Continuity named the pane again: the memory runs from now. A chain
    /// of damaged reads is one pane; what ends it is another name
    /// (`saw_roster`) or fifteen minutes with none (`TITLE_MEMORY_MS`).
    /// Not the tracked game coming back: `clear` leaves this memory
    /// standing, since a resume fires on one acquitting pass and a false
    /// one (three within six minutes on 2026-12-16) would otherwise throw
    /// away the name the next damaged header is placed by.
    pub fn refresh_roster(&mut self, at_ms: i64) {
        if let Some(r) = self.roster_seen.as_mut() {
            r.2 = at_ms;
        }
    }

    /// The game the rosters named on this pane within the vote's memory,
    /// when `title` carries a word of four letters or more of its name as
    /// read: a 480p pane reads Kid Klown in Night Mayor World's header whole
    /// on one pass in ten and as "Mayor vvorid", "AWN IN Mayor vvorid",
    /// "NIQNt Mayor vvorid" the rest of the time, which the matcher cannot
    /// place and the vote minted five games out of. Continuity, not a
    /// dictionary: "Dragon Warrior II" on a pane that never read as Double
    /// Dragon II shares a word with it and names nothing here.
    pub fn continuity(&self, title: &str, at_ms: i64) -> Option<(String, Option<String>)> {
        self.continuity_beside(title, "", at_ms)
    }

    /// [`continuity`](Self::continuity) on a bot that tracks `tracked`: a
    /// word the remembered game shares with the tracked one carries
    /// nothing. The rosters list Ninja Gaiden II and III and Shadow of the
    /// Ninja; with one of them named on his pane in the last quarter of an
    /// hour, his own "Ninja Gaiden (NES)" header shared "ninja" and
    /// "gaiden" with it, was named that game on every pass, renewed the
    /// memory each time and would have filed the session under it.
    /// "Shadow" still carries Shadow of the Ninja.
    pub fn continuity_beside(
        &self,
        title: &str,
        tracked: &str,
        at_ms: i64,
    ) -> Option<(String, Option<String>)> {
        let (name, category, seen) = self.roster_seen.as_ref()?;
        if at_ms - seen > TITLE_MEMORY_MS {
            return None;
        }
        let words = |s: &str| -> Vec<String> {
            board::normalise_title(s)
                .split(' ')
                .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 4)
                .map(str::to_string)
                .collect()
        };
        let theirs = words(tracked);
        let own: Vec<String> = words(name)
            .into_iter()
            .filter(|w| !theirs.iter().any(|t| t == w || board::edit_close(t, w)))
            .collect();
        let shares_a_word = words(title).iter().any(|w| own.contains(w));
        // Or the title is the line that was under the header: the pane's
        // header line missed, its category line read as the title.
        let is_its_subtitle = self
            .roster_line
            .as_deref()
            .is_some_and(|s| same_category(title, s));
        (shares_a_word || is_its_subtitle).then(|| (name.clone(), category.clone()))
    }

    /// The categories the database already holds, and the race's goals.
    pub fn know_categories(&mut self, mut cats: Vec<(String, i64)>) {
        // The race's goals outrank anything read: they are the spellings.
        cats.extend(
            crate::roster::race_goals()
                .into_iter()
                .map(|g| (g, i64::MAX / 4)),
        );
        cats.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        cats.dedup_by(|a, b| a.0 == b.0);
        self.known_categories = cats;
    }

    /// One legible category line read this pass, into the tally: the
    /// spelling's count goes up, a spelling not seen before starts at one.
    /// So a session on a cold database (the nightly self-audit's replays)
    /// settles on the spelling read most within a few passes, and an open
    /// run follows the settled spelling as it would a better name.
    pub fn note_category(&mut self, line: &str) {
        if let Some(e) = self.known_categories.iter_mut().find(|(k, _)| k == line) {
            e.1 = e.1.saturating_add(1);
        } else {
            self.known_categories.push((line.to_string(), 1));
        }
    }

    /// The best-attested spelling in use of the category `line` reads as, if
    /// any: a misread that got into the database files a row or two, the
    /// spelling in use hundreds, and the race's goals outrank both. A
    /// spelling the line is the whole of, met on [`MET_PASSES`] passes or
    /// rows, comes before one it is only a piece of: Mini Putt's "Deluxe"
    /// (three rows) is a piece of Celeste's "Glitchless Deluxe" (102), and
    /// by count alone it was filed as that. Under the threshold a piece
    /// still goes to the longer spelling, since every line is the whole of
    /// itself from the pass it is first noted on.
    fn known_spelling(&self, line: &str) -> Option<String> {
        let best = |whole: bool| {
            self.known_categories
                .iter()
                .filter(|(k, n)| {
                    if whole {
                        *n >= MET_PASSES && whole_category(line, k)
                    } else {
                        same_category(line, k)
                    }
                })
                .max_by_key(|(k, n)| (*n, k.chars().count()))
                .map(|(k, _)| k.clone())
        };
        best(true).or_else(|| best(false))
    }

    /// A category line as read, snapped to a spelling already in use: the
    /// line last read under this pane's roster-named header when the two
    /// are the same category, else a category the database holds or a goal
    /// of the race, else the line as read. Mini Putt's "Traditional" read
    /// "Tradnional", "Traditional" and "Tradrional" on three attempts and
    /// filed them as three categories.
    pub fn settle_category(&self, line: &str) -> String {
        if let Some(l) = self.roster_line.as_deref() {
            if same_category(line, l) {
                return l.to_string();
            }
        }
        self.settle_line(None, line, true)
    }

    /// The line read under the header of `game`, one of the race's, as a
    /// run of it is filed once the race is over: counted into the tally,
    /// then one of the game's own categories when it is a clipped or
    /// damaged read of one (`assets/games.toml`), else a spelling in use.
    /// A line nobody has met — not the game's, and read on fewer than three
    /// passes — does not displace the line this pane has been reading:
    /// Moon Crystal's "Any%" came back "Ary", "ott" and "2h" once each, on
    /// the pass a run happened to close on, and each was a category.
    pub fn file_category(&mut self, game: &str, line: &str, at_ms: i64) -> String {
        let line = repair_percent(line);
        self.note_category(&line);
        let own = self.games.named(game);
        if let Some(c) = own.and_then(|i| self.own_category(i, &line)) {
            return c;
        }
        let settled = self.settle_category(&line);
        let curated = own.is_some_and(|i| !self.games.game(i).categories.is_empty());
        let met = self
            .known_categories
            .iter()
            .any(|(k, n)| *k == settled && *n >= MET_PASSES);
        if curated && !met {
            if let Some(l) = self.line_of(game, at_ms) {
                return l.to_string();
            }
        }
        settled
    }

    /// The category of known game `i` a line reads as, with or without a
    /// scrap after it. Against a category of several words the scrap may
    /// be anything short ("ys One loop 274 Tracks WW" is R.C. Pro-Am's
    /// "Any% One Loop 24 Tracks"); against one word, only what
    /// [`without_scrap`] drops, so "Any% NMG" of a game listed with "Any%"
    /// is not "Any%".
    fn own_category(&self, i: usize, line: &str) -> Option<String> {
        self.games
            .category_of(i, line)
            .or_else(|| {
                let (rest, last) = line.rsplit_once(' ')?;
                if last.chars().count() > 3 {
                    return None;
                }
                let c = self.games.category_of(i, rest)?;
                (c.contains(' ') || without_scrap(line).is_some()).then_some(c)
            })
            .map(str::to_string)
    }

    /// A line as it is filed: its percent sign repaired; then the game's own
    /// category when the game is known and lists one the line reads as;
    /// then the best-attested spelling in use — a piece of one counting as
    /// it only where `pieces` says the pane is a roster game's, whose lines
    /// that dictionary was built for: "Glitchless" under a header nobody
    /// lists is not "Glitchless Deluxe"; then, a scrap of three characters
    /// or fewer dropped from its end ("NTSC Giitchless is", "Any% we",
    /// "Any% 23" — the attempt counter beside it), a spelling in use that
    /// the rest is the whole of; else as read.
    fn settle_line(&self, game: Option<&str>, line: &str, pieces: bool) -> String {
        let line = repair_percent(line);
        if let Some(c) = game
            .and_then(|g| self.games.named(g))
            .and_then(|i| self.own_category(i, &line))
        {
            return c;
        }
        let in_use = |s: &str, pieces: bool| {
            if pieces {
                return self.known_spelling(s);
            }
            self.known_categories
                .iter()
                .filter(|(k, _)| whole_category(s, k))
                .max_by_key(|(k, n)| (*n, k.chars().count()))
                .map(|(k, _)| k.clone())
        };
        if let Some(k) = in_use(&line, pieces) {
            return k;
        }
        without_scrap(&line)
            .and_then(|s| in_use(&s, false))
            .unwrap_or(line)
    }

    /// The games a damaged header may be read as (`crate::known`).
    pub fn know_games(&mut self, games: crate::known::Known) {
        self.games = games;
    }

    /// The tracked game is back: whatever was being voted on is over.
    /// The roster's memory of the pane (`roster_seen`) is not part of
    /// that; see `refresh_roster`.
    pub fn clear(&mut self) {
        self.clusters.clear();
        self.pane = None;
    }
}

impl Cluster {
    fn name(&self) -> String {
        most_read(&self.spellings).unwrap_or_else(|| self.stem.clone())
    }
    /// The line under the header, read most — when it is there to read:
    /// a pane with no category line (Dragon Warrior II's) still yields a
    /// stray word on a pass in ten ("ce", "ice"), and a category read on
    /// fewer than half the votes is noise over nothing, not a category.
    fn category(&self) -> Option<String> {
        let read: u32 = self.categories.values().sum();
        (read * 2 >= self.votes + self.roster_votes)
            .then(|| most_read(&self.categories))
            .flatten()
    }
}

/// The longest reading among those read often enough (a third of the most
/// read), then the most read, then the first alphabetically, so two replays
/// of one log agree. Longest, because the pane's damage to a header is to
/// clip it: at 480p "Crystalis" read "rystalis" on most passes, and the
/// most-read spelling is the clipped one.
fn most_read(votes: &std::collections::HashMap<String, u32>) -> Option<String> {
    let max = votes.values().copied().max()?;
    votes
        .iter()
        .filter(|(_, n)| **n * 3 >= max)
        .max_by(|(a, na), (b, nb)| {
            a.chars()
                .count()
                .cmp(&b.chars().count())
                .then_with(|| na.cmp(nb))
                .then_with(|| b.cmp(a))
        })
        .map(|(s, _)| s.clone())
}

/// The title as it will be filed: alphanumerics and single spaces, and a
/// trailing numeral the readings mangle ("Il", "ll", "I!") printed as the
/// roman numeral of the sequel the fold read.
fn display_spelling(title: &str, sequel: Option<u32>) -> String {
    let cased: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let mut words: Vec<String> = cased.split_whitespace().map(str::to_string).collect();
    if let (Some(n), Some(last)) = (sequel, words.last_mut()) {
        let numeralish = last.chars().all(|c| {
            matches!(
                c,
                'I' | 'i' | 'l' | 'L' | '1' | '!' | '|' | 'V' | 'v' | 'X' | 'x'
            )
        });
        if numeralish && (1..=12).contains(&n) {
            const ROMAN: [&str; 12] = [
                "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
            ];
            *last = ROMAN[(n - 1) as usize].to_string();
        }
    }
    words.join(" ")
}

/// Could this header be the name of a game no roster lists? See
/// [`TitleVote`] for what each refusal protects.
/// A category line as read, kept to what a category is spelled with:
/// letters, digits, spaces and the percent sign ("Any®% All" is "Any% All").
pub fn display_category(read: &str) -> String {
    read.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '%' || *c == ' ')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Is a category line `read` the category `of`: equal, within the fold's
/// distance, or the line a fragment of four characters or more of it
/// ("Loop" of "From Sandbox to End Loop 1") — never the other way round,
/// since "Any%" inside "JP Any%" is a different category with more said.
/// Reduced to letters, digits and the percent sign first.
pub fn same_category(read: &str, of: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '%')
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let (x, y) = (norm(read), norm(of));
    let fragment = x.chars().count() >= 4 && y.contains(&x);
    !x.is_empty() && (x == y || board::edit_close(&x, &y) || fragment)
}

/// Is a category line `read` the whole of the category `of`: equal or
/// within the fold's distance, never a piece of it.
fn whole_category(read: &str, of: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '%')
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let (x, y) = (norm(read), norm(of));
    !x.is_empty() && (x == y || board::edit_close(&x, &y))
}

/// A category line with the percent sign of "Any%" put back. The sign is
/// what OCR damages: Moon Crystal's and Uninvited's "Any%" was filed as
/// "Any", "Anys", "Anye", "Any%o" and "Any %" — 120 rows of them — and a
/// four-letter word one edit from another is not within the fold's
/// distance, so the dictionary never saw them as one category. The word
/// "Any" alone or with up to two characters after it is "Any%" (no
/// category is called anything else that starts so), and a scrap that
/// starts with the sign ("%", "%o") after it is the sign.
pub fn repair_percent(line: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut repaired = false;
    for w in line.split_whitespace() {
        if repaired && w.starts_with('%') && w.chars().count() <= 2 {
            repaired = false;
            continue;
        }
        repaired = false;
        let lower = w.to_ascii_lowercase();
        if lower.starts_with("any") && w.chars().count() <= 5 {
            out.push("Any%".to_string());
            repaired = true;
        } else {
            out.push(w.to_string());
        }
    }
    out.join(" ")
}

/// A line less a last word of three characters or fewer, when what is left
/// still reads: the scrap OCR adds past the end of a category ("is", "c",
/// "we", "G7") or the attempt counter beside it ("23"). Not a word in
/// capitals or a player count: that is how a category is qualified ("Any%
/// NMG", "Any% 2P", "Any% NG+", Excitebike's "Selection A"), and dropping
/// it filed each of those as "Any%".
fn without_scrap(line: &str) -> Option<String> {
    let (rest, last) = line.rsplit_once(' ')?;
    let capitals = last.chars().all(|c| c.is_ascii_uppercase());
    let players = last
        .strip_suffix('P')
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    (last.chars().count() <= 3
        && !capitals
        && !players
        && rest.chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .then(|| rest.to_string())
}

/// A damaged read of the tracked game's own header: a word of four letters
/// equal or edit-close to one of the tracked game's name. "Ninja (NCO",
/// "Gaiden (NEO)" and "Ninja Gaigen (NTO" were read three times each on a
/// 480p Ninja Gaiden window; voted as games, they convicted the pane of
/// timing something else and suspended recording of the tracked game by
/// its own name, and counted as a foreign header they had every attempt
/// closing between two such reads dropped as a fabrication (eight of
/// thirteen in that window, every one under thirty seconds). Neither a
/// vote nor a foreign header; the cost is a real other game sharing a
/// word with the tracked one, which the rosters still name if they list
/// it.
pub fn looks_like_tracked_name(title: &str, cfg: &Config) -> bool {
    let own: Vec<String> = board::normalise_title(&cfg.game.name)
        .split(' ')
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_string)
        .collect();
    board::normalise_title(title)
        .split(' ')
        .any(|w| w.chars().count() >= 4 && own.iter().any(|o| o == w || board::edit_close(o, w)))
}

#[cfg(test)]
fn plausible_game_title(title: &str, rows: usize, cfg: &Config) -> bool {
    could_be_another_game(title, rows, cfg) && plausible_spelling(title)
}

/// The shape a title nobody knows must have to be a game's name. A known
/// game's name needs none of it: "R.C. Pro-Am" has no word of four letters,
/// and read clean on hundreds of passes it was refused while its damaged
/// reads ("RC ProAn") got through.
fn plausible_spelling(title: &str) -> bool {
    let letters = title.chars().filter(|c| c.is_alphabetic()).count();
    if letters < 5 {
        return false;
    }
    // Four different letters at least: a pane read off the wrong rectangle
    // yields "eae ee" and "EEE EE EE" pass after pass, and three of a kind
    // made a game of it.
    let mut distinct: Vec<char> = title
        .chars()
        .filter(|c| c.is_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() < 4 {
        return false;
    }
    let norm = board::normalise_title(title);
    let words: Vec<&str> = norm.split(' ').filter(|w| !w.is_empty()).collect();
    // A word of four letters at least: "Dal iw" (a Double Dragon II header
    // in pieces) has five letters, five of them different, and two words
    // of three and two, and read three times it became a game.
    if !words
        .iter()
        .any(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 4)
    {
        return false;
    }
    if words
        .iter()
        .all(|w| CATEGORY_WORDS.contains(w) || w.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    true
}

/// Is this header neither the tracked game's, nor a board's, nor one the
/// rosters name, over a pane of at least two rows, and no category?
fn could_be_another_game(title: &str, rows: usize, cfg: &Config) -> bool {
    if rows < 2 {
        return false;
    }
    if title.contains('%') {
        return false;
    }
    let norm = board::normalise_title(title);
    let words: Vec<&str> = norm.split(' ').filter(|w| !w.is_empty()).collect();
    if board::game_matches(title, &cfg.game.name)
        || board::title_is_fragment_of(title, &cfg.game.name)
    {
        return false;
    }
    if norm == board::normalise_title(&cfg.game.category) {
        return false;
    }
    // A damaged read of the tracked game's own header is not another game:
    // "Ninja (NCO", "Gaiden (NEO)" and "Ninja Gaigen (NTO" were read three
    // times each on a 480p Ninja Gaiden window, voted as games, and the
    // vote convicted the pane of timing something else — recording of the
    // tracked game suspended by its own name. A title with a word of four
    // letters equal or edit-close to one of the tracked game's is refused;
    // the cost is a real other game sharing a word with it, which the
    // rosters still name if they list it.
    let own: Vec<String> = board::normalise_title(&cfg.game.name)
        .split(' ')
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_string)
        .collect();
    if words
        .iter()
        .any(|w| w.chars().count() >= 4 && own.iter().any(|o| o == w || board::edit_close(o, w)))
    {
        return false;
    }
    if board::names_an_alias(title, cfg) {
        return false;
    }
    // The rosters' answer wins: a game they name goes the roster path.
    if crate::roster::canonical_foreign(title).is_some() {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRow;

    fn cfg() -> Config {
        let mut c = Config::for_test_with_min_final(1);
        c.game.name = "Ninja Gaiden (NES)".into();
        c.game.acts = (1..=6)
            .map(|i| crate::config::ActCfg {
                name: format!("Act {i}"),
                end_ms: None,
            })
            .collect();
        c
    }

    /// A spelling three readings agree on, near exactly one game of the
    /// race, is that game — on the pass that settles the vote and on every
    /// later pass that asks what settled; a damaged read sharing a
    /// four-letter word with the pane's roster-named game is that game.
    #[test]
    fn a_settled_spelling_near_one_race_game_is_that_game() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let mut v = TitleVote::default();
        let mp = Some(("Monster Party".to_string(), Some("Big 20 #23".to_string())));
        assert_eq!(
            v.observe(Some("MONSIer rary"), Some("Any%"), 8, &cfg, 0),
            None
        );
        assert_eq!(
            v.observe(Some("MONSIer rary"), Some("Any%"), 8, &cfg, 60_000),
            None
        );
        assert_eq!(
            v.observe(Some("MONSIer rary"), Some("Any%"), 8, &cfg, 120_000),
            mp
        );
        assert_eq!(v.settled(), mp);
        assert_eq!(crate::roster::near_race_game("Dragon Warrior II"), None);
        assert_eq!(crate::roster::near_race_game("Crystalis"), None);
        let mut m = TitleVote::default();
        m.saw_roster("Mega Man 6", Some("Big 20 #23"), None, 0);
        assert_eq!(
            m.continuity("Mega hian", 60_000),
            Some(("Mega Man 6".into(), Some("Big 20 #23".into())))
        );
        assert_eq!(m.observe(Some("Mega hian"), None, 8, &cfg, 60_000), None);
    }

    /// A category that is a piece of another game's longer one keeps its
    /// own spelling once it has been met: Mini Putt's "Deluxe" had three
    /// rows and Celeste's "Glitchless Deluxe" 102, and the count alone
    /// filed the next Deluxe run as Glitchless Deluxe. A piece nobody has
    /// met still goes to the spelling it is a piece of.
    #[test]
    fn a_met_category_is_not_a_piece_of_a_longer_one() {
        let mut v = TitleVote::default();
        v.know_games(crate::known::Known::shipped());
        v.know_categories(vec![
            ("Deluxe".into(), 3),
            ("Glitchless Deluxe".into(), 102),
        ]);
        assert_eq!(v.file_category("Mini Putt", "Deluxe", 0), "Deluxe");
        assert_eq!(v.settle_category("Deluxe"), "Deluxe");
        assert_eq!(v.settle_category("Deluxc"), "Deluxe");
        assert_eq!(v.settle_category("Glitchless"), "Glitchless Deluxe");
        let mut unmet = TitleVote::default();
        unmet.know_categories(vec![
            ("Deluxe".into(), 2),
            ("Glitchless Deluxe".into(), 102),
        ]);
        assert_eq!(unmet.settle_category("Deluxe"), "Glitchless Deluxe");
    }

    /// A category line is snapped to a spelling in use — the line last read
    /// under this pane's header, else one the database holds or a goal of
    /// the race — and a header that reads as a category is not a game.
    #[test]
    fn a_category_line_is_snapped_to_a_spelling_in_use() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let mut v = TitleVote::default();
        v.know_categories(vec![
            ("Tradrional".into(), 2),
            ("Traditional".into(), 15),
            ("Any%".into(), 40),
        ]);
        assert_eq!(v.settle_category("Tradnional"), "Traditional");
        assert_eq!(
            v.settle_category("Beat X4 Pasword Start"),
            "Beat X4 Password Start"
        );
        assert_eq!(v.settle_category("JP Any%"), "JP Any%");
        v.saw_roster("Mini Putt", Some("Big 20 #23"), Some("Tradrional"), 0);
        // The remembered line is itself settled through the dictionary: a
        // misread first read never becomes the session's spelling.
        assert_eq!(v.roster_line(0), Some("Traditional"));
        // On a cold database the tally learns: one "Tradrional" then three
        // "Traditional" settle on the latter, and the misread snaps to it.
        let mut cold = TitleVote::default();
        cold.know_categories(Vec::new());
        cold.note_category("Tradrional");
        assert_eq!(cold.settle_category("Tradrional"), "Tradrional");
        for _ in 0..3 {
            cold.note_category("Traditional");
        }
        assert_eq!(cold.settle_category("Tradrional"), "Traditional");
        assert_eq!(cold.settle_category("Tradnional"), "Traditional");
        assert_eq!(v.settle_category("Tradrional"), "Traditional");
        // A header that is really the category line names the pane's game,
        // and is never voted as a game.
        assert_eq!(
            v.continuity("Tradrional", 60_000),
            Some(("Mini Putt".into(), Some("Big 20 #23".into())))
        );
        for t in ["Tradrional", "Traditional", "Beat Any Course"] {
            assert_eq!(v.observe(Some(t), None, 8, &cfg, 60_000), None, "{t:?}");
        }
    }

    /// The tracked game's own header is not a damaged read of a roster game
    /// that shares its words: with Ninja Gaiden II named on the pane minutes
    /// ago, "Ninja Gaiden (NES)" and the "Ninja (NES)" a 480p pane reads of
    /// it name nothing, and a word that is the other game's alone still
    /// carries it.
    #[test]
    fn the_tracked_header_is_not_a_roster_game_that_shares_its_words() {
        let tracked = "Ninja Gaiden (NES)";
        let mut v = TitleVote::default();
        v.saw_roster("Ninja Gaiden II", Some("Arcathlon"), None, 0);
        for t in ["Ninja Gaiden (NES)", "Ninja (NES)", "Gaiden (NEO)"] {
            assert_eq!(v.continuity_beside(t, tracked, 60_000), None, "{t:?}");
            // Unaware of what is tracked, the shared word did carry it.
            assert!(v.continuity(t, 60_000).is_some(), "{t:?}");
        }
        let mut s = TitleVote::default();
        s.saw_roster("Shadow of the Ninja", Some("Arcathlon"), None, 0);
        assert_eq!(s.continuity_beside("Ninja (NES)", tracked, 60_000), None);
        assert_eq!(
            s.continuity_beside("Shadow of tne Nina", tracked, 60_000),
            Some(("Shadow of the Ninja".into(), Some("Arcathlon".into())))
        );
        // Another tracked game's bot is as it was.
        let mut k = TitleVote::default();
        k.saw_roster("Kid Klown in Night Mayor World", None, None, 0);
        assert!(k
            .continuity_beside("Mayor vvorid", tracked, 60_000)
            .is_some());
    }

    /// A pane the rosters named keeps its name through reads the matcher
    /// cannot place, and the vote does not mint a game of them; a pane they
    /// never named gets no such help.
    #[test]
    fn a_roster_named_pane_keeps_its_name_through_damaged_reads() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let kk = (
            "Kid Klown in Night Mayor World".to_string(),
            Some("Big 20 #23".to_string()),
        );
        let mut v = TitleVote::default();
        assert_eq!(v.continuity("Mayor vvorid", 0), None);
        v.saw_roster(&kk.0, kk.1.as_deref(), Some("Any%"), 0);
        for t in ["Mayor vvorid", "AWN IN Mayor vvorid", "NIQNt Mayor vvorid"] {
            assert_eq!(v.continuity(t, 60_000), Some(kk.clone()), "{t:?}");
            assert_eq!(
                v.observe(Some(t), Some("Any%"), 8, &cfg, 60_000),
                None,
                "{t:?}"
            );
        }
        // A word of fewer than five letters, or none of its own: nothing.
        assert_eq!(v.continuity("wn in NIQht", 60_000), None);
        assert_eq!(v.continuity("Dragon Warrior II", 60_000), None);
        // Memory runs out with the vote's, unless continuity itself refreshed it.
        assert_eq!(v.continuity("Mayor vvorid", TITLE_MEMORY_MS + 1), None);
        v.refresh_roster(TITLE_MEMORY_MS);
        assert_eq!(
            v.continuity("Mayor vvorid", TITLE_MEMORY_MS + 1),
            Some(kk.clone())
        );
        // The line under a roster-named header, read as the title on a pass
        // the header line was missed, is that game and not one of its own.
        let mut e = TitleVote::default();
        let eb = ("Excitebike".to_string(), Some("Big 20 #23".to_string()));
        e.saw_roster(&eb.0, eb.1.as_deref(), Some("Selection A"), 0);
        assert_eq!(e.continuity("Selection A", 60_000), Some(eb.clone()));
        assert_eq!(e.observe(Some("Selection A"), None, 8, &cfg, 60_000), None);
        assert_eq!(e.continuity("Sandbox", 60_000), None);
    }

    /// A damaged read of the tracked game's own header never becomes a game
    /// of its own, however many times it reads the same way.
    #[test]
    fn a_damaged_read_of_the_tracked_name_is_not_a_vote() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        for t in [
            "Ninja (NCO",
            "Gaiden (NEO)",
            "Ninja Gaigen (NTO",
            "Ninja GOaigen (NCO",
        ] {
            let mut v = TitleVote::default();
            for i in 0..4 {
                assert_eq!(
                    v.observe(Some(t), Some("Any%"), 6, &cfg, i * 60_000),
                    None,
                    "{t:?}"
                );
            }
        }
        assert!(plausible_game_title("Dragon Warrior II", 8, &cfg));
        assert!(plausible_game_title("Crystalis", 8, &cfg));
    }

    /// The same test keeps a damaged read of the tracked name from counting
    /// as a foreign header at the close.
    #[test]
    fn a_damaged_read_of_the_tracked_name_looks_like_it() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        for t in [
            "Ninja (NCO",
            "Gaiden (NEO)",
            "Ninja Gaigen (NTO",
            "Nin Gaid",
        ] {
            assert!(
                looks_like_tracked_name(t, &cfg) || board::title_is_fragment_of(t, &cfg.game.name),
                "{t:?}"
            );
        }
        for t in [
            "Dragon Warrior II",
            "Crystalis",
            "Mini Putt",
            "Any% No Wild Warp",
        ] {
            assert!(!looks_like_tracked_name(t, &cfg), "{t:?}");
        }
    }

    /// Garbage read the same way three times is not a game: "eae ee" has
    /// five letters and a three-letter word, and two letters in all.
    #[test]
    fn a_title_of_fewer_than_four_distinct_letters_is_refused() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let mut v = TitleVote::default();
        for (i, t) in ["eae ee", "EEE EE EE", "oo eee", "eae ee", "eae ee"]
            .iter()
            .enumerate()
        {
            assert_eq!(
                v.observe(Some(t), None, 8, &cfg, i as i64 * 60_000),
                None,
                "{t:?}"
            );
        }
        assert!(plausible_game_title("Crystalis", 8, &cfg));
        assert!(plausible_game_title("Dragon Warrior II", 8, &cfg));
    }

    /// A pane with no category line reads a stray word under its header now
    /// and then; the vote names the game with no category unless the line
    /// is read on at least half its passes.
    #[test]
    fn a_category_read_on_few_passes_is_no_category() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        let mut v = TitleVote::default();
        let t = Some("Dragon Warrior II");
        assert_eq!(v.observe(t, Some("Glitchless"), 8, &cfg, 0), None);
        assert_eq!(v.observe(t, None, 8, &cfg, 60_000), None);
        assert_eq!(
            v.observe(t, None, 8, &cfg, 120_000),
            Some(("Dragon Warrior II".into(), None))
        );
        // Read on half the passes, it is the category.
        assert_eq!(
            v.observe(t, Some("Glitchless"), 8, &cfg, 180_000),
            Some(("Dragon Warrior II".into(), Some("Glitchless".into())))
        );
    }

    /// The vote spells a game as the longest reading read often enough: at
    /// 480p the pane clips the header's first letters on most passes, and
    /// the most-read spelling is the clipped one. A reading two edits from
    /// the first stem but none from the best joins the cluster, and a name
    /// the database already holds is spelled as the database has it.
    #[test]
    fn the_vote_spells_a_clipped_header_as_its_longest_reading() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        let mut v = TitleVote::default();
        let sub = Some("Any% No Wild Warp");
        assert_eq!(v.observe(Some("rystalis"), sub, 8, &cfg, 0), None);
        assert_eq!(v.observe(Some("rystalis"), sub, 8, &cfg, 60_000), None);
        assert_eq!(
            v.observe(Some("Crystalis"), sub, 8, &cfg, 120_000),
            Some(("Crystalis".into(), Some("Any% No Wild Warp".into())))
        );
        // "ystalis" is one edit from "rystalis"; "ystalls" is two from it and
        // three from "Crystalis", but one from "ystalis": the same game by
        // the chain of its readings, still spelled Crystalis.
        assert_eq!(
            v.observe(Some("ystalis"), sub, 8, &cfg, 180_000)
                .map(|x| x.0),
            Some("Crystalis".into())
        );
        assert_eq!(
            v.observe(Some("ystalls"), sub, 8, &cfg, 240_000)
                .map(|x| x.0),
            Some("Crystalis".into())
        );
        // Known to the database as "Crystalis (NES)": filed under that.
        let mut v = TitleVote::default();
        let mut known = crate::known::Known::default();
        known.admit(vec![crate::known::Evidence {
            name: "Crystalis (NES)".into(),
            runs: 4,
            sessions: 2,
            finished: 4,
        }]);
        v.know_games(known);
        for t in 0..3 {
            v.observe(Some("rystalis"), sub, 8, &cfg, t * 60_000);
        }
        assert_eq!(
            v.observe(Some("rystalis"), sub, 8, &cfg, 240_000)
                .map(|x| x.0),
            Some("Crystalis (NES)".into())
        );
    }

    fn row(name: Option<&str>) -> BoardRow {
        BoardRow {
            name: name.map(str::to_string),
            cells: vec!["0:21.3".into()],
            y: 0,
        }
    }

    fn board(counter: Option<&str>, names: &[Option<&str>]) -> Board {
        Board {
            title: None,
            subtitle: None,
            counter: counter.map(str::to_string),
            rows: names.iter().map(|n| row(*n)).collect(),
        }
    }

    /// His Ninja Gaiden board, read cleanly: everything speaks for it.
    #[test]
    fn the_tracked_games_own_board_is_acquitted() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(Some("97081"), &[Some("Act 1"), Some("Act 2")]);
        let r = f.read(Some("Ninja Gaiden (NES)"), None, &b);
        assert_eq!(
            r.for_it,
            vec![Signal::Header, Signal::Counter, Signal::Rows]
        );
        assert!(r.against.is_empty());
        assert!(r.acquits());
        assert!(!Identity::default().convicts(&r));
    }

    /// A board whose splits are numbered rather than named, read off his
    /// Double Dragon II run: rows "01" to "09" for the game's stages, an
    /// attempt counter of 1, category "JP". The rows say nothing — a
    /// number names no game, and counting them as foreign names would
    /// have them convict every board that numbers its splits, including
    /// one of his own if he ever renumbered Ninja Gaiden's acts. The other
    /// three signals are more than enough without them.
    #[test]
    fn numbered_splits_say_nothing_and_the_rest_still_convicts() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(
            Some("1"),
            &[Some("01"), Some("02"), Some("03"), Some("04"), Some("09")],
        );
        let r = f.read(Some("Double Dragon II: The Revenge"), Some("JP"), &b);
        assert!(
            !r.for_it.contains(&Signal::Rows) && !r.against.contains(&Signal::Rows),
            "numbered rows are not evidence either way: {r:?}"
        );
        assert_eq!(
            r.against,
            vec![
                Signal::Header,
                Signal::NamedAnother,
                Signal::Category,
                Signal::Counter
            ]
        );
        assert!(Identity::default().convicts(&r));
    }

    /// The Big 20 board that started this: a different game, a different
    /// splits file, different rows. Three signals against, and the pass
    /// convicts on its own.
    #[test]
    fn the_die_hard_board_convicts_on_every_signal() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(
            Some("28971"),
            &[Some("Glass"), Some("Gun"), Some("Doo"), Some("Roo")],
        );
        let r = f.read(Some("Die Hard (NES)"), None, &b);
        assert_eq!(
            r.against,
            vec![
                Signal::Header,
                Signal::NamedAnother,
                Signal::Counter,
                Signal::Rows
            ]
        );
        assert!(Identity::default().convicts(&r));
    }

    /// A fresh splits file for a new season drops the counter to nothing
    /// while the game stays the same. The counter alone must not convict.
    #[test]
    fn a_new_splits_file_for_the_same_game_does_not_convict() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(Some("7"), &[Some("Act 1"), Some("Act 2")]);
        let r = f.read(Some("Ninja Gaiden (NES)"), None, &b);
        assert_eq!(r.against, vec![Signal::Counter]);
        assert!(!Identity::default().convicts(&r));
        assert!(!r.acquits(), "one signal against is not an acquittal");
    }

    /// Tesseract's usual damage to the header, on an otherwise good board.
    #[test]
    fn a_garbled_header_alone_does_not_convict() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(Some("97085"), &[Some("Act 3")]);
        for t in ["Ninja Garden", "Ninja Gaiden (NES", "Ninia Gaiden (NES)"] {
            let r = f.read(Some(t), None, &b);
            assert!(!Identity::default().convicts(&r), "{t} should not convict");
            assert!(r.for_it.contains(&Signal::Counter));
        }
    }

    /// The name column going illegible is not evidence of anything.
    #[test]
    fn a_board_with_no_legible_names_says_nothing_about_its_rows() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(Some("97085"), &[None, None, None]);
        let r = f.read(None, None, &b);
        assert_eq!(r.for_it, vec![Signal::Counter]);
        assert!(r.against.is_empty());
    }

    /// One stray word read off the gameplay behind a transparent pane is
    /// not a board full of foreign names.
    #[test]
    fn a_single_stray_row_name_does_not_convict_the_rows() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let b = board(None, &[Some("Holly"), None, None]);
        let r = f.read(None, None, &b);
        assert!(r.against.is_empty(), "{r:?}");
    }

    /// Nothing readable at all leaves the verdict exactly where it stood.
    #[test]
    fn an_unreadable_board_moves_nothing() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let r = f.read(None, None, &board(None, &[]));
        assert_eq!(r, Reading::default());
        let mut id = Identity::default();
        assert_eq!(id.observe(&r), None);
        assert!(id.ok());
    }

    /// Before the game has ever been seen there is no floor, so the
    /// counter says nothing rather than guessing.
    #[test]
    fn an_unseen_game_has_no_counter_floor() {
        let f = Fingerprint::of(&cfg(), None);
        let r = f.read(None, None, &board(Some("28971"), &[]));
        assert!(r.for_it.is_empty() && r.against.is_empty());
    }

    /// Two convicting passes suspend; one does not.
    #[test]
    fn suspension_takes_two_passes_and_resumption_takes_one() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let wrong = f.read(
            Some("Die Hard (NES)"),
            None,
            &board(Some("28971"), &[Some("Glass"), Some("Gun")]),
        );
        let right = f.read(
            Some("Ninja Gaiden (NES)"),
            None,
            &board(Some("97085"), &[Some("Act 1")]),
        );

        let mut id = Identity::default();
        assert_eq!(id.observe(&wrong), None, "one pass is not enough");
        assert!(id.ok());
        assert_eq!(id.observe(&wrong), Some(false), "the second suspends");
        assert!(!id.ok());
        assert_eq!(id.observe(&wrong), None, "already suspended, no news");
        assert_eq!(id.observe(&right), Some(true), "one good pass resumes");
        assert!(id.ok());
    }

    /// The category tells "Any% (Beginner)" from "Any%" while forgiving
    /// what OCR does to a percent sign. This is the signal that convicts
    /// the Big 20 board in a fresh replay database, where there is no
    /// attempt history and the row names came back blank.
    #[test]
    fn the_category_is_a_signal_of_its_own() {
        let f = Fingerprint::of(&cfg(), None);
        let blank = board(None, &[None, None, None, None]);

        let r = f.read(Some("Die Hard (NES)"), Some("Any% (Beginner)"), &blank);
        assert_eq!(
            r.against,
            vec![Signal::Header, Signal::NamedAnother, Signal::Category]
        );
        assert!(
            Identity::default().convicts(&r),
            "header and category together are enough"
        );

        // Tesseract's damage to the percent sign is not a different
        // category.
        for c in ["Any%", "Any“", "Any’:", "any %"] {
            let r = f.read(Some("Ninja Gaiden (NES)"), Some(c), &blank);
            assert!(r.against.is_empty(), "{c} should read as Any%: {r:?}");
            assert!(r.for_it.contains(&Signal::Category));
        }
    }

    /// The hole the tally was built to find, and its closure.
    ///
    /// Kid Klown in Night Mayor World, read off the Big 20 stream: its
    /// category is the same generic "Any%" the tracked game uses, its
    /// board shows no counter, and no row name was legible. The header was
    /// the only thing disagreeing and the category was agreeing, so the
    /// pass was undecided and a bot restarting onto that board would have
    /// recorded it as Ninja Gaiden.
    ///
    /// Knowing the game by name is what closes it. Kid Klown is on the Big
    /// 20 list, so the header is not merely failing to match Ninja Gaiden,
    /// it is matching something else — two signals, and it convicts.
    #[test]
    fn a_known_game_under_a_generic_category_now_convicts() {
        let f = Fingerprint::of(&cfg(), None);
        let r = f.read(
            Some("Klown in Night Mayor World"),
            Some("Any%"),
            &board(None, &[]),
        );
        assert_eq!(r.against, vec![Signal::Header, Signal::NamedAnother]);
        assert_eq!(r.for_it, vec![Signal::Category]);
        assert!(Identity::default().convicts(&r));
    }

    /// The residual, stated honestly: a game on NO list, whose category is
    /// the generic one and whose board shows nothing else, is still only
    /// one signal and still goes undecided. That is the correct answer —
    /// it is indistinguishable from a damaged reading of the tracked game
    /// — and it is why the tally still counts this bucket.
    #[test]
    fn an_unknown_game_under_a_generic_category_is_still_undecided() {
        let f = Fingerprint::of(&cfg(), None);
        let r = f.read(
            Some("Some Game Nobody Listed"),
            Some("Any%"),
            &board(None, &[]),
        );
        assert_eq!(r.against, vec![Signal::Header]);
        let mut id = Identity::default();
        assert_eq!(id.verdict(&r), Verdict::Undecided);
        assert_eq!(id.observe(&r), None, "the verdict does not move");
        assert_eq!(id.tally().undecided, 1, "but it is counted");
        assert_eq!(r.describe(), "header against; category for");
    }

    /// The tally is the session's own account of itself, so a week of
    /// broadcasts can be read for how often each shape came up.
    #[test]
    fn every_pass_lands_in_exactly_one_bucket() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let mut id = Identity::default();
        let good = f.read(
            Some("Ninja Gaiden (NES)"),
            Some("Any%"),
            &board(Some("97085"), &[Some("Act 1")]),
        );
        let foreign = f.read(
            Some("Die Hard (NES)"),
            Some("Any% (Beginner)"),
            &board(Some("28971"), &[]),
        );
        // A game on no list under the generic category: one signal, which
        // is the shape that still lands undecided.
        let lone = f.read(
            Some("Some Game Nobody Listed"),
            Some("Any%"),
            &board(None, &[]),
        );

        for r in [&good, &good, &foreign, &lone, &Reading::default()] {
            id.observe(r);
        }
        let t = id.tally();
        assert_eq!((t.clear, t.convicting, t.undecided, t.silent), (2, 1, 1, 1));
        assert_eq!(t.describe(), "2 clear, 1 convicting, 1 undecided, 1 silent");
    }

    /// The fix the tally argued for, tested on the strings that argued for
    /// it — all read off real broadcasts.
    ///
    /// A damaged reading of the tracked game and a clean reading of a
    /// different one produce the SAME shape ("header against") and want
    /// opposite outcomes, so no threshold separates them. Recognising the
    /// other game does: "Klown in Night Mayor World" is a game on a list;
    /// "With)" is nothing at all.
    #[test]
    fn a_header_naming_a_known_other_game_convicts_but_damage_does_not() {
        let f = Fingerprint::of(&cfg(), None);
        let blank = board(None, &[]);

        // Real Big 20 headers, with the generic "Any%" that used to mask
        // them. Each names a game we have a list for.
        for t in [
            "Klown in Night Mayor World",
            "Kiown in Night Mayor Word",
            "ible Dragon Il: The Revenge",
            "Pac-Mania",
            "Uninvited",
            "Crisis Force",
        ] {
            let r = f.read(Some(t), Some("Any%"), &blank);
            assert!(
                r.against.contains(&Signal::NamedAnother),
                "{t} should be recognised as another game: {r:?}"
            );
            assert!(
                Identity::default().convicts(&r),
                "{t} should convict without needing the counter or rows"
            );
        }

        // Real Ninja Gaiden headers, damaged. None of these is a game on
        // any list, so none of them gains the second signal.
        for t in [
            "Ninja (NES)",
            "Ninia (NES)",
            "Ninja Gasden (NES)",
            "Ninja Garden (NES)",
            "With)",
        ] {
            let r = f.read(Some(t), Some("Any%"), &blank);
            assert!(
                !r.against.contains(&Signal::NamedAnother),
                "{t} is damage, not another game: {r:?}"
            );
            assert!(
                !Identity::default().convicts(&r),
                "{t} must not suspend a real broadcast"
            );
        }
    }

    /// The canonical name comes back, not the damaged reading. Filing runs
    /// under what OCR produced would give one game a history per spelling
    /// — Double Dragon II alone made twenty-one in an afternoon, and
    /// Excitebike's CATEGORY made three in as many minutes.
    #[test]
    fn a_recognised_board_reports_the_canonical_name() {
        let f = Fingerprint::of(&cfg(), None);
        let blank = board(None, &[]);
        for (read, want) in [
            (
                "ible Dragon Il: The Revenge",
                "Double Dragon II: The Revenge",
            ),
            (
                "ble Dragon ll; The Revenge",
                "Double Dragon II: The Revenge",
            ),
            (
                "Kiown in Night Mayor Word",
                "Kid Klown in Night Mayor World",
            ),
            ("Pac-Mana", "Pac-Mania"),
            ("Excitebike (NES)", "Excitebike"),
        ] {
            let r = f.read(Some(read), Some("Any%"), &blank);
            assert_eq!(r.named.as_deref(), Some(want), "reading {read:?}");
        }
        // A damaged reading of the TRACKED game names nothing: there is no
        // other game to file it under, and claiming one would be worse
        // than recording nothing.
        for read in ["Ninja (NES)", "With)", "Ninja Gasden (NES)"] {
            let r = f.read(Some(read), Some("Any%"), &blank);
            assert_eq!(r.named, None, "reading {read:?}");
        }
    }

    /// Ninja Gaiden is itself one of Arcathlon #1's ten games, so the list
    /// must have the tracked game removed from it or the pane would
    /// convict itself.
    #[test]
    fn the_tracked_game_is_not_on_its_own_known_list() {
        let f = Fingerprint::of(&cfg(), None);
        for t in ["Ninja Gaiden (NES)", "Ninja Gaiden"] {
            let r = f.read(Some(t), Some("Any%"), &board(None, &[]));
            assert!(r.against.is_empty(), "{t} is the tracked game: {r:?}");
        }
    }

    /// `require_title_match` lowers the bar to one signal, so a header
    /// naming another game suspends without corroboration.
    #[test]
    fn the_strict_setting_convicts_on_one_signal() {
        let mut c = cfg();
        c.game.require_title_match = true;
        let f = Fingerprint::of(&c, Some(97_080));
        let b = board(Some("97085"), &[Some("Act 1")]);
        // A game on no list, so the header is the ONLY signal — which is
        // what isolates strict from lenient. A known game would give two
        // and both settings would convict, testing nothing.
        let r = f.read(Some("Some Game Nobody Listed"), None, &b);
        assert_eq!(r.against, vec![Signal::Header]);
        assert!(Identity::new(&c).convicts(&r));
        assert!(!Identity::new(&cfg()).convicts(&r), "lenient needs two");
    }

    /// A convicting pass either side of an unreadable one still suspends:
    /// silence does not reset the count, or a board that flickers would
    /// never be caught.
    #[test]
    fn silence_between_two_convicting_passes_does_not_reset_the_count() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let wrong = f.read(
            Some("Die Hard (NES)"),
            None,
            &board(Some("28971"), &[Some("Glass"), Some("Gun")]),
        );
        let mut id = Identity::default();
        assert_eq!(id.observe(&wrong), None);
        assert_eq!(id.observe(&Reading::default()), None);
        assert_eq!(id.observe(&wrong), Some(false));
    }

    /// The count the log reports: how far toward suspending, capped at the
    /// threshold so a board that convicts all afternoon is not news on every
    /// pass, and back to nothing on an acquittal.
    #[test]
    fn conviction_reports_the_passes_toward_suspending() {
        let f = Fingerprint::of(&cfg(), Some(97_080));
        let wrong = f.read(
            Some("Die Hard (NES)"),
            None,
            &board(Some("28971"), &[Some("Glass"), Some("Gun")]),
        );
        let right = f.read(
            Some("Ninja Gaiden (NES)"),
            None,
            &board(Some("97085"), &[Some("Act 1")]),
        );
        let mut id = Identity::default();
        assert_eq!(id.conviction(), (0, 2));
        id.observe(&wrong);
        assert_eq!(id.conviction(), (1, 2));
        id.observe(&wrong);
        id.observe(&wrong);
        assert_eq!(id.conviction(), (2, 2), "capped at the threshold");
        assert!(!id.ok());
        id.observe(&right);
        assert_eq!(id.conviction(), (0, 2));
        // The strict setting lowers the signals a pass needs, not the
        // passes: its first convicting pass is 1 of 2 and suspends nothing.
        let mut c = cfg();
        c.game.require_title_match = true;
        let mut strict = Identity::new(&c);
        strict.observe(&wrong);
        assert_eq!(strict.conviction(), (1, 2));
        assert!(strict.ok());
        strict.observe(&wrong);
        assert_eq!(strict.conviction(), (2, 2));
        assert!(!strict.ok());
    }
}

/// Every distinct board header the bot read across 2026-09-08 and 09, and
/// what the roster makes of each. This is the corpus the folding exists
/// for: one afternoon of a twenty-game rotation produced 52 spellings of
/// seven games, because the pane clips leading characters and OCR reads
/// "II" six different ways.
///
/// The property that matters is not the hit rate. It is that NOTHING folds
/// to the WRONG game — a miss costs a recording, a mis-fold writes a false
/// one, and only the second is unrecoverable.
#[cfg(test)]
mod observed {
    use super::*;

    fn fp() -> Fingerprint {
        let mut c = crate::config::Config::for_test_with_min_final(1);
        c.game.name = "Ninja Gaiden (NES)".into();
        Fingerprint::of(&c, None)
    }

    #[test]
    fn damaged_headers_fold_onto_the_game_they_are() {
        let f = fp();
        let cases: &[(&str, &[&str])] = &[
            (
                "Double Dragon II: The Revenge",
                &[
                    "bie Dragon Il: The Revenge",
                    "ble Dragon II: The Revenge",
                    "ble Dragon Il. The Revenge",
                    "ble Dragon I: The Revenge",
                    "ble Dragon ll; The Revenge",
                    "double dragon",
                    "Dragon Il The Revenge",
                    "Dragon I! The Revenge",
                    "Dragon I) The Revenge",
                    "ibie Dragon Il: The Revenge",
                    "ible Dragon Ii: The Revenge",
                    "ible Dragon Ill The Revenge",
                    "ible Dragon It: The Revenge",
                    "ible Dragon li: The Revenge",
                    "ible Dragon ll; The Revenge",
                ],
            ),
            (
                "Kid Klown in Night Mayor World",
                &[
                    "Kfown in Night Mayor World",
                    "Kiown in Night Mayor Word",
                    "Kiown in Nig ht Mayor World",
                    "Kiown in, Night Mayor World",
                    "Klown in Night Mayor Worid",
                    "Klown Ta) Night Mayor World",
                    "Ktown in Night Mayor Word",
                    "in Night Mayor World",
                ],
            ),
            ("Pac-Mania", &["Pac-Mana", "Pac-Mania"]),
            (
                "Excitebike",
                &[
                    "Excitebike (NES",
                    "Excitebike (NES)",
                    "Excitebike Selection (NES)",
                    "Excitebske (NES)",
                ],
            ),
            ("Uninvited", &["Uninvited"]),
            ("Crisis Force", &["Crisis Force"]),
            ("Steel Legion", &["Steel Legion"]),
        ];
        for (want, reads) in cases {
            for r in *reads {
                assert_eq!(
                    f.recognise(r).map(|(g, _)| g).as_deref(),
                    Some(*want),
                    "reading {r:?}"
                );
            }
        }
    }

    #[test]
    fn nothing_that_is_not_a_game_is_taken_for_one() {
        let f = fp();
        for t in [
            // Categories, which sit one line under the header and are read
            // as the header when the game line goes illegible.
            "Selection A",
            "SelectionA",
            "Any% (Beginner)",
            // Scene artwork and a raid banner.
            "fel c",
            "romedia with raiders",
            // Too little left to identify anything.
            "down Mayor",
            // A real misread of a REAL game we do not have on a list. It
            // must not become Crisis Force just because it rhymes.
            "Life Force",
            // The tracked game, damaged. Never "another game".
            "Ninja (NES)",
            "Ninja Gasden (NES)",
            "With)",
            "Ninja Gaiden (NES)",
        ] {
            assert_eq!(f.recognise(t), None, "reading {t:?}");
        }
    }

    /// A trailing token is discarded INSIDE the race and not across the pool.
    /// "Pac-Mania 1}" was a deliberate miss while every header went through
    /// the pool with the sequel strict — discarding the token is how a II
    /// becomes a III among ninety games. The race holds one Pac-Mania, one
    /// Mega Man and one Ghostbusters, so there a lost or stray numeral can
    /// only land on the game it is; the pool still refuses a numeral it
    /// does not hold.
    #[test]
    fn a_trailing_token_folds_inside_the_race_and_not_across_the_pool() {
        let f = fp();
        assert_eq!(
            f.recognise("Pac-Mania 1}").map(|(g, _)| g).as_deref(),
            Some("Pac-Mania")
        );
        assert_eq!(
            f.recognise("Mega Man").map(|(g, _)| g).as_deref(),
            Some("Mega Man 6")
        );
        assert_eq!(
            f.recognise("New Ghostbusters").map(|(g, _)| g).as_deref(),
            Some("New Ghostbusters II")
        );
        // Not in the race: strict. There is no Duck Tales 3 to guess at.
        assert_eq!(f.recognise("Duck Tales 3"), None);
        assert_eq!(
            f.recognise("Duck Tales 2").map(|(g, _)| g).as_deref(),
            Some("Duck Tales 2")
        );
    }
}

#[cfg(test)]
mod known_games {
    use super::*;
    use crate::known::Known;

    fn cfg() -> Config {
        let mut c = Config::for_test_with_min_final(1);
        c.game.name = "Ninja Gaiden (NES)".into();
        c.game.category = "Any%".into();
        c
    }

    fn vote() -> TitleVote {
        let mut v = TitleVote::default();
        v.know_games(Known::shipped().with_aliases(["Arcathlon", "Big 20 #23 run"].into_iter()));
        v.know_categories(vec![("Any%".into(), 3000), ("Traditional".into(), 400)]);
        v
    }

    const MIN: i64 = 60_000;

    fn named(game: &str, category: &str) -> Option<(String, Option<String>)> {
        Some((game.to_string(), Some(category.to_string())))
    }

    /// A known game's header names it under the dictionary's spelling,
    /// apostrophe and all, with its own category — on the third pass as any
    /// title is. A game a roster lists goes the roster road while the
    /// matcher can place the reading, and the vote stands aside: Arcathlon
    /// #10 put R.C. Pro-Am, Fester's Quest and Gargoyle's Quest II on one,
    /// and what a run of them is filed under is decided at the gate
    /// (`app::known_games_tests`), from the roster's name and the pane's
    /// line. The vote still names what the matcher cannot place.
    #[test]
    fn a_known_games_header_is_filed_under_the_dictionarys_spelling() {
        let cfg = cfg();
        let roster = |t: &str| crate::roster::canonical_foreign(t);
        let listed = |g: &str| Some((g.to_string(), None));
        let mut v = vote();
        let sub = Some("One Loop (24 Tracks)");
        for (i, t) in ["R.C. Pro-Am", "RC. Pro-Am", "RC ProAn"].iter().enumerate() {
            assert_eq!(roster(t), listed("R.C. Pro-Am"), "{t:?}");
            assert_eq!(v.observe(Some(t), sub, 8, &cfg, i as i64 * MIN), None);
        }
        assert_eq!(v.settled(), None);
        // Nobody knows "X.Y. Ab-Cd": the shape a title needs still holds.
        let mut v = vote();
        for i in 0..5 {
            assert_eq!(v.observe(Some("X.Y. Ab-Cd"), sub, 8, &cfg, i * MIN), None);
        }
        let mut v = vote();
        let reads = [
            ("Foster's Quast", "NTSC Giitchless is"),
            ("Fosters Quast", "NISC Glitchlass 2d"),
            ("Fustur s Quast", "NTSC Gittchiess"),
        ];
        for (i, (t, s)) in reads.iter().enumerate() {
            assert_eq!(roster(t), listed("Fester's Quest"), "{t:?}");
            let got = v.observe(Some(t), Some(s), 8, &cfg, i as i64 * MIN);
            assert_eq!(got, None, "{t:?}");
        }
        // Past the matcher, the vote: Kid Icarus as 2026-11-05 read it, the
        // lines under it damaged, is Kid Icarus under its own "Any%".
        let ki = named("Kid Icarus", "Any%");
        let mut v = vote();
        let reads = [
            ("Kus Icarus", "Any%o"),
            ("Kus Icarus", "Any% c"),
            ("Kus Icarus", "An y%o 1"),
            ("Kus Icarus", "Any %"),
        ];
        for (i, (t, s)) in reads.iter().enumerate() {
            assert_eq!(roster(t), None, "{t:?}");
            let got = v.observe(Some(t), Some(s), 8, &cfg, i as i64 * MIN);
            assert_eq!(got, if i >= 2 { ki.clone() } else { None }, "{t:?}");
        }
        assert_eq!(v.settled(), ki);
        // And one of its own categories is never noise: the line stops
        // reading, the passes without it outnumber the passes with, and the
        // game is still under "Any%".
        for i in 4..12 {
            assert_eq!(v.observe(Some("Kus Icarus"), None, 8, &cfg, i * MIN), ki);
        }
        // A line that is nobody's is noise as before, on under half.
        let mut v = vote();
        for i in 0..5 {
            let s = (i == 0).then_some("ott");
            v.observe(Some("Kus Icarus"), s, 8, &cfg, i * MIN);
        }
        assert_eq!(v.settled(), Some(("Kid Icarus".to_string(), None)));
        // A game nobody lists is named as before, as the pane spells it.
        let mut v = vote();
        let t = Some("Bubble Bobble");
        assert_eq!(v.observe(t, Some("Any%"), 8, &cfg, 0), None);
        assert_eq!(v.observe(t, Some("Any%"), 8, &cfg, MIN), None);
        assert_eq!(
            v.observe(t, Some("Any%"), 8, &cfg, 2 * MIN),
            named("Bubble Bobble", "Any%")
        );
    }

    /// A reading two known games fit, one too weak for the dictionary, and
    /// a category line read as the title are each the game the pane was
    /// named as minutes ago — and nothing at all on a pane that was not.
    /// The pane here was named by the rosters, as the gate does on a clean
    /// read of a game an Arcathlon lists (`saw_roster`).
    #[test]
    fn the_panes_memory_places_what_the_dictionary_cannot() {
        let cfg = cfg();
        let roster = |t: &str| crate::roster::canonical_foreign(t).map(|(g, _)| g);
        let fester = "Fester's Quest";
        let fq = named(fester, "NTSC Glitchless");
        let sub = Some("NTSC Glitchless");
        let mut v = vote();
        for i in 0..3 {
            assert_eq!(roster(fester).as_deref(), Some(fester));
            assert_eq!(v.observe(Some(fester), sub, 8, &cfg, i * MIN), None);
            v.saw_roster(fester, None, sub, i * MIN);
        }
        for (i, t) in ["Quest", "Quast", "ers Quest", "Fastur 5s Quust"]
            .iter()
            .enumerate()
        {
            let at = (3 + i as i64) * MIN;
            let got = v.observe(Some(t), sub, 8, &cfg, at);
            if roster(t).is_some() {
                // The matcher's: "Quest" (which it would call Fester's
                // Quest on any pane) and "ers Quest". The memory agrees.
                assert_eq!(roster(t).as_deref(), Some(fester), "{t:?}");
                assert_eq!(got, None, "{t:?}");
            } else {
                assert_eq!(got, fq, "{t:?}");
            }
        }
        assert_eq!(roster("Quast"), None);
        assert_eq!(roster("Fastur 5s Quust"), None);
        assert_eq!(v.remembered("Quest", 6 * MIN), Some((fester.into(), None)));
        // The memory runs from the last reading the dictionary placed or
        // all but placed ("Fastur 5s Quust", at six minutes); a fragment
        // placed by the memory does not renew it, and sixteen minutes on
        // "Quast" is a title nobody knows again.
        assert_eq!(v.observe(Some("Quast"), sub, 8, &cfg, 14 * MIN), fq);
        assert_eq!(v.observe(Some("Quast"), sub, 8, &cfg, 20 * MIN), fq);
        assert_eq!(v.observe(Some("Quast"), sub, 8, &cfg, 22 * MIN), None);
        assert_eq!(v.remembered("Quest", 22 * MIN), None);
        // On a pane never named: a piece of two games is nobody's to the
        // vote, however often it reads, and to the memory.
        let mut v = vote();
        for i in 0..6 {
            assert_eq!(v.observe(Some("Quest"), sub, 8, &cfg, i * MIN), None);
            assert_eq!(v.remembered("Quest", i * MIN), None);
        }
        // R.C. Pro-Am's category line, read as the title: the vote's by the
        // dictionary, or the rosters' own memory of the line under their
        // header (`continuity`), which speaks first.
        let rc = "R.C. Pro-Am";
        let line = Some("Any% One Loop (24 Tracks)");
        let mut v = vote();
        for i in 0..3 {
            v.saw_roster(rc, None, line, i * MIN);
        }
        assert_eq!(v.line_of(rc, 3 * MIN), Some("Any% One Loop 24 Tracks"));
        for t in [
            "One 000 274 Tracks",
            "Ary s Ore Loop 74 Tracks",
            "(24 Tracks)",
        ] {
            assert_eq!(roster(t), None, "{t:?}");
            let got = v
                .observe(Some(t), None, 8, &cfg, 4 * MIN)
                .or_else(|| v.continuity(t, 4 * MIN))
                .map(|(g, _)| g);
            assert_eq!(got.as_deref(), Some(rc), "{t:?}");
        }
        let mut v = vote();
        for t in [
            "One 000 274 Tracks",
            "Ary s Ore Loop 74 Tracks",
            "(24 Tracks)",
        ] {
            for i in 0..5 {
                assert_eq!(v.observe(Some(t), None, 8, &cfg, i * MIN), None, "{t:?}");
                assert_eq!(v.continuity(t, i * MIN), None, "{t:?}");
            }
        }
    }

    /// What the rosters remember of a pane is of the game they named: the
    /// line under one game's header is no category of the next, a line
    /// nobody has met does not displace the one the pane has been reading
    /// on the pass it is read, and a piece of two games is the one of them
    /// the pane was named, whichever the matcher reaches first.
    #[test]
    fn the_rosters_memory_of_a_pane_is_of_the_game_they_named() {
        let mut v = vote();
        v.saw_roster("Fester's Quest", None, Some("NTSC Giitchless is"), 0);
        assert_eq!(v.roster_line(MIN), Some("NTSC Glitchless"));
        assert_eq!(v.line_of("Fester's Quest", MIN), Some("NTSC Glitchless"));
        assert_eq!(v.line_of("Kid Icarus", MIN), None);
        v.saw_roster("Kid Icarus", None, None, MIN);
        assert_eq!(v.roster_line(MIN), None);
        assert_eq!(v.line_of("Kid Icarus", MIN), None);
        // The first line read is all there is to go on.
        v.saw_roster("Kid Icarus", None, Some("ott"), 2 * MIN);
        assert_eq!(v.file_category("Kid Icarus", "ott", 2 * MIN), "ott");
        v.saw_roster("Kid Icarus", None, Some("Any% c"), 3 * MIN);
        assert_eq!(v.file_category("Kid Icarus", "Any% c", 3 * MIN), "Any%");
        // Each on the pass a run happened to close on, the roster's header
        // read clean above it.
        for (i, line) in ["2h", "Ary", "Warpless", "Warpless"].iter().enumerate() {
            let at = (4 + i as i64) * MIN;
            v.saw_roster("Kid Icarus", None, Some(line), at);
            assert_eq!(v.file_category("Kid Icarus", line, at), "Any%", "{line:?}");
            assert_eq!(v.line_of("Kid Icarus", at), Some("Any%"), "{line:?}");
        }
        // A line that keeps reading is believed on its third pass, and
        // remembered from then.
        v.saw_roster("Kid Icarus", None, Some("Warpless"), 8 * MIN);
        assert_eq!(
            v.file_category("Kid Icarus", "Warpless", 8 * MIN),
            "Warpless"
        );
        assert_eq!(v.line_of("Kid Icarus", 8 * MIN), Some("Warpless"));
        // "Quest" on a pane named Gargoyle's Quest II is that game; the
        // matcher alone says Fester's Quest, which has no numeral to lose.
        let fester = Some(("Fester's Quest".to_string(), None));
        assert_eq!(crate::roster::canonical_foreign("Quest"), fester);
        let mut v = vote();
        v.saw_roster("Gargoyle's Quest II", None, Some("Any%"), 0);
        assert_eq!(
            v.remembered("Quest", MIN),
            Some(("Gargoyle's Quest II".to_string(), None))
        );
        // A reading one game fits is not the memory's to place.
        assert_eq!(v.remembered("Quest II", MIN), None);
        assert_eq!(v.remembered("Fester's Quest", MIN), None);
    }

    /// A switch to a game nobody lists that shares a word with the game
    /// the pane was named minutes ago is not that game: "Dragon Power"
    /// after Dragon Warrior II was filed as it on one read.
    #[test]
    fn a_game_sharing_a_word_with_the_last_one_is_not_it() {
        let cfg = cfg();
        let mut v = vote();
        for i in 0..3 {
            v.observe(Some("Dragon Warrior II"), Some("Any%"), 8, &cfg, i * MIN);
        }
        assert_eq!(
            v.observe(Some("Dragon Power"), Some("Any%"), 8, &cfg, 4 * MIN),
            None
        );
        assert_eq!(
            v.observe(Some("Dragon Power"), Some("Any%"), 8, &cfg, 5 * MIN),
            None
        );
        assert_eq!(
            v.observe(Some("Dragon Power"), Some("Any%"), 8, &cfg, 6 * MIN),
            named("Dragon Power", "Any%")
        );
    }

    /// The rosters' own memory of the pane counts: Celeste Mario's Zap n
    /// Dash read clean goes the roster road, and the readings between
    /// ("te Mano s Za if Dashl", 24 rows of them filed as a game) are that
    /// game, filed as the roster files it. Without it they are, as before,
    /// a title nobody knows.
    #[test]
    fn a_roster_named_pane_keeps_its_name_through_heavier_damage() {
        let cfg = cfg();
        let celeste = "Celeste Mario's Zap n Dash";
        let big = named(celeste, "Big 20 #23");
        let sub = Some("Glitchless (Deluxe)");
        let mut v = vote();
        v.saw_roster(celeste, Some("Big 20 #23"), sub, 0);
        for (i, t) in [
            "te Mano s Za if Dashl",
            "sto Maro s Za if",
            "to Za fu Dashl",
            "le Mano s Za Washi",
            "Za Dashl",
        ]
        .iter()
        .enumerate()
        {
            let at = (1 + i as i64) * MIN;
            assert_eq!(v.observe(Some(t), sub, 3, &cfg, at), big, "{t:?}");
        }
        let mut cold = vote();
        assert_eq!(
            cold.observe(Some("te Mano s Za if Dashl"), sub, 3, &cfg, 0),
            None
        );
        assert_eq!(cold.settled(), None);
    }

    /// A damaged name the database holds with a finish over two broadcasts
    /// does not become a name of its own: on a pane the rosters named
    /// Celeste Mario's Zap n Dash it is still that game, at once.
    #[test]
    fn an_evidenced_misread_does_not_outrank_the_panes_memory() {
        let cfg = cfg();
        let celeste = "Celeste Mario's Zap n Dash";
        let sub = Some("Glitchless (Deluxe)");
        let mut k = Known::shipped();
        let n = k.admit(vec![crate::known::Evidence {
            name: "te Mano s Za if Dashl".into(),
            runs: 24,
            sessions: 2,
            finished: 1,
        }]);
        assert_eq!(n, 0);
        let mut v = TitleVote::default();
        v.know_games(k);
        v.know_categories(vec![("Any%".into(), 3000)]);
        v.saw_roster(celeste, Some("Big 20 #23"), sub, 0);
        assert_eq!(
            v.observe(Some("te Mano s Za if Dashl"), sub, 3, &cfg, MIN),
            named(celeste, "Big 20 #23")
        );
    }

    /// A game nobody lists, played one evening and finished, keeps its
    /// spelling the next day: "Bubble Bobbie" is not a second game. Its
    /// whole only — a clipped piece of it is a title nobody knows.
    #[test]
    fn a_game_finished_once_keeps_its_spelling_the_next_day() {
        let cfg = cfg();
        let mut k = Known::shipped();
        let n = k.admit(vec![crate::known::Evidence {
            name: "Bubble Bobble".into(),
            runs: 5,
            sessions: 1,
            finished: 1,
        }]);
        assert_eq!(n, 1);
        let mut v = TitleVote::default();
        v.know_games(k.clone());
        v.know_categories(vec![("Any%".into(), 3000)]);
        let mut got = None;
        for i in 0..3 {
            got = v.observe(Some("Bubble Bobbie"), Some("Any%"), 8, &cfg, i * MIN);
        }
        assert_eq!(got, named("Bubble Bobble", "Any%"));
        let mut v = TitleVote::default();
        v.know_games(k);
        v.know_categories(vec![("Any%".into(), 3000)]);
        for i in 0..3 {
            got = v.observe(Some("ubble Bob"), Some("Any%"), 8, &cfg, i * MIN);
        }
        assert_eq!(got, named("ubble Bob", "Any%"));
    }

    /// A database name never outranks what the pane was named minutes ago.
    /// "Mano s 7a ashi" is past what the memory places on Celeste Mario's
    /// Zap n Dash, so with three runs and a finish it would be a name; a
    /// reading two edits from it that the memory does place is Celeste on
    /// a pane named Celeste, and the misread only on a pane named nothing.
    #[test]
    fn a_database_name_does_not_outrank_the_panes_memory() {
        let cfg = cfg();
        let celeste = "Celeste Mario's Zap n Dash";
        let sub = Some("Glitchless (Deluxe)");
        let mut k = Known::shipped();
        let n = k.admit(vec![crate::known::Evidence {
            name: "Mano s 7a ashi".into(),
            runs: 3,
            sessions: 1,
            finished: 1,
        }]);
        assert_eq!(n, 1);
        let read = "Mano s Za Dashi";
        assert!(matches!(k.snap(read), crate::known::Snap::Whole(_)));
        assert!(k.still(read, k.named(celeste).unwrap()));
        let mut v = TitleVote::default();
        v.know_games(k.clone());
        v.know_categories(vec![("Any%".into(), 3000)]);
        v.saw_roster(celeste, Some("Big 20 #23"), sub, 0);
        assert_eq!(
            v.observe(Some(read), sub, 3, &cfg, MIN),
            named(celeste, "Big 20 #23")
        );
        let mut v = TitleVote::default();
        v.know_games(k);
        v.know_categories(vec![("Any%".into(), 3000)]);
        let mut got = None;
        for i in 0..3 {
            got = v.observe(Some(read), None, 3, &cfg, i * MIN);
        }
        assert_eq!(got.map(|g| g.0).as_deref(), Some("Mano s 7a ashi"));
    }

    /// A `[[games]]` board's name, clipped, is the board: "thion 2" and
    /// "athion" were 34 rows of games.
    #[test]
    fn a_clipped_board_name_is_not_a_game() {
        let cfg = cfg();
        for t in ["thion 2", "thion #7", "athion", "‘athion", "athlon"] {
            let mut v = vote();
            for i in 0..5 {
                assert_eq!(v.observe(Some(t), None, 10, &cfg, i * MIN), None, "{t:?}");
            }
        }
    }

    /// The percent sign is what OCR damages, and a scrap after a category
    /// is not part of it.
    #[test]
    fn a_damaged_percent_sign_and_a_trailing_scrap_do_not_make_a_category() {
        for (read, want) in [
            ("Any", "Any%"),
            ("Anys", "Any%"),
            ("Anye", "Any%"),
            ("Any%o", "Any%"),
            ("Any %", "Any%"),
            ("Any %o", "Any%"),
            ("aAny", "aAny"),
            ("JP Any%e", "JP Any%"),
            ("Any% No Wild Warp", "Any% No Wild Warp"),
            ("Any% 23", "Any% 23"),
            ("Anyone", "Anyone"),
            ("Traditional", "Traditional"),
        ] {
            assert_eq!(repair_percent(read), want, "{read:?}");
        }
        let v = vote();
        for (read, want) in [
            ("Any% c", "Any%"),
            ("Any% we", "Any%"),
            ("Anys 21", "Any%"),
            ("Any% 23", "Any%"),
            ("Any eri", "Any%"),
            ("Any% G7", "Any%"),
            ("Any% 2u3", "Any%"),
            ("Traditonal", "Traditional"),
            // More said is another category.
            ("Any% Warpless", "Any% Warpless"),
            ("Any% No Wild Warp", "Any% No Wild Warp"),
            // And so is a short word in capitals, or a player count.
            ("Any% NMG", "Any% NMG"),
            ("Any% 2P", "Any% 2P"),
            ("Any% NG", "Any% NG"),
            ("Any% JP", "Any% JP"),
            ("100% NMG", "100% NMG"),
        ] {
            assert_eq!(v.settle_line(None, read, false), want, "{read:?}");
        }
        for read in ["Any% NMG", "Any% 2P"] {
            assert_eq!(v.settle_category(read), read);
        }
        // Through the vote: a game nobody lists keeps its category as read.
        let cfg = cfg();
        let mut v = vote();
        let mut got = None;
        for i in 0..3 {
            got = v.observe(Some("Bubble Bobble"), Some("Any% 2P"), 8, &cfg, i * MIN);
        }
        assert_eq!(got, named("Bubble Bobble", "Any% 2P"));
        // A listed game's too: Kid Icarus is listed with "Any%".
        let v = vote();
        assert_eq!(v.settle_line(Some("Kid Icarus"), "Any% c", false), "Any%");
        assert_eq!(
            v.settle_line(Some("Kid Icarus"), "Any% NMG", false),
            "Any% NMG"
        );
    }

    /// After the race a run of one of its games is filed under the line the
    /// pane prints, and a line read once that nobody has met does not
    /// displace the one the pane has been reading.
    #[test]
    fn a_line_nobody_has_met_does_not_displace_the_panes() {
        let mut v = vote();
        v.saw_roster("Moon Crystal", Some("Big 20 #23"), Some("Any%"), 0);
        for line in [
            "Any", "Anys", "Anye", "Anys 21", "Any 2u3", "Any% 23", "Ary", "ott", "An 17", "aAny",
        ] {
            assert_eq!(
                v.file_category("Moon Crystal", line, MIN),
                "Any%",
                "{line:?}"
            );
        }
        // A line that keeps reading is believed on its third pass.
        assert_eq!(v.file_category("Moon Crystal", "Warpless", 2 * MIN), "Any%");
        assert_eq!(v.file_category("Moon Crystal", "Warpless", 3 * MIN), "Any%");
        assert_eq!(
            v.file_category("Moon Crystal", "Warpless", 4 * MIN),
            "Warpless"
        );
        // Die Hard's "Any% (Beginner)", 2026-12-21: the reader hangs a scrap
        // on the line or reads the scrap alone, the first legible read of
        // the evening was already damaged, and sixty runs went under twelve
        // categories. A scrap alone never reaches here (under three letters
        // it is not a line), so what it must not do is displace the line.
        let mut v = vote();
        v.saw_roster("Die Hard", Some("Big 20 #23"), Some("ny% (Beginner) ee"), 0);
        assert_eq!(v.roster_line(0), Some("Any% Beginner"));
        for scrap in ["ee", "oe", "2e", "se", "soe", "seo", "oo"] {
            v.saw_roster("Die Hard", Some("Big 20 #23"), Some(scrap), MIN);
            v.saw_roster("Die Hard", Some("Big 20 #23"), Some(scrap), MIN);
            v.saw_roster("Die Hard", Some("Big 20 #23"), Some(scrap), MIN);
            assert_eq!(
                v.line_of("Die Hard", MIN),
                Some("Any% Beginner"),
                "{scrap:?}"
            );
        }
        for line in [
            "ny% Beginner ee",
            "ny% Beginner",
            "ny% Beginner oe",
            "ny% Beginner 2s",
            "Beginner ee",
            "Beginner ees",
            "1% Beginner",
            "Beginner",
            "soe",
            "2eo",
        ] {
            assert_eq!(
                v.file_category("Die Hard", line, MIN),
                "Any% Beginner",
                "{line:?}"
            );
        }
        let mut v = vote();
        let celeste = "Celeste Mario's Zap n Dash";
        v.saw_roster(celeste, Some("Big 20 #23"), Some("Glitchless (Deluxe)"), 0);
        assert_eq!(v.roster_line(0), Some("Glitchless Deluxe"));
        for line in [
            "Celuxe",
            "Oeluxe",
            "Deluxe",
            "slitchless Deluxe",
            "Giitchless Oeluxe",
            "Glitcntess De xe",
            "slitchless Ce xa",
            "tchless De xa",
            "Oguxe",
        ] {
            assert_eq!(
                v.file_category(celeste, line, MIN),
                "Glitchless Deluxe",
                "{line:?}"
            );
        }
        // A game with no curated category is filed as before.
        let mut v = vote();
        v.saw_roster("Jaws", Some("Big 20 #23"), Some("Any%"), 0);
        assert_eq!(v.file_category("Jaws", "Lowest", MIN), "Lowest");
    }

    /// Scratch for a change to the vote or the dictionary: replay the
    /// title vote over a board log (`[debug] board_log`, the self-audit's
    /// `boards-<vod>.jsonl`) and print what each pass was named, the roster
    /// road included (with the category the gate would file a game under
    /// whose roster gives none; a race game's is the race's here, whatever
    /// the date), with and without the dictionary.
    ///
    ///   NG_BOARDS=self-audit/boards-2912288246.jsonl cargo test --release \
    ///     replays_the_title_vote -- --ignored --nocapture
    ///
    /// With NG_BOARDS_READS set it also lists every header the vote named
    /// and as what ("Kid Icarus <- Kod boarus").
    #[test]
    #[ignore]
    fn replays_the_title_vote_over_a_board_log() {
        let Ok(path) = std::env::var("NG_BOARDS") else {
            return;
        };
        let cfg = Config::load(std::path::Path::new("live.toml")).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        for with in [false, true] {
            let mut v = TitleVote::default();
            if with {
                v.know_games(
                    Known::shipped().with_aliases(cfg.games.iter().map(|a| a.name.as_str())),
                );
            }
            v.know_categories(Vec::new());
            let mut tally: std::collections::BTreeMap<String, u32> = Default::default();
            let mut reads: std::collections::BTreeMap<String, u32> = Default::default();
            let mut last = i64::MIN;
            for line in text.lines() {
                let Ok(b) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                let at = b["at_ms"].as_i64().unwrap_or(0);
                if at == last {
                    continue;
                }
                last = at;
                let (Some(title), sub) = (b["title"].as_str(), b["subtitle"].as_str()) else {
                    continue;
                };
                let rows = b["rows"].as_array().map_or(0, Vec::len);
                let voted = v.observe(Some(title), sub, rows, &cfg, at);
                let roster = crate::roster::canonical_foreign(title);
                let name = if board::game_matches(title, &cfg.game.name) {
                    "(tracked)".to_string()
                } else if board::names_an_alias(title, &cfg) {
                    "(board)".to_string()
                } else if let Some((g, c)) = roster {
                    // As the gate does: the pane's memory against the
                    // matcher's answer for a piece of several games, and a
                    // game its roster gives no category under the line.
                    let (g, c, road) = match v.remembered(title, at) {
                        Some((m, mc)) if m != g => (m, mc, "memory"),
                        _ => {
                            v.saw_roster(&g, c.as_deref(), sub, at);
                            (g, c, "roster")
                        }
                    };
                    // And a game of the race once the race is over: the line
                    // under its header, in the goal's spelling when it is
                    // the goal (`app::apply_identity`).
                    let goal =
                        crate::roster::race_goal_of(&g).filter(|_| crate::roster::race_over(at));
                    let c = if goal.is_some() || c.is_none() {
                        let read = sub
                            .map(display_category)
                            .filter(|l| l.chars().filter(|c| c.is_alphabetic()).count() >= 3)
                            .map(|l| v.file_category(&g, &l, at))
                            .or_else(|| v.line_of(&g, at).map(str::to_string));
                        match goal {
                            None => v.tallied_category(&g).or(read),
                            Some(goal) => {
                                read.map(|l| if same_category(&l, &goal) { goal } else { l })
                            }
                        }
                    } else {
                        c
                    };
                    format!("{g} | {} [{road}]", c.unwrap_or_default())
                } else if let Some((g, c)) = voted {
                    *reads.entry(format!("{g} <- {title}")).or_insert(0) += 1;
                    format!("{g} | {}", c.unwrap_or_default())
                } else if let Some((g, _)) = v.continuity(title, at) {
                    v.refresh_roster(at);
                    format!("{g} [continuity]")
                } else {
                    "(nothing)".to_string()
                };
                *tally.entry(name).or_insert(0) += 1;
            }
            println!(
                "--- {} the dictionary",
                if with { "with" } else { "without" }
            );
            for (name, n) in &tally {
                println!("{n:6}  {name}");
            }
            if std::env::var("NG_BOARDS_READS").is_ok() {
                for (read, n) in &reads {
                    println!("{n:6}  {read}");
                }
            }
        }
    }
}
