//! The games a damaged pane header may be read as, under
//! `follow_title = "any"`: a dictionary that damage cannot add to.
//!
//! The title vote (`identity::TitleVote`) names a game no roster lists from
//! its header, and for six weeks it spelled each one the way the pane read
//! it that minute: "te Mano s Za if Dashl" for Celeste Mario's Zap n Dash,
//! "Foster s Quast", "Kus Icarus", "Quest II", "RC ProAn" — 88 names for a
//! dozen games. The snap it had compared a settled spelling with EVERY
//! distinct name in the database, within a fifth of its length: too tight
//! for a header that lost its first six letters, and fed by its own
//! mistakes, since a damaged name once stored was a known one.
//!
//! What is known here is three things, in this order:
//!
//! - every game of the shipped rosters (`assets/big20-roster.toml`,
//!   `assets/arcathlon-rosters.toml`);
//! - the curated titles of `assets/games.toml`, games he plays that no
//!   roster lists, each with the categories he runs where they are known;
//! - names from the database that are well evidenced AND could not be a
//!   damaged reading of something above, by the loosest measure used
//!   anywhere here (see [`Known::admit`]).
//!
//! A reading is matched on its folded stem (`roster::fold_title`) against
//! those names only, as a piece of the name with a few edits: the pane's
//! damage is to clip a header, mostly at the left, and to confuse letters.
//! The answer has to be one game. "Quest" fits Fester's Quest and
//! Gargoyle's Quest II alike and names neither; the vote then asks which
//! of them this pane was last named as, and refuses when it was neither.
//!
//! How far a reading may be from a name was set against the names
//! themselves: of the 116 the build ships, taken one at a time out of the
//! dictionary and read clean against the rest, 3% are within a quarter of
//! their length of a piece of another name, 11% within a third and 42%
//! within a half. So a quarter is what the dictionary allows by itself; and
//! the heavier damage — "te Mano s Za if Dashl" is five edits in sixteen
//! from the tail of its name, "le Mano s Za Washi" seven in fourteen — is
//! placed only against the ONE game the pane was named as minutes ago
//! ([`Known::still`]), where a half is asked of one name and not of 116.

use serde::Deserialize;

use crate::roster::fold_title;

/// A name of the dictionary.
#[derive(Debug, Clone)]
pub struct Game {
    /// The spelling a run is filed under, apostrophes and all.
    pub name: String,
    stem: String,
    sequel: Option<u32>,
    /// The categories he runs of it, as filed ("Any% One Loop 24 Tracks"),
    /// where the curated list gives them.
    pub categories: Vec<String>,
    /// What a run of it is filed under when a roster lists the game: the
    /// roster's own category, as `roster::canonical_foreign` would answer
    /// for a clean read, so a game has one answer by either road. `None`
    /// is no roster; `Some(None)` a roster that gives its games no category
    /// (an Arcathlon), whose game is filed under the line his pane prints,
    /// as a curated title is.
    pub roster: Option<Option<String>>,
    /// A `[[games]]` entry's name (an Arcathlon, the race): a board, never a
    /// game. A reading that fits one names nothing.
    pub alias: bool,
    /// A name the database gave ([`Known::admit`]): evidence, not a
    /// spelling anybody checked.
    pub database: bool,
    /// Admitted on a finish alone: matched whole, never as a piece and
    /// never by the pane's memory.
    whole_only: bool,
}

/// What a header read is, by the dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Snap {
    /// The whole name, give or take a fifth of its length in edits.
    Whole(usize),
    /// A piece of exactly one name.
    Piece(usize),
    /// A piece of several names: damage, but nobody's in particular.
    Several(Vec<usize>),
    /// Nothing known.
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default, rename = "game")]
    games: Vec<RawGame>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGame {
    name: String,
    #[serde(default)]
    categories: Vec<String>,
}

/// A name the database holds, with what speaks for it.
#[derive(Debug, Clone)]
pub struct Evidence {
    pub name: String,
    pub runs: i64,
    pub sessions: i64,
    pub finished: i64,
}

/// A database name is known when it has at least this many runs,
const ADMIT_RUNS: i64 = 3;
/// over at least this many broadcasts (over fewer, its whole only),
const ADMIT_SESSIONS: i64 = 2;
/// at least this many of them finished.
const ADMIT_FINISHED: i64 = 1;

/// The shortest stem that can be a piece of a name. Four letters ("Dash",
/// "Quest" less one) fit half the dictionary.
const PIECE_MIN: usize = 5;

/// How many edits a reading of `n` letters may be from the piece of a name
/// the dictionary reads it as: a quarter of its length, and none under
/// eight letters, where one edit is the difference between "oa Kid" and
/// Cowboy Kid.
fn allowed(n: usize) -> usize {
    if n >= 8 {
        n / 4
    } else {
        0
    }
}

/// The same for a line against the categories of ONE game, where there is
/// nothing else to confuse it with: a quarter, and a third from nine up.
fn allowed_line(n: usize) -> usize {
    if n >= 9 {
        n / 3
    } else {
        n / 4
    }
}

/// The fewest edits that turn `read` into some run of consecutive letters
/// of `name`: Levenshtein with the start and the end of `name` free. A
/// header clipped at either end is a run of the name's letters.
pub fn piece_distance(read: &str, name: &str) -> usize {
    let name: Vec<char> = name.chars().collect();
    let mut prev = vec![0usize; name.len() + 1];
    let mut cur = vec![0usize; name.len() + 1];
    for (i, cr) in read.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cn) in name.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(cr != *cn))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev.into_iter().min().unwrap_or(0)
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The rosters and the curated list, read once: what a caller with no
/// database at hand (a run asking whether a later naming is its own game)
/// measures a spelling against.
pub fn shipped() -> &'static Known {
    static SHIPPED: std::sync::OnceLock<Known> = std::sync::OnceLock::new();
    SHIPPED.get_or_init(Known::build)
}

/// The dictionary. See the module.
#[derive(Debug, Clone, Default)]
pub struct Known {
    games: Vec<Game>,
}

impl Known {
    /// The rosters and the curated list: what ships with the build.
    pub fn shipped() -> Known {
        shipped().clone()
    }

    fn build() -> Known {
        let mut k = Known::default();
        let mut rosters = Vec::new();
        if let Some((r, _)) = crate::roster::big20() {
            rosters.push(r);
        }
        rosters.extend(crate::roster::bundled_all());
        for r in &rosters {
            for e in 0..r.size().0 {
                for (name, _) in r.lineup(e) {
                    let category = r.category_of(name).map(str::to_string);
                    k.add(name, Vec::new(), Some(category), false);
                }
            }
        }
        k.add_curated(include_str!("../assets/games.toml"))
            .expect("assets/games.toml is checked by a test");
        k
    }

    /// The curated list: `[[game]]` blocks of `name` and `categories`. A
    /// block naming a game a roster lists adds its categories to it.
    fn add_curated(&mut self, text: &str) -> anyhow::Result<()> {
        let raw: RawFile = toml::from_str(text)?;
        for g in raw.games {
            self.add(&g.name, g.categories, None, false);
        }
        Ok(())
    }

    /// The `[[games]]` entries' names: boards, which a clipped header
    /// ("thion 2", "athion" for Arcathlon #2) must not become a game of.
    pub fn with_aliases<'a>(mut self, names: impl Iterator<Item = &'a str>) -> Known {
        for n in names {
            self.add(n, Vec::new(), None, true);
        }
        self
    }

    fn add(
        &mut self,
        name: &str,
        categories: Vec<String>,
        roster: Option<Option<String>>,
        alias: bool,
    ) {
        let (stem, sequel) = fold_title(name);
        if stem.is_empty() {
            return;
        }
        // An alias is a family of boards ("Arcathlon #7"): its number says
        // which, not what.
        let sequel = if alias { None } else { sequel };
        if let Some(g) = self
            .games
            .iter_mut()
            .find(|g| g.stem == stem && g.sequel == sequel)
        {
            for c in categories {
                if !g.categories.contains(&c) {
                    g.categories.push(c);
                }
            }
            return;
        }
        self.games.push(Game {
            name: name.to_string(),
            stem,
            sequel,
            categories,
            roster,
            alias,
            database: false,
            whole_only: false,
        });
    }

    /// Names from the database, each admitted only when it is well
    /// evidenced — three runs over two broadcasts, one of them finished —
    /// and reads as nothing already known. Both halves matter: "Quest II"
    /// had three finished runs over two broadcasts and is a piece of
    /// Gargoyle's Quest II, and "sto Maro s Za if" had eleven runs and no
    /// finish. Best evidenced first, so a game's clean spelling is in
    /// before its damaged ones are asked about. Returns how many got in.
    ///
    /// "Reads as nothing already known" is asked nearly as loosely as the
    /// pane's memory asks, and of every name
    /// ([`resembles`](Self::resembles)): the damage the dictionary cannot
    /// place by itself is the damage that
    /// would otherwise get in. "te Mano s Za if Dashl" had 24 runs; with a
    /// finish over two broadcasts it would have been a name, and every
    /// later reading of it that name's WHOLE — ahead of the pane's memory
    /// of Celeste Mario's Zap n Dash, and adding to its own evidence. The
    /// cost is a new game whose name resembles a known one ("Dr. Mario":
    /// its one long word is Super Mario Bros.'s) staying unknown, which is
    /// where it was.
    ///
    /// A name with the runs and the finish but one broadcast — a game he
    /// played one evening — is admitted for its WHOLE only: tomorrow's
    /// "Bubble Bobbie" is yesterday's Bubble Bobble and not a second game,
    /// which every database name used to give, and nothing clipped or
    /// remembered is placed on it. Asking for the second broadcast first
    /// defeats itself: the damaged second broadcast is the one that splits
    /// the game. The runs are still asked for: "Mano s 7a ashi" had one,
    /// finished, and is past what any rule here calls Celeste Mario's Zap
    /// n Dash. The refusals above apply all the same, and a category line
    /// of a known game ("Ary s Ore Loop 74 Tracks" had a finish) is no
    /// name either.
    pub fn admit(&mut self, mut names: Vec<Evidence>) -> usize {
        names.sort_by(|a, b| (b.finished, b.runs, &a.name).cmp(&(a.finished, a.runs, &b.name)));
        let mut n = 0;
        for e in names {
            if e.runs < ADMIT_RUNS || e.finished < ADMIT_FINISHED {
                continue;
            }
            if self.snap(&e.name) != Snap::Unknown
                || self.resembles(&e.name).is_some()
                || self.category_line(&e.name).is_some()
            {
                continue;
            }
            let before = self.games.len();
            self.add(&e.name, Vec::new(), None, false);
            if let Some(g) = self.games.get_mut(before) {
                g.database = true;
                g.whole_only = e.sessions < ADMIT_SESSIONS;
                n += 1;
            }
        }
        n
    }

    /// The first name a spelling could be a damaged reading of: within the
    /// distances the pane's memory allows of a piece of it, or every long
    /// word of it one edit from a word of the name; its sequel number
    /// aside. (The memory itself takes one such word, of a pane it knows
    /// was named the game; asked of every name, that refuses 48 of the 116
    /// shipped names where this refuses 43, and the vote keeps a database
    /// name behind the pane's memory in any case.)
    pub fn resembles(&self, name: &str) -> Option<usize> {
        self.games.iter().position(|g| Self::loosely(name, g, true))
    }

    pub fn len(&self) -> usize {
        self.games.len()
    }

    pub fn game(&self, i: usize) -> &Game {
        &self.games[i]
    }

    /// The entry spelled exactly `name`.
    pub fn named(&self, name: &str) -> Option<usize> {
        self.games.iter().position(|g| g.name == name)
    }

    /// Do a reading's sequel number and a name's agree? Equal, or the
    /// reading lost it: nothing ("Gargoyle's Quest" for II), or a numeral
    /// cut short ("New Ghostbusters I"). A reading never gains one.
    fn sequel_fits(read: Option<u32>, name: Option<u32>) -> Option<bool> {
        match (read, name) {
            (a, b) if a == b => Some(true),
            (None, Some(_)) => Some(false),
            (Some(1), Some(n)) if n == 2 || n == 3 => Some(false),
            _ => None,
        }
    }

    /// What a header read is. The whole of a name first — its stem within a
    /// fifth of the longer in edits, the name with the reading's own sequel
    /// number before one the reading would have had to lose — then a piece
    /// of one: five letters or more, within [`allowed`] edits of a run of
    /// the name's letters. Two names the reading is a piece of, with
    /// nothing between them but an edit, are [`Snap::Several`].
    ///
    /// A reading that lost its sequel number fits the name that has one
    /// ("Gargoyle's Quest" is Gargoyle's Quest II, "TMNT" is TMNT 1) unless
    /// a name without it is known as well ("Zelda" beside Zelda II).
    pub fn snap(&self, read: &str) -> Snap {
        let (stem, sequel) = fold_title(read);
        let n = stem.chars().count();
        if n < 4 {
            return Snap::Unknown;
        }
        // (index, edits, the sequel is the reading's own)
        let mut whole: Vec<(usize, usize, bool)> = Vec::new();
        let mut piece: Vec<(usize, usize)> = Vec::new();
        for (i, g) in self.games.iter().enumerate() {
            let exact = if g.alias {
                Some(true)
            } else {
                Self::sequel_fits(sequel, g.sequel)
            };
            let Some(exact) = exact else { continue };
            let d = distance(&stem, &g.stem);
            if d * 5 <= n.max(g.stem.chars().count()) {
                whole.push((i, d, exact));
                continue;
            }
            if n < PIECE_MIN || g.whole_only {
                continue;
            }
            let d = piece_distance(&stem, &g.stem);
            // A board's name gets an edit under eight letters too ("thion
            // 2", "athion"): refusing costs nothing a game would be owed.
            let limit = if g.alias { (n / 4).max(1) } else { allowed(n) };
            if d <= limit {
                piece.push((i, d));
            }
        }
        if !whole.is_empty() {
            // Its own sequel number first, then the fewest edits.
            whole.sort_by_key(|(i, d, exact)| (!*exact, *d, *i));
            let best = whole[0];
            let tied = whole
                .iter()
                .filter(|w| w.2 == best.2 && w.1 == best.1)
                .count();
            return if tied == 1 {
                Snap::Whole(best.0)
            } else {
                Snap::Several(whole.iter().map(|w| w.0).collect())
            };
        }
        piece.sort_by_key(|(i, d)| (*d, *i));
        match piece.as_slice() {
            [] => Snap::Unknown,
            [(i, _)] => Snap::Piece(*i),
            // Clear of the next by two edits: the next is a coincidence.
            [(i, d), (_, next), ..] if next - d >= 2 => Snap::Piece(*i),
            many => Snap::Several(many.iter().map(|p| p.0).collect()),
        }
    }

    /// Is a reading the dictionary could not place a damaged read of THIS
    /// game, for a pane that was named as it minutes ago? Looser than
    /// [`snap`](Self::snap), because the question is no longer "which of a
    /// hundred" but "still this one?": ten letters or more within half
    /// their number of a piece of the name, seven or more within two fifths
    /// ("Tetris" is two edits from a piece of Fester's Quest, three from
    /// one of Celeste Mario's Zap n Dash), or a word of four letters or
    /// more one edit from a word of the name ("to Za fu Dashl": "Dashl").
    ///
    /// Unless the reading is legible and says something else: it carries a
    /// word of five letters or more of the name exactly, and another word
    /// of four or more that is foreign to the name (over half its letters
    /// from any run of the name's). "Dragon Power" on a pane named Dragon
    /// Warrior II minutes ago is three edits in eleven from a piece of that
    /// name, nearer than most of Celeste's damaged headers are to theirs,
    /// and was filed as it on one pass. Without the exact word the reading
    /// is damage, where a foreign word proves nothing ("to Mano's Za
    /// Onshl", "fanos Za if Dashl"). What this leaves: a reading whose
    /// only long word is the name's ("Quest of Ki" after Fester's Quest),
    /// since its short words are what the damage of "to Za fu Dashl" looks
    /// like too.
    pub fn still(&self, read: &str, i: usize) -> bool {
        let g = &self.games[i];
        let (_, sequel) = fold_title(read);
        if g.whole_only || (!g.alias && Self::sequel_fits(sequel, g.sequel).is_none()) {
            return false;
        }
        Self::loosely(read, g, false)
    }

    /// [`still`](Self::still) less the sequel number: the letters alone.
    /// With `every`, the word rule asks every long word of the reading to
    /// be one edit from a word of the name, not one of them: what a
    /// database name is asked ([`resembles`](Self::resembles)), which has
    /// no pane to have been named on.
    fn loosely(read: &str, g: &Game, every: bool) -> bool {
        let words = |s: &str| -> Vec<String> {
            crate::board::normalise_title(s)
                .split(' ')
                .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 4)
                .map(str::to_string)
                .collect()
        };
        let (own, said) = (words(&g.name), words(read));
        let legible = said
            .iter()
            .any(|w| w.chars().count() >= 5 && own.contains(w));
        let foreign = |w: &String| piece_distance(w, &g.stem) * 2 > w.chars().count();
        if legible && said.iter().any(foreign) {
            return false;
        }
        let (stem, _) = fold_title(read);
        let n = stem.chars().count();
        let d = piece_distance(&stem, &g.stem);
        if (n >= 10 && d * 2 <= n) || (n >= 7 && d * 5 <= n * 2) {
            return true;
        }
        let near = |w: &String| own.iter().any(|o| distance(w, o) <= 1);
        if every {
            !said.is_empty() && said.iter().all(near)
        } else {
            said.iter().any(near)
        }
    }

    /// Is a reading all but a piece of THIS game: nine letters or more,
    /// within a third of their number? Not enough for the dictionary to
    /// place it among 116 names (11% of them are that near another), and
    /// enough to say the pane the reading was placed on by memory is still
    /// showing the game.
    pub fn nearly(&self, read: &str, i: usize) -> bool {
        let g = &self.games[i];
        let (stem, sequel) = fold_title(read);
        let n = stem.chars().count();
        !g.whole_only
            && (g.alias || Self::sequel_fits(sequel, g.sequel).is_some())
            && n >= 9
            && piece_distance(&stem, &g.stem) * 3 <= n
    }

    /// Is a header read really the category line of game `i`, the header
    /// line above it missed? R.C. Pro-Am's "Any% One Loop (24 Tracks)" came
    /// back as the title "One 000 274 Tracks" and "Ary s Ore Loop 74 Tracks"
    /// and each was filed as a game. The words of three letters or more:
    /// every one a word of the category, or two of them and at least half.
    pub fn is_category_line_of(&self, read: &str, i: usize) -> bool {
        self.games[i]
            .categories
            .iter()
            .any(|c| reads_as_line(read, c))
    }

    /// The game whose category line a header read is, when it is one's.
    pub fn category_line(&self, read: &str) -> Option<usize> {
        (0..self.games.len()).find(|i| self.is_category_line_of(read, *i))
    }

    /// The category of game `i` a line reads as, if the curated list gives
    /// one it fits: equal, a few edits off, or a piece of it — the line is
    /// clipped the way the header is ("ny% One Loop 24 Tracks", "Celuxe"
    /// for "Glitchless Deluxe"). A line that says MORE than the category
    /// ("Any% Warpless" against "Any%") is another category.
    pub fn category_of(&self, i: usize, line: &str) -> Option<&str> {
        let norm = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '%')
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let x = norm(line);
        let n = x.chars().count();
        let mut fits = self.games[i].categories.iter().filter(|c| {
            let y = norm(c);
            x == y
                || crate::board::edit_close(&x, &y)
                || (n >= 4 && n <= y.chars().count() && piece_distance(&x, &y) <= allowed_line(n))
        });
        let first = fits.next()?;
        // Exactly one, or the one it equals.
        match fits.next() {
            None => Some(first.as_str()),
            Some(_) => self.games[i]
                .categories
                .iter()
                .find(|c| norm(c) == x)
                .map(String::as_str),
        }
    }
}

fn reads_as_line(read: &str, category: &str) -> bool {
    let words = |s: &str| -> Vec<String> {
        crate::board::normalise_title(s)
            .split(' ')
            .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 3)
            .map(str::to_string)
            .collect()
    };
    let (r, c) = (words(read), words(category));
    if r.is_empty() {
        return false;
    }
    let hit = |w: &String| {
        c.iter().any(|o| {
            o == w
                || (w.chars().count() >= 5 && distance(w, o) <= 1)
                || (w.chars().count() >= 4 && o.ends_with(w.as_str()))
        })
    };
    let hits = r.iter().filter(|w| hit(w)).count();
    let long = r.iter().any(|w| w.chars().count() >= 4 && hit(w));
    long && (hits == r.len() || (hits >= 2 && hits * 2 >= r.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shipped() -> Known {
        Known::shipped().with_aliases(["Arcathlon", "Big 20 #23 run"].into_iter())
    }

    /// What the dictionary alone makes of a reading: "=Name" placed,
    /// "several", "board" (an alias) or "-".
    fn says(k: &Known, read: &str) -> String {
        match k.snap(read) {
            Snap::Whole(i) | Snap::Piece(i) if k.game(i).alias => "board".into(),
            Snap::Whole(i) | Snap::Piece(i) => format!("={}", k.game(i).name),
            Snap::Several(_) => "several".into(),
            Snap::Unknown => "-".into(),
        }
    }

    /// The curated list parses, and every name in it folds to something.
    #[test]
    fn the_shipped_dictionary_holds_the_rosters_and_the_curated_titles() {
        let k = Known::shipped();
        for n in [
            "Celeste Mario's Zap n Dash",
            "Fester's Quest",
            "Kid Icarus",
            "Gargoyle's Quest II",
            "R.C. Pro-Am",
            "California Raisins",
            "Tetris",
            "Crystal Palace",
            "Arkista's Ring",
        ] {
            assert!(k.named(n).is_some(), "{n}");
        }
        // A roster game keeps the roster's category; the curated list adds
        // the categories he runs of it.
        let mp = k.game(k.named("Mini Putt").unwrap());
        assert_eq!(mp.roster, Some(Some("Big 20 #23".into())));
        assert_eq!(mp.categories, vec!["Traditional".to_string()]);
        // A curated title is filed under the line the pane prints, and so
        // is one an Arcathlon lists: that event gives its games no category.
        let ki = k.game(k.named("Kid Icarus").unwrap());
        assert_eq!(ki.roster, Some(None));
        assert_eq!(ki.categories, vec!["Any%".to_string()]);
        assert_eq!(k.game(k.named("Dragon Warrior II").unwrap()).roster, None);
        // Every clean name is itself, whole: no two entries are one name.
        for i in 0..k.len() {
            let g = k.game(i).name.clone();
            assert_eq!(k.snap(&g), Snap::Whole(i), "{g}");
        }
    }

    /// Every spelling the database held on 2026-11-30 for a game played on
    /// its own pane after 2026-10-11, as the vote stored it (punctuation
    /// already gone), and what the dictionary alone makes of it.
    #[test]
    fn the_spellings_the_database_held_are_the_games_they_were() {
        let k = shipped();
        let fester = "=Fester's Quest";
        let gargoyle = "=Gargoyle's Quest II";
        let icarus = "=Kid Icarus";
        let rc = "=R.C. Pro-Am";
        for (read, want) in [
            ("Fester s Quest", fester),
            ("Foster s Quast", fester),
            ("Foster s Quest", fester),
            ("Fosters Quast", fester),
            ("Fustur s Quast", fester),
            ("esters Quest", fester),
            ("Gargoyle s Quest II", gargoyle),
            ("Gargoyles Quest II", gargoyle),
            ("Guargayle s Quust II", gargoyle),
            ("Sargoyle s Quest II", gargoyle),
            ("sargoyle s Quest II", gargoyle),
            ("Quest II", gargoyle),
            ("s Quest II", gargoyle),
            // The pane read the header without its numeral on 41 passes of
            // the hours it read it with: one game, until the curated list
            // says there are two.
            ("Gargoyle s Quest", gargoyle),
            ("Kid Icarus", icarus),
            ("Kus Icarus", icarus),
            ("Icarus", icarus),
            ("RC ProAn", rc),
            ("RC ProAmn", rc),
            ("aw Ghostbusters I", "=New Ghostbusters II"),
            ("Celeste Mario's Zap n Dash", "=Celeste Mario's Zap n Dash"),
            ("Crystalis", "=Crystalis"),
            ("Dragon Warrior II", "=Dragon Warrior II"),
            // A piece of two games, an edit apart: the pane's memory says.
            ("ers Quest", "several"),
            // Boards, clipped: never games.
            ("thion 2", "board"),
            ("thion 3", "board"),
            ("thion 7", "board"),
            ("athion", "board"),
            ("Arcathlon", "board"),
            // Too far for the dictionary by itself. Each is placed by the
            // pane's memory (the next test), or is nobody's.
            ("Quast", "-"),
            ("Fastur 5s Quust", "-"),
            ("Kad boarus", "-"),
            ("Ket boarus", "-"),
            ("Kod boarus", "-"),
            ("te Mano s Za if Dashl", "-"),
            ("sto Mano s Za if Dashl", "-"),
            ("sto Mano s Za if", "-"),
            ("sto Maro s Za if", "-"),
            ("sto Mano s Zap", "-"),
            ("to Za fu Dashl", "-"),
            ("Za Dashl", "-"),
            ("anos Za", "-"),
            // Category lines read as titles.
            ("One 000 274 Tracks", "-"),
            ("Ary s Ore Loop 74 Tracks", "-"),
        ] {
            assert_eq!(says(&k, read), want, "{read:?}");
        }
    }

    /// The headers as the pane read them (the self-audit's board logs,
    /// 2026-10-12 to 2026-11-30, with how often), punctuation and all.
    #[test]
    fn the_headers_the_pane_read_are_the_games_they_were() {
        let k = shipped();
        for (read, want) in [
            ("R.C. Pro-Am", "=R.C. Pro-Am"),                               // 1129
            ("RC Pro-Am", "=R.C. Pro-Am"),                                 // 671
            ("RC. Pro-Am", "=R.C. Pro-Am"),                                // 655
            ("C. Pro-Am", "=R.C. Pro-Am"),                                 // 91
            ("Pro-Am", "=R.C. Pro-Am"),                                    // 139
            ("RC Fro-Am", "=R.C. Pro-Am"),                                 // 14
            ("“Kid Icarus", "=Kid Icarus"),                                // 202
            ("Kod Icarus", "=Kid Icarus"),                                 // 41
            ("Kxd Icarus", "=Kid Icarus"),                                 // 14
            ("Fester’s Quest", "=Fester's Quest"),                         // 62
            ("Foster's Quast", "=Fester's Quest"),                         // 83
            ("Fostors Quast", "=Fester's Quest"),                          // 17
            ("Gargoyle’s Quest Il", "=Gargoyle's Quest II"),               // 83
            ("Gargoyle’s Quest", "=Gargoyle's Quest II"),                  // 46
            ("irgoyle’s Quest Il", "=Gargoyle's Quest II"),                // 38
            ("Gargoyle’s Quest I!", "=Gargoyle's Quest II"),               // 27
            ("Quest Il", "=Gargoyle's Quest II"),                          // 134
            ("goyle’s Quest Il", "=Gargoyle's Quest II"),                  // 7
            ("Mario's Zap Dash!", "=Celeste Mario's Zap n Dash"),          // 88
            ("te Mario's Za Dash!", "=Celeste Mario's Zap n Dash"),        // 65
            ("ste Mario’s Za if Dash!", "=Celeste Mario's Zap n Dash"),    // 18
            ("eleste Mario's Za fu Dashl", "=Celeste Mario's Zap n Dash"), // 16
            ("Dragon Warrior Il", "=Dragon Warrior II"),                   // 311
            ("Dragon Warnor Il", "=Dragon Warrior II"),                    // 39
            ("Dragon Warrior", "=Dragon Warrior II"),                      // 28
            ("rystalis", "=Crystalis"),                                    // 20
            ("Cc stalis", "=Crystalis"),                                   // 8
            ("Tetris", "=Tetris"),                                         // 13
            ("Quest", "several"),       // 161: Fester's, Gargoyle's
            ("Crystal", "several"),     // 40: Crystalis, Moon, Palace
            ("Monster", "several"),     // 5
            ("thion #2", "board"),      // 349
            ("‘athion", "board"),       // 73
            ("Arcathion #10", "board"), // 104
            ("athlon", "board"),        // 47
            // One edit in five or six letters is not enough to go on.
            ("oa “Kid", "-"), // not Cowboy Kid
            ("Lagion", "-"),
            ("to Mano’s Zap", "-"),        // 22
            ("to Mano's Za Dashl", "-"),   // 18
            ("Za if Dashl", "-"),          // 20
            ("(24 Tracks)", "-"),          // 53
            ("One Loop (24 Tracks)", "-"), // 28
            ("itchless (Deluxe)", "-"),    // 12
            ("Practice Run", "-"),
            ("Game Total", "-"),
            ("eae ee", "-"),
        ] {
            assert_eq!(says(&k, read), want, "{read:?}");
        }
    }

    /// Games nobody listed are not pieces of ones somebody did; a sequel
    /// number a name does not have is another game; a family with no
    /// number in the reading is its member without one.
    #[test]
    fn a_game_nobody_listed_is_not_a_piece_of_one_somebody_did() {
        let k = shipped();
        for read in [
            "Bubble Bobble",
            "Final Fantasy",
            "Dragon Quest II",
            "Gradius",
            "Life Force",
            "Dr. Mario",
            "Adventures of Lolo",
            "Kid Icarus II",
            "Gargoyle's Quest III",
            "Track and Field",
        ] {
            assert_eq!(says(&k, read), "-", "{read:?}");
        }
        assert_eq!(says(&k, "Mega Man"), "=Mega Man");
        assert_eq!(says(&k, "Mega Man 6"), "=Mega Man 6");
        assert_eq!(says(&k, "Zelda"), "=Zelda");
        assert_eq!(says(&k, "Zelda Il"), "=Zelda II");
        // With a second game ending the same way, "Quest II" is nobody's.
        let mut two = Known::shipped();
        two.add("Dragon Quest II", Vec::new(), None, false);
        assert_eq!(says(&two, "Quest II"), "several");
        assert_eq!(says(&two, "Gargoyle s Quest II"), "=Gargoyle's Quest II");
        assert_eq!(says(&two, "Dragon Quest Il"), "=Dragon Quest II");
    }

    /// How often the dictionary would misplace a game it has not met: each
    /// shipped name taken out and read clean against the rest. A family's
    /// member without its number lands on a sibling, as it should; beyond
    /// those, exactly these. A new threshold has to answer to this list.
    #[test]
    fn a_name_taken_out_of_the_dictionary_is_seldom_placed_on_another() {
        let k = Known::shipped();
        let mut wrong: Vec<String> = Vec::new();
        for i in 0..k.len() {
            let mut rest = k.clone();
            let g = rest.games.remove(i);
            if let Snap::Whole(j) | Snap::Piece(j) = rest.snap(&g.name) {
                if rest.game(j).stem != g.stem {
                    wrong.push(format!("{} -> {}", g.name, rest.game(j).name));
                }
            }
        }
        assert_eq!(wrong, vec!["Batman -> Batman: ROTJ".to_string()],);
    }

    /// The pane's memory places what the dictionary alone would not, and
    /// only as the game it was last named.
    #[test]
    fn a_weak_fragment_is_still_the_game_the_pane_was_named() {
        let k = Known::shipped();
        let celeste = k.named("Celeste Mario's Zap n Dash").unwrap();
        let fester = k.named("Fester's Quest").unwrap();
        let icarus = k.named("Kid Icarus").unwrap();
        for read in [
            "te Mano s Za if Dashl",
            "sto Mano s Za if Dashl",
            "sto Maro s Za if",
            "asta Mano s Za if Dashl",
            "to Za fu Dashl",
            "te Za fu Dashl",
            "to Za if Dashl",
            "to Zap Dashl",
            "Za Dashl",
            "Mano s Za",
            "le Mano s Za Washi",
            "lo Mano s Zap Dasnl",
            "to Mano s fa elu Dashl",
            "la Manio s 7a Dashl",
            "tte Mario s Za Belu Dash",
        ] {
            assert!(k.still(read, celeste), "{read:?}");
            assert!(!k.still(read, fester), "{read:?}");
            assert!(!k.still(read, icarus), "{read:?}");
        }
        // Past even that: nobody's.
        for read in [
            "ea Mano s 7a Washi",
            "Mano s 7a ashi",
            "a Mano s a",
            "anos Za",
        ] {
            assert!(!k.still(read, celeste), "{read:?}");
        }
        assert!(!k.still("Ket boarus", icarus));
        for read in ["Quast", "Fastur 5s Quust", "ers Quest"] {
            assert!(k.still(read, fester), "{read:?}");
        }
        for read in ["Kad boarus", "Kod boarus", "Kus Icarus", "Icarus"] {
            assert!(k.still(read, icarus), "{read:?}");
            assert!(!k.still(read, fester), "{read:?}");
        }
        // A game nobody lists that shares a word with the one the pane was
        // named, read legibly: another game.
        let dw2 = k.named("Dragon Warrior II").unwrap();
        for read in ["Dragon Power", "Dragon Spirit", "Dragon Fighter"] {
            assert!(!k.still(read, dw2), "{read:?}");
        }
        assert!(k.still("ragon Warnor", dw2));
        for read in ["Quest for Glory", "King s Quest", "Dragon Quest"] {
            assert!(!k.still(read, fester), "{read:?}");
            assert!(!k.still(read, celeste), "{read:?}");
            assert!(!k.still(read, dw2), "{read:?}");
        }
        // Damage with a foreign word in it and no word of the name read
        // exactly is still damage.
        for read in [
            "to Mano's Za Onshl",
            "fanos Za if Dashl",
            "to Munro's Za Dashl",
            "te Mano's Solu Dashl",
        ] {
            assert!(k.still(read, celeste), "{read:?}");
        }
        for read in ["Tetris", "Dragon Warrior II", "Uninvited", "Bubble Bobble"] {
            assert!(!k.still(read, celeste), "{read:?}");
            assert!(!k.still(read, fester), "{read:?}");
            assert!(!k.still(read, icarus), "{read:?}");
        }
    }

    /// A category line read as the title is the game's line, not a game.
    #[test]
    fn a_category_line_read_as_the_title_is_recognised() {
        let k = Known::shipped();
        let rc = k.named("R.C. Pro-Am").unwrap();
        for read in [
            "One 000 274 Tracks",
            "Ary s Ore Loop 74 Tracks",
            "One Loop (24 Tracks)",
            "(24 Tracks)",
            "Loop (24 Tracks)",
        ] {
            assert!(k.is_category_line_of(read, rc), "{read:?}");
            assert_eq!(k.category_line(read), Some(rc), "{read:?}");
        }
        let celeste = k.named("Celeste Mario's Zap n Dash").unwrap();
        assert_eq!(k.category_line("itchless (Deluxe)"), Some(celeste));
        for read in ["Track and Field", "R.C. Pro-Am", "One Piece", "Kid Icarus"] {
            assert_eq!(k.category_line(read), None, "{read:?}");
        }
    }

    /// A line is one of the game's own categories when it is a clipped or
    /// damaged read of it, and never when it says more.
    #[test]
    fn a_line_is_snapped_to_the_games_own_category() {
        let k = Known::shipped();
        let cat = |game: &str, line: &str| {
            k.category_of(k.named(game).unwrap(), line)
                .map(str::to_string)
        };
        let rc = Some("Any% One Loop 24 Tracks".to_string());
        assert_eq!(cat("R.C. Pro-Am", "One Loop 24 Tracks"), rc);
        assert_eq!(cat("R.C. Pro-Am", "ny% One Loop 24 Tracks"), rc);
        let fq = Some("NTSC Glitchless".to_string());
        for line in [
            "NTSC Gittchiess",
            "NISC Gliitchlass",
            "NTSC Glitchlass",
            "NTSC Gitchiess",
        ] {
            assert_eq!(cat("Fester's Quest", line), fq, "{line:?}");
        }
        let gd = Some("Glitchless Deluxe".to_string());
        for line in ["Deluxe", "slitchless Deluxe", "Glitchless"] {
            assert_eq!(cat("Celeste Mario's Zap n Dash", line), gd, "{line:?}");
        }
        assert_eq!(cat("Kid Icarus", "Any% Warpless"), None);
        assert_eq!(cat("Kid Icarus", "100%"), None);
        assert_eq!(cat("Tetris", "Any%"), None);
    }

    /// A database name gets in on evidence, and never as a damaged reading
    /// of a name already in.
    #[test]
    fn a_database_name_is_known_only_when_evidenced_and_new() {
        let mut k = shipped();
        let ev = |name: &str, runs, sessions, finished| Evidence {
            name: name.into(),
            runs,
            sessions,
            finished,
        };
        let n = k.admit(vec![
            // Evidenced, new: in.
            ev("Bubble Bobble", 12, 3, 4),
            // Its damaged spelling, evidenced as well: a reading of it.
            ev("ubble Bobble", 5, 2, 1),
            // One evening, however many runs: its whole only.
            ev("Gradius", 40, 1, 6),
            // No finish; too few; a name whose one long word is a known
            // game's.
            ev("Life Force", 11, 2, 0),
            ev("Gun Nac", 2, 2, 2),
            ev("Dr. Mario", 5, 2, 2),
            // A category line of a known game, finished under.
            ev("Ary s Ore Loop 74 Tracks", 1, 1, 1),
            // The rows the database really held: readings of known games,
            // and the board.
            ev("Quest II", 4, 2, 4),
            ev("Fester s Quest", 5, 3, 3),
            ev("Kid Icarus", 45, 7, 13),
            ev("Arcathlon", 605, 11, 565),
            ev("thion 2", 27, 2, 19),
        ]);
        assert_eq!(n, 2);
        assert!(k.named("Bubble Bobble").is_some());
        assert_eq!(says(&k, "ubble Bobble"), "=Bubble Bobble");
        assert_eq!(says(&k, "Bubble Bob"), "=Bubble Bobble");
        // Whole, and no piece: nothing clipped is placed on these.
        assert_eq!(says(&k, "Gradius"), "=Gradius");
        assert_eq!(says(&k, "Gradlus"), "=Gradius");
        assert_eq!(says(&k, "Gradi"), "-");
        let gradius = k.named("Gradius").unwrap();
        assert!(!k.still("radius", gradius) && !k.nearly("Gradiusss", gradius));
        for gone in [
            "Life Force",
            "Gun Nac",
            "Dr. Mario",
            "Quest II",
            "thion 2",
            "Ary s Ore Loop 74 Tracks",
        ] {
            assert!(k.named(gone).is_none(), "{gone}");
        }
    }

    /// Damage too heavy for the dictionary to place is not thereby a new
    /// name: with a finish over two broadcasts each of these would have
    /// been admitted, and read WHOLE ever after, ahead of the pane's memory
    /// of the game it is.
    #[test]
    fn a_heavily_damaged_name_is_not_admitted_however_evidenced() {
        let mut k = shipped();
        let before = k.len();
        let damaged = [
            "te Mano s Za if Dashl",
            "sto Mano s Za if Dashl",
            "sta Mano s Za Nu Dashl",
            "le Mano s Za Washi",
            "to Za fu Dashl",
            "Za Dashl",
            "Fastur 5s Quust",
            "Kod boarus",
            "Kus Icarus",
        ];
        let unplaced: Vec<&str> = damaged
            .into_iter()
            .filter(|name| says(&k, name) == "-")
            .collect();
        assert!(unplaced.len() >= 6, "{unplaced:?}");
        let n = k.admit(
            unplaced
                .iter()
                .map(|name| Evidence {
                    name: name.to_string(),
                    runs: 24,
                    sessions: 2,
                    finished: 1,
                })
                .collect(),
        );
        assert_eq!((n, k.len()), (0, before));
        for name in unplaced {
            assert_eq!(says(&k, name), "-", "{name:?}");
        }
        // And a game nobody lists that resembles none gets in.
        let ev = |name: &str| Evidence {
            name: name.into(),
            runs: 24,
            sessions: 2,
            finished: 1,
        };
        assert_eq!(k.admit(vec![ev("Bubble Bobble"), ev("Gradius")]), 2);
    }

    /// What the rule costs: each shipped name taken out and offered back
    /// as a database name. Beyond those the dictionary itself places on a
    /// sibling, 43 of the 116 are refused for resembling a name they are
    /// not ("Battletoads" is within half its letters of a piece of Little
    /// Samson). So nearly four new games in ten stay unknown, spelled as
    /// read each broadcast, which is what every database name was before:
    /// the price of no damaged spelling ever getting in.
    #[test]
    fn a_new_game_is_refused_when_it_resembles_a_known_one() {
        let k = Known::shipped();
        let mut refused: Vec<String> = Vec::new();
        for i in 0..k.len() {
            let mut rest = k.clone();
            let g = rest.games.remove(i);
            if rest.snap(&g.name) == Snap::Unknown {
                if let Some(j) = rest.resembles(&g.name) {
                    refused.push(format!("{} ~ {}", g.name, rest.game(j).name));
                }
            }
        }
        assert_eq!(refused.len(), 43, "{refused:#?}");
    }

    /// Scratch: what a database's names come to. Feed it, tab-separated,
    /// `SELECT game, COUNT(*), COUNT(DISTINCT session_id),
    /// COALESCE(SUM(outcome = 'finished'), 0) FROM runs GROUP BY game` as
    /// NG_EVIDENCE=<file>, and run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn lists_what_a_database_would_admit() {
        let Ok(path) = std::env::var("NG_EVIDENCE") else {
            return;
        };
        let names: Vec<Evidence> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                Some(Evidence {
                    name: f.first()?.to_string(),
                    runs: f.get(1)?.parse().ok()?,
                    sessions: f.get(2)?.parse().ok()?,
                    finished: f.get(3)?.parse().ok()?,
                })
            })
            .collect();
        let mut k = shipped();
        let before = k.len();
        println!("admitted {}", k.admit(names.clone()));
        for g in &k.games[before..] {
            println!("  in   {}", g.name);
        }
        for e in &names {
            if e.finished < 1 || k.named(&e.name).is_some() {
                continue;
            }
            let why = match (k.snap(&e.name), k.resembles(&e.name)) {
                (Snap::Unknown, Some(i)) => format!("resembles {}", k.game(i).name),
                (Snap::Unknown, None) => "evidence".to_string(),
                (Snap::Several(_), _) => "several".to_string(),
                (Snap::Whole(i) | Snap::Piece(i), _) => format!("is {}", k.game(i).name),
            };
            println!(
                "  out  {:28} {:4} runs {:2} sessions {:3} finished: {why}",
                e.name, e.runs, e.sessions, e.finished
            );
        }
    }
}
