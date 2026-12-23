# How detection works

How the bot turns video into runs, and why each step is shaped the way it
is. The README is the overview; this is the reasoning behind it.


Frames at `stream.fps` (1 by default; the live config runs 2) → the union
crop, decoded in colour, the timer taken from its brightest channel (the
attempt counter and the Sum of Best off luma: the brightest channel is for
a timer LiveSplit colours by pace, and the counter is small grey text that
read on six of thirteen attempts off it at 480p) → the
glyph reader when `[timer] reader = "glyph"` (see *Reading the timer with
templates*), and for the frames it declines, or always with
`reader = "tesseract"`, 4x upscale + threshold → tesseract with a
`0123456789:.` whitelist, re-read at each `retry_thresholds` cutoff when
that did not parse → parsed to ms → state machine:

- **IDLE → RUNNING**: timer leaves ~0:00 and advances consistently for 3
  readings (also fires when joining mid-run; start time is back-dated by the
  timer value).
- **RUNNING → FINISHED**: legible but frozen value for 5 consecutive
  readings and for `finish_hold_ms` (four seconds) after them. A timer that
  goes to zero inside that watch was abandoned where it stopped (a reset at
  the frozen value, not a finish: a real finish stands nine seconds or more
  before he resets it), and so was one that gives way to any reading under
  ten seconds: the reset screen stands at the offset the splits start at
  ("-2.34" for Monster Party, read without its sign), not at zero. One
  that comes back where the clock puts it was
  a video that hung, the same run going on. Otherwise
  the frozen value is the final time. The stall counts too when the timer
  stands up to two seconds UNDER the last reading accepted: that reading
  was a misread of its last digits ("17:37.91" one frame before a stop at
  17:37.69), and until this the stopped value was a misread for as long
  as it stood and his best went down as a reset. A value frozen below
  `min_final_ms` (11:00 in the live config: nobody finishes NG Any% faster)
  is logged as a reset with reason `tooshort`, so a stream stall or a pause
  mid-run never becomes a PB.
- **RUNNING → RESET**: timer back at ~zero for 2 readings (under
  `reset_epsilon_ms`, or LiveSplit's pre-start `-5.00`, read as a bare
  `5.00`, frozen while the run was well past it); OCR dead for
  `illegible_reset_count` frames while frames still arrive (`disappeared` =
  DNF; the default 180 is three minutes at 1 fps, 90 s at the live config's
  2 fps); or a sustained desync: 3 rejected readings that agree with *each
  other* mean the tracker's baseline is wrong, not the OCR. A value under
  `desync_restart_max_ms` (90 s) or under half the run's last good time is
  a missed reset-and-restart (close the old run, start a new one from the
  reading) — unless the timer could not have got there: a restart since the
  last good reading cannot show more than the time passed since it (plus
  the start offset and `advance_slack_ms`), and a chain that does is the
  running timer with its leading digit outside the crop, refused for up to
  three minutes (not, though, in the first three minutes of a run first
  seen at ten or more — a bot restarted, a stream back or a clock resynced
  mid-run — which may itself be standing on a digit too many; and after
  them only a chain short of the clock by whole tens of minutes, since such
  a run is as a rule an event's total on a pane with other timers a crop
  can come to show) (2026-11-30: "0:16.6" for
  10:16.6 seven seconds after the last good reading cut a 12:14.8 finish
  into a reset at 10:16 and a phantom run); anything else is the stream's clock slipping (CDN rewind,
  dropout) and the same run continues re-anchored (`stream clock slipped`
  in the log).

Every count above is in frames: the `[detection]` defaults in
`config.example.toml` assume `stream.fps = 1`, so at 2 fps each is met in
half the wall time.

Misreads are rejected against the *wall clock*: a reading is accepted only if
it advanced by roughly the elapsed time since the last good reading (±5s), so
stream drops and ad breaks self-heal instead of poisoning the state. Three
kinds of OCR noise are recognised before they can count as evidence of a
desync: a reading one confusable glyph away from the expected value (a red
`7:22` reading `1:22` for frames on end; only once both are past a minute,
since a `6:03`/`0:03` pair is far likelier a fast restart); a reading that is
the expected value with its leading digits lost (`1:56.71` read as `6.71` or
`56.71`), set aside for at most two frames and only when no reading under six
seconds, the countdown or zero a real restart passes through, was seen in
the last 15 s; and a reading rescued at one of the `[timer]
retry_thresholds` fallbacks, which is trusted only within `max_jump_ms`
(±5 s) of the running clock. A fourth, found on 2026-09-10: a reading that is
the expected value with a digit *gained* in front (`0:38` shown as `10:38`,
`1:04` as `11:04`). LiveSplit itself displayed value+10:00 in twenty-second
bursts on his Monster Party board — the crops show it in the timer's own
font, right-aligned, one glyph wider — and three such readings agree with
each other ten minutes ahead of the clock, which is exactly what the desync
branch takes for a stream slip. It re-anchored onto the phantom, every true
reading afterwards looked like a restart, and the day produced two resets
carrying an eleven-minute "how far he got" and a 32:36 finish for a 22:37
run. A gained digit is now skipped like a lost one, for up to three minutes
without an accepted reading; past that a value the clock really did jump to
wins. Downstream of all of this, `app.rs` refuses to write any run whose
recorded time exceeds its own wall-clock lifetime by more than 30 s: a
run's start is back-dated by the timer, so for a healthy run those are the
same number, and the largest honest overshoot across 3541 runs is 2.3 s.

**Layouts and drift.** Streamers switch OBS scenes and nudge the LiveSplit
window. Every `[[layouts]]` entry is a set of rectangles for one scene; the
bot probes each layout's timer at its configured position on every probe
frame and, taking turns, at a grid of pixel offsets up to
`layout_search.drift_px` (one offset per layout per frame, two for the layout
last locked). A position that parses consistently — frozen, or advancing
with the clock — on five looks becomes the lock (ten when it belongs to a
different layout than the last lock, so overlapping rectangles cannot steal a
scene). A position holding its streak on one unchanging value of ten
seconds or more waits while another layout reads like a timer, changing or
at rest (0.00, or his start offset, read as 5.00): the
marathon layout's crop lies over the "Sum of Best Segments" row of the
Ninja Gaiden pane, and that printed 11:31.5 once took the lock ahead of the
timer at rest beside it. Alone on screen a frozen value still locks. Digits
touching the crop edge disqualify a position however well
they parse, and with the glyph reader a probe position with nothing
glyph-shaped in it is not sent to tesseract at all (see *Reading the timer
with templates*). On an unchanged frame the probe is skipped, at most three
frames in a row and never during a run. A locked position that goes
unreadable for `dark_frames_search` frames, parses under 40% of 60 read
frames, or reads clipped ten times in a row starts the probe again (a
read clipped at the left edge alone and within a second of the run's
smoothed clock is not counted
once the position has read 60 frames in a row clear of the edge since it
was locked or last re-anchored and since the run's clock was last seeded,
by a start or a resync: a glyph touching the edge lost nothing if the
value is the one expected, and on 2026-11-30 ten such reads at 10:00 let
go of a lock that was reading every frame right; at the right edge it is
the fraction that goes, and "12:14" agrees with a clock at 12:14.8), so a
scene switch or a few-pixel nudge is picked up and logged (`layout switched
…` / `re-anchored: LiveSplit moved +18,+12 px`) rather than silently losing
runs. The union of every rectangle (plus the drift margin) is the only crop
ffmpeg decodes, so extra layouts cost OCR calls only while probing. The
digits' extent is measured as the band of rows holding the most ink, so a
separator line or the row of text under the timer cannot make them look
clipped. A re-anchor needs eight seconds of agreeing measurements (8 ×
`stream.fps` frames, each within 2 px of the last) spanning at least three
different final digits, since digits differ in width and the hundredths
digit repeats for many frames; a shift under 4 px is ignored, and a shift
that would push the crop beyond `drift_px` is logged once and left alone.
The splits/counter rectangles measured at the lock move only by how far the
digits actually moved, not by the correction to the crop itself.

The lock itself — which layout holds it, by what right, and what lets it go —
is one value with explicit transitions, `lock::LockState` (`src/lock.rs`,
tested on its own): *Probing*, *Timer* (judged dark, poor or clipped),
*Board* (never judged by the timer, let go when no marathon is in force
five minutes after the grant). It replaced eleven variables in the frame
loop whose interactions were every defect of the race board's first live
day; the loop asks it what may run and tells it what was read.

**A board can grant the lock instead of the timer.** On a marathon board the
rows are what is tracked, and on the race board the timer's digits sit where
no crop holds them without cutting a digit or taking the logo beside them in —
both of which the probe rightly refuses. So while unlocked, and only where the
configuration tracks some board by its rows (`[[games]] mode = "board"`), one
layout at a time is read as a pane every ten seconds; a pane of three rows
or more (`layout_search.board_probe_min_rows`; the marathon replay asks one,
see [marathons](marathons.md)) that
`marathon::classify` calls a board-mode board twice running grants that
layout the lock through the same path a timer does (`layout locked … locking
on the board, not the timer`). A board-granted lock is exempt from the
dark/poor-quality unlocks above, feeds the run state machine no readings, and
is let go when no marathon is in force five minutes after the grant. See
[marathons](marathons.md#the-race-board-big-20).

On a frame in front of you, `ngtwitchtimer pane` shows what the pane pass and
the board probe would make of it: per layout and threshold, the rectangle read,
the rows and names, the title, the verdict. It is the loop that found every
live-only defect of the race board's first day, as a subcommand.

**The hundredths font.** LiveSplit draws the fraction of the main timer in a
smaller font, and at stream resolution its decimal point is a couple of
pixels that thresholding erases: `4.76` reads as `476`, `3:06.12` as
`3:06 12`. Every attempt starts in that sub-ten-second range, so the timer's
text — and only the timer's — is parsed leniently (`parse_timer_text`),
which is what makes a reset a few seconds after starting visible at all.
Split rows and reference times stay strict.

**Pane geometry.** A resized LiveSplit window changes the row pitch, which
no shift of the configured rectangles can follow, so at every lock the bot
measures the pane itself: one sparse-text OCR pass over the decoded crop
finds the time-shaped words above the timer, groups them into rows, takes
the median pitch and the right-aligned cumulative column, and derives the
splits rectangle (and the attempt counter above it) from that. The
configured `splits`/`attempts_counter` rectangles are the fallback when
fewer than two rows can be read (`pane geometry: 6/6 split rows read, pitch
45px; …` in the log). A column is only believed when it looks like a
cumulative column: its times share one format and never decrease down the
pane, otherwise a clipped pane's segment column would stand in for it. The
measurement is not final: the same pass runs again every 60 s while locked
(every 10 s while the counter has not been found), and a geometry that two
consecutive passes agree on replaces the one in force (`pane geometry
re-measured: …`). One morning the bot locked on the stream's opening scene,
where the pane is drawn larger and cropped, and the geometry from that
frame lost a whole day's run numbers and splits; now it holds for ten
seconds. Layouts whose timer rectangles overlap are told apart by their panes: each
is placed where its own probe candidate read the timer (a layout with no
reading of its own is shifted to the winner's timer) — a layout more than
40 px from where its crops were drawn, on either axis, does not compete,
since a crop shifted that far is reading another layout's timer (the
practice layout's, 47 px up, sat on Ninja Gaiden's and took every lock
for the two seconds it took to go dark) — and the one whose
pane NAMES the board — the tracked game's header, or a game the rosters
know — wins before the one whose splits column reads the most rows, and
among those that name it with the same rows, the tightest pane rectangle
wins: crops drawn for this pane enclose it closely, and a wider board's
crops that happen to cover it take in what lies beside it. The Ninja
Gaiden layout's splits crop happened to read six rows of a Moon Crystal
practice board and held it for three hours; its header crop never saw the
name, and every run on that board was one nothing named, dropped at
close. The race board's crops cover the Moon Crystal pane and name it at
the lock, then read its title as "ystal" on every later pass with the
sprites beside the pane in the rectangle; the tall layout's pane is 20%
smaller and reads the name. Not under a lock the board granted: the board probe chose that
layout by the rows its pane reads.

**The pane's own words.** A pane pass reads the layout's crops' bounding
box with a small margin, plus a line of headroom above the highest crop:
the header sits there, and a measurement that placed the rows one line
low (2026-10-21, after a re-anchor) pulled the top edge down over the
title for an hour — rows and counter still read, the category line read as
the title, nothing named the pane, and five finishes went unrecorded.
That headroom has a cost on a scene that draws something there. Since
Arcathlon 2 (2026-12-14) he runs Ninja Gaiden inside the marathon's
scene, which stands a row of sprites on the pane's top edge and one more
against its right edge beside the counter: the page analysis bent over
them, the header came back as nothing, as "al en", as "Rg ae" with
"Any% ey" under it, the gate held the header against the board, and on
three days all but one run went unrecorded. So when a pass has placed the
counter and the header is in doubt (a word read above where the header
starts or beside the counter, or a header short of its two lines) the
header is read once more off its own strip (`header_strip`): from one
line above the counter down to the first row, and from the counter's
right edge 520 px leftward, since LiveSplit's title component is the
game over the category with the counter right-aligned on the second
line. A title read off the strip replaces the pass's. On the replay of
2026-12-15 that took the day from one run of six to all six with no
header misread. A pane with nothing around it costs no second pass. A
second, unrestricted sparse-text pass over the
same crop reads the letters: at every lock (with `[splits]` enabled) and
again every 60 s while locked, the bot reads the title row above the splits
(game and category, logged as `layout title: …` and recorded as a session
event) and every labelled reference time under the timer: Sum of Best, the
season best the streamer labels with a bare year (`2026: 11:35.1`), the
lifetime `PB:`, the `WR`. With `game.require_title_match = true` (off by
default) two consecutive reads naming a different game suspend recording and
one matching read resumes it, which is what a marathon broadcast needs, and
why a single garbled title cannot switch recording off for the rest of the
day. A reference value is written to `settings` (`ls_sob_ms`,
`ls_season_best_ms`, `ls_pb_ms`, `ls_wr_ms`) once seen twice, three times to
replace an established one, and only if it is plausible against
`detection.min_final_ms` and respects the order WR ≤ lifetime PB ≤ season
best, with a Sum of Best no slower than the season best (or PB) and no faster
than half of it. The season best then outranks `game.baseline_best` as the
record to beat (`<record_label> to beat is now … (from the layout)` in the
log; the site reads the same setting), and stored values are reloaded at
startup so a restart does not re-announce them. Only what the configured
rectangles span is decoded, so the `lifetime_sob` rectangle has to cover
those rows; when the pass cannot label any of them, that rectangle is still
read on its own as the Sum of Best.

**Board reader (shadow mode).** The same two passes also read the pane as a
board (`src/board.rs`): the title lines, the attempt counter and every
split row above the timer with its name and its time cells. The title is
positional — LiveSplit draws the game on the header's first line and the
category on its second, so of the header lines with enough letters to be a
name the lowest two are (game, category), and a candidate with a
category-reading line directly under it is the game whatever sits above.
Until 2026-09-16 the densest line was the title, yielding to the line above
only when it read as a category by its words: Mini Putt's "Traditional" did
not, the pane answered with its category, and the game one line up went
unread. The counter is any bare integer above the rows, the lowest; "three
digits or more" threw away every Big 20 splits file's — whatever game
the rows belong to, six acts of one game or the ten games of a marathon
with `???` for the ones not drawn yet and `-` where a time is missing. With
`game.follow_title = "log"` the bot says, at each pane pass, which game it
would file the board under and what rows it saw: a `layout snapshot: "Ninja
Gaiden (NES)" -> would track Some(("Ninja Gaiden (NES)", "Any%")); 6 rows:
Act 1, …` line in the log and a session event of kind `layout` whose detail
is `{"key":[game,category],"rows":n,"names":[…]}`, once per distinct board:
a board is its key and the names legible on it (case and punctuation
ignored; the `???` rows of a marathon board read differently every minute
and do not count), so the once-a-minute re-reads of one pane record one
event and a game drawn onto the board records another. The key is the
configured `game.name` when
the title fuzzy-matches it (a title the crop cut short, `Nin Gaid`, still
does), else the `[[games]]` entry one of whose `match` strings a word of the
title reads as, letter damage allowed (`name = "Arcathlon"`, `match =
["arcath", "randomized"]`, optional `category` — list every word that names
the event, since one of them can fall under the confidence gate), else the
title itself with the subtitle as category.
In shadow mode nothing acts on it: runs, splits and counters are recorded as
before. That is `"log"` alone: under `"track"` and `"any"` the same reading
names the game a convicted board's runs are filed under (*Recording the
other game* and *Recording any titled game*, below), and those modes write
no snapshot lines. The page's copy of the report drops the `title` events
(`build-site.sh`) and keeps these. `debug.board_log` writes the board itself,
one JSON line per pane pass, which is what explains after the fact what the
reader saw on a board that went unreadable for a while.

**Whose board is this? (`src/identity.rs`).** Recording the wrong game is
the one defect the data cannot recover from: a Die Hard attempt written as
a Ninja Gaiden death is indistinguishable, afterwards, from a Ninja Gaiden
death. It has happened — twelve fabricated runs from a Die Hard practice
block and one 45:41 "finish" — so every pane pass now goes through a gate
that asks whether this board is the tracked game's at all.

Four signals, read off the same pane pass, each of which can speak for the
game, against it, or not at all:

- **Header** — the title row against `game.name`, fuzzily.
- **Category** — the line under it against `game.category`. This is the one
  that carries a fresh replay: a per-VOD database has no attempt history to
  compare a counter against, and a 480p board often has no legible row
  names, which on the Big 20 stream left the header alone against the whole
  rule.
- **Counter** — the attempt number against the highest this game has
  reached. His Ninja Gaiden counter is past 94,000; another game's board
  starts again at 1. When the pane pass cannot see the counter — a one-row
  pane — the run loop's own read of it from the last two minutes stands in
  (`with_counter`); a header reading "Traditional" alone left the gate
  undecided on Mini Putt, and "6 against 94,000" is the second signal.
- **Rows** — the split row names against the configured acts.
- **NamedAnother** — not a fifth reading but a consequence of the first:
  the header does not merely fail to match, it matches a game on a list
  this build ships (the Arcathlon rosters and the Big 20 roster, folded by
  `roster.rs`'s own matcher, which is far better at damaged names than a
  string compare). The race he is practising for is tried first, with the
  wide inside-a-roster net — it holds one Mega Man and one Ghostbusters, so
  a header that lost its numeral ("Mega Man", "New Ghostbusters") still lands
  on the right one — and the Arcathlon pool after, with the sequel kept
  strict (`roster::canonical_foreign`). The matcher's answer for a header
  has to resemble the game it names — a shared word of four letters or
  more, a stem inside the name's, or within a third of the longer in edits —
  because the row matcher's forgiveness is sized for a board of ten known
  names, each checked by its own time: "a Mini", the top of a Mini Putt
  header read mid-switch, was Mega Man 6 by it and a run was filed under
  that name (2026-10-21). Recognising the other game is *corroboration*, which is
  why a header alone can convict when it names something and cannot when
  it does not.

**Two disagreeing signals convict, and two consecutive convicting passes
suspend.** One garbled read must not stop a six-hour broadcast, and his own
header misreads often enough that a single-signal rule would fire on real
Ninja Gaiden footage. **Silence never moves the verdict**: a pane that says
nothing legible leaves the last decision standing, so an ad break or a dark
scene neither suspends nor resumes. Suspension is reversible — one pass
that speaks for the tracked game brings recording straight back.

While suspended, the timer still reads and the board is still re-read; what
stops is everything that would be *written as this game*: runs, splits, the
attempt counter, and the reference rows (its PB, Sum of Best and season
best are stored as global settings and published as this game's records, so
another board's rows must never reach them — including through the
configured `lifetime_sob` fallback, which fires precisely when a pane's
rows cannot be labelled, which is exactly what a foreign board looks like).

`scripts/identity-report.sh` prints, per broadcast, every reading shape and
what the gate made of it, and the session-close line carries the tally
(`identity 0 clear, 7 convicting, 0 undecided, 0 silent`). The shape worth
reading is `undecided` — something disagreed but not enough to act on. It
is what a board with a generic category and no legible rows or counter
looks like, and it is also what his own board looks like when the header
misreads; those two want opposite outcomes, so a rule change has to be
argued from there.

**Recording the other game (`game.follow_title = "track"`).** Suspension is
the safe answer and it is also a lossy one: he spends whole broadcasts on
the twenty games of a Big 20 race, and none of it is recorded. `"track"` is
`"log"` plus one thing — a board the gate has convicted **and whose header
names a game on a shipped roster** has its runs recorded, under that game
and the category the roster that named it gives.

That category comes from the **event**, not the config: `assets/big20-roster.toml`
carries `category = "Big 20 #23"`, so the twenty games of the race he is
practising for are filed under the race. `game.other_category` (default
`"Other"`) is the fallback for a rostered game whose event names none — an
Arcathlon game he grinds on his own, which is not practice for the race and
should not share a pile with it. One config value could not tell those apart,
which is the whole reason it moved.

The narrowness is the safety argument. A suspension with no *name* — a
header nobody can place, a category that merely disagrees — still records
nothing, exactly as under `"log"`. So `track` widens capture only to boards
that can be identified, never to "something is wrong here", and a misread
of the tracked game's own header names no game and so cannot produce a
foreign run.

**Recording any titled game (`game.follow_title = "any"`).** `track` is only
as wide as the rosters, and the week after the Big 20 he ran Dragon Warrior
II and Crystalis, on no list: five broadcasts, nothing recorded. `any` is
`track` plus a vote (`identity::TitleVote`): a header the rosters cannot
place, read the same way on three passes, names its game, and the line
under it names the category. "The same way" is the roster's own fold, the
stem within a fifth of its length in edits and the sequel number equal, so
"Dragon Warrior Il", "Dragon Warnor II" and "Dragon Warrior II" are one game.
It is spelled as the longest reading read often enough (a third of the
most-read one), because the pane's damage to a header is to clip it:
at 480p "Crystalis" read "rystalis" on most passes. A reading joins a
cluster when it is within a fifth of its length of any spelling the cluster
has seen, since the clipped readings drift from the first. A reading the
dictionary of known games can place is a vote for that game under the
dictionary's spelling instead (next paragraph), so one game keeps one
history across days. An open run follows the
vote while it improves, as long as the better spelling is the same game by
the roster's fold. A voted name
counts as "names another game" at the gate, so the header convicts with it
where Dragon Warrior II's "Any%" category line alone never would.

The safety argument is the list of what the vote refuses, each a way a
misread would otherwise have become a game: a title that matches the
tracked game or is a fragment of it ("Nin Gaid"); one that names a
`[[games]]` alias (the race board, an Arcathlon); one the rosters name
(the roster's spelling and category win); one under five letters or
without a three-letter word, or with fewer than four distinct letters
("eae ee", read three times off a pane cut short); one with a word of four
letters equal or edit-close to a word of the tracked game's name ("Ninja
(NCO", "Gaiden (NEO)", "Ninja Gaigen (NTO": a 480p pane reads its own
game's header that way on a third of its passes, and three of a kind once
suspended recording of the tracked game by its own name); one that reads
as a category ("Traditional" over Mini Putt's one-row pane, anything with
a percent sign); and any header over fewer than two split rows. Clusters not seen for fifteen
minutes are forgotten, so an earlier game's name cannot be revived by a
stray misread of a later one, and the vote is cleared when the tracked
game returns.

**The dictionary of known games (`src/known.rs`).** From 2026-10-19 to
2026-11-25 the vote filed a dozen games under 88 names: "te Mano s Za if
Dashl" for Celeste Mario's Zap n Dash, "Foster s Quast", "Kus Icarus",
"Quest II", "RC ProAn". The snap it had compared a settled spelling with
every distinct name in the database within a fifth of its length — too
tight for a header that lost six letters, and fed by its own mistakes,
since a damaged name once stored was a known one. What is known now is
three lists, none of which damage can add to: the games of the shipped
rosters; the curated titles of `assets/games.toml` (games he plays that no
roster lists, each with the categories he runs — compiled in, so a new line
needs a rollout); and the database's names on evidence, three runs over
two broadcasts with one finished, and only when the name does not itself
read as something already known ("Quest II" had three finished runs over
two broadcasts) — asked nearly as loosely as the pane's memory below asks
(its distances; every long word an edit from one of the name's, where the
memory takes one), and of every name, since the damage the dictionary
cannot place is the damage
that would otherwise get in and then be read *whole* ("te Mano s Za if
Dashl" had 24 runs). That refuses nearly four new games in ten for
resembling a name they are not; a test pins the count
(`a_new_game_is_refused_when_it_resembles_a_known_one`). Those stay
unknown, spelled as read, and want a line in `games.toml`. A name with
the three runs and the finish but only one broadcast (a game he played
one evening) is admitted for its *whole* only, so the next day's "Bubble
Bobbie" is not a second game; nothing clipped or remembered is placed on
it. And no database name outranks what the rosters or the dictionary
named the pane minutes ago: a reading that fits both is the pane's game.
`NG_EVIDENCE=<tsv> cargo test --release lists_what_a_database_would_admit
-- --ignored --nocapture` says what a database's names come to and why.
The dictionary is rebuilt when a broadcast's session opens, and the log
says how many names it holds (`known games: N shipped, M more from the
database`).

A header is matched on its folded stem as a *piece* of a name — the pane
clips a header, mostly at the left — with a few edits:

- **Whole**: within a fifth of the longer in edits. The name with the
  reading's own sequel number first; a reading that lost its numeral fits
  the name that has one ("Gargoyle's Quest" is Gargoyle's Quest II until
  `games.toml` says he plays the first game too); it never gains one.
- **A piece**: five letters or more, within a quarter of its length of a
  run of the name's letters, and exact under eight letters ("Icarus",
  "Quest II", "Pro-Am"; one edit in five letters is the difference between
  "oa Kid" and Cowboy Kid). It must be the only name that near: with a
  second one within an edit of it ("Quest" ends Fester's Quest and
  Gargoyle's Quest II alike) the reading is nobody's by the dictionary.
- **By the pane's memory**: a reading two names fit, or one too damaged
  for the above, is the known game this pane was last named as — by the
  dictionary or by the rosters, within the vote's fifteen minutes — when
  it fits *that* game: one of the two, or ten letters within half their
  number of a piece of it, seven within two fifths, or a word of four
  letters or more one edit from one of its words ("to Za fu Dashl":
  "Dashl"). Unless the reading is legible and says something else: a word
  of five letters or more of the name read exactly, beside a word of four
  or more that is foreign to it (over half its letters from any run of
  the name's). "Dragon Power" is three edits in eleven from a piece of
  Dragon Warrior II, and "Power" is none of it. Without the exact word
  the reading is damage and a foreign word proves nothing ("to Mano's Za
  Onshl"); and a reading whose only long word is the name's ("Quest of
  Ki" after Fester's Quest) still passes. It
  counts at once, without three passes. Only a reading the dictionary
  placed, or all but placed (nine letters within a third), renews the
  memory, so a pane that moved on to a game nobody lists is not held by
  readings that merely resemble the old one. On a pane with no such
  memory a reading two names fit names nothing, however often it reads.

The thresholds were set against the names themselves: of the 116 shipped,
each taken out of the dictionary and read clean against the rest, one
(Batman, against Batman: ROTJ) is placed on another by the quarter rule;
11% are within a third of a piece of another name and 42% within a half,
which is why those distances are only ever asked of the one game the pane
was just named as. A test pins that list
(`a_name_taken_out_of_the_dictionary_is_seldom_placed_on_another`).

A known game needs none of the shape a title nobody knows must have:
"R.C. Pro-Am" has no word of four letters and was refused on hundreds of
clean passes while "RC ProAn" got through. A `[[games]]` board's name is
in the dictionary as something a reading is *refused* as: "thion 2" and
"athion" (Arcathlon #2, clipped) were 34 rows of games. And a header that
reads as a category of a known game ("One 000 274 Tracks" over R.C.
Pro-Am's "Any% One Loop (24 Tracks)") is that game on a pane named as it,
and no game anywhere else.

Categories go the same way. The line under a voted header is repaired
(`repair_percent`: "Any", "Anys", "Anye", "Any%o", "Any %" are "Any%" —
120 rows of those), snapped to the game's own category when
`games.toml` lists one it is a clipped or damaged read of ("Celuxe" for
"Glitchless Deluxe", "ny% One Loop 24 Tracks"), else to a spelling in use
that it is the whole of, a trailing scrap of three characters or fewer
dropped ("NTSC Giitchless is", "Any% c", "Any% 23" — the attempt counter
beside it, "Any% G7"; never a short word in capitals or a player count,
which is a qualifier: "Any% NMG", "Any% 2P"). After the race, a run of one of its games is filed the same
way (`TitleVote::file_category`), and a line nobody has met, read on fewer
than three passes, does not displace the line the pane has been reading:
Moon Crystal's "Any%" came back "Ary", "ott" and "2h" once each on the
pass a run closed on.
Since 2026-12-09 that holds when the line is the race's own goal too
(Uninvited's "Any%", Steel Legion's "Any% All Bosses"): the run is filed
under the goal's spelling, not under the race, whose category now ends
with the race day.

A game an Arcathlon lists goes both roads. The event gives its games no
category, so the roster matcher names Kid Icarus, Fester's Quest,
Gargoyle's Quest II and R.C. Pro-Am (Arcathlon #10) on any header it can
place — clean, clipped, most letter damage — and the vote stands aside for
those passes and names only what the matcher cannot ("Kus Icarus",
"Gargoyle s Quest"). Both file the game under the line his pane prints,
and so that the two are one answer:

- a pass the rosters name such a game on is counted into the vote's tally
  for that game, line and all (`TitleVote::saw_roster`), and the gate files
  the game under what the tally says the line is once it holds three passes
  (`tallied_category`), whichever road named it this pass. On 2026-11-05 a
  Gargoyle's Quest II header the matcher read clean stood over "Ary", "Ary
  is" and "Ary%" on two dozen passes; under a damaged header the same line
  was outvoted to "Any%", and under the clean one each was a category.
  Before the tally holds three passes it is the line as this pass read it,
  snapped as above;
- one of the game's own categories is never noise, on however few passes
  it read: a category read on under half a cluster's passes is otherwise
  dropped, and a damaged header whose "Any%" stopped reading went to
  `other_category`;
- what the rosters remember of a pane is of the game they named: the line
  under Fester's Quest's header is not Kid Icarus's when that header comes
  up with its own line unread (`line_of`), and a line nobody has met does
  not displace the remembered one on the pass it is read, clean header or
  not;
- a reading that is a piece of several known games is the one of them the
  pane was named minutes ago, before the matcher's answer: "Quest" is
  Fester's Quest to the matcher (the name with no numeral to lose) and was
  that on a pane named Gargoyle's Quest II (`TitleVote::remembered`). On a
  pane with no memory the matcher's answer stands.

Four of #10's ten are the race's too (Mini Putt, Monster Party, Moon
Crystal, Uninvited) and keep the race's rules. The gate-level tests are
`app::known_games_tests`.

What it does not do: a session that never reads a known game's header
well enough for the dictionary or the rosters has no memory to place the
heavy damage against, and those readings are still voted as titles nobody
knows. Replayed over the board log of 2026-10-27 (five hours of Celeste
Mario's Zap n Dash at 480p, four clean reads of its header), the vote
names a game on 829 passes: 785 are Celeste Mario's Zap n Dash and 44 are
still one of 14 misread names, where without the dictionary its 752 passes
were 37 names under 71 name-and-category pairs. Over all 39 board logs of
2026-10-12 to 2026-11-30 it is 59 names where there were 242, on 9168
passes where there were 6089 (R.C. Pro-Am alone is 2564 that named
nothing). To see what a change does, replay the vote over a board log,
which takes a second and needs no video:

    NG_BOARDS=self-audit/boards-2912288246.jsonl NG_BOARDS_READS=1 \
      cargo test --release replays_the_title_vote -- --ignored --nocapture

Continuity with the rosters: a pane the rosters named within the vote's
memory and now read as a damaged form of that name — a word of five letters
of it as read — is still that pane (`TitleVote::continuity`). On 2026-10-19
a 480p pane read Kid Klown in Night Mayor World's header whole on one pass
in ten and as "Mayor vvorid", "AWN IN Mayor vvorid", "NIQNt Mayor vvorid"
the rest of the time; the matcher could not place those and the vote
minted five games out of them. Continuity, not a dictionary: "Dragon
Warrior II" on a pane that never read as Double Dragon II shares a word
with it and names nothing here.

And one rule that is not about naming: a run that closes while the header
has read as another game on two passes running — not a fragment of the
tracked game's, and not a damaged read of its name by the same test the
vote uses, which at 480p once dropped eight of thirteen Ninja Gaiden
attempts, every one under thirty seconds, as fabrications; and not a
category line standing where the title should be ("Any% Boy", the
tracked game's own second line with the first lost, which twice in ten
minutes on 2026-12-15 was enough to drop an 11:43.9 finish while the
gate was clear) — and nothing
has named it yet, is dropped
(`close_would_fabricate`). Dragon Warrior II's "Any%" line matches the
tracked game's, so the gate stayed undecided, and a run closing then was
filed as Ninja Gaiden: a run of a game nobody has named is not invented.

Two levers over the vote. A header that reads as a clipped form of the
name the vote has settled on is filed under the settled name even where
the rosters would name another game from the fragment: "Dragon Il" is
"dragon" within "doubledragon" to the matcher, and a Dragon Warrior II run
was filed as Double Dragon II until the settled vote outranked it. A
header that reads as a roster game whole still wins, since that is a
switch to it. And a runs-mode `[[games]]` entry pins a spelling the pane
never reads whole: tesseract read "Crystalis" as "rystalis" and "Cc
stalis" at 480p and never once correctly on some days, and
`name = "Crystalis", match = ["stalis"]` files every reading under the one
name, with the entry's category or the line read under the header.

And the run itself follows a later naming (`run_follows_naming`): a
better spelling of its own game within the vote's join distance, or a
vote-named game over a roster-named one when the two share a word of four
letters and their numerals agree. The whole Dragon Warrior II day once
replayed as one 7:29:56 run of Double Dragon II: the pane's split rows
did not read for the first half hour, the vote could not settle, and the
roster's reading of "Dragon Il" at the start of the run stood. A run
named for a spelling nobody knows likewise takes a known game named later
when the spelling is a damaged read of it by the terms the pane's memory
uses: a pane first read at its worst has had a name minted for it before
the dictionary has seen the header well three times.

Three details it must get right, each of which was a bug first:

- **The target is resolved when the run CLOSES, not when it starts.**
  `Event::Started` fires about 1.5 s in and the header is re-read once a
  minute, so a target chosen at the start belongs to whatever was on screen
  up to a minute earlier — which on a twenty-game day files an attempt of
  the next game under the last one. Closing late can lose a run to a late
  switch; it cannot misfile one. A pass that convicts
  without naming — one reading in five on a damaged header, `convicting:
  header, category against [uble the revenge]` — drops the *pane's* target,
  and a run closing on such a pass has no current target to take. It was
  going to be filed as the tracked game: a run begins as `Shared.game` and
  the target is only applied at the close. It never was, because the next
  pass usually re-named the board inside the 90 s illegible window —
  "usually" is not a rule, and this was found by reading the code rather
  than by a wrong row. So the run *carries* its target (`CurrentRun::foreign`),
  fixed by the first pass that names a board while the run is open, and a
  close files under that. Not the pane's *current* target: a run still open
  when the board changes was on the earlier board, and the later name is
  the game he switched to. A run open while the gate convicts a board that
  nothing names is orphaned and dropped at its close (`close_would_fabricate`),
  so a name that turns up afterwards cannot adopt it either. (The same shape the
  marathon tracker uses:
  `Shared.game` is which game this *deployment* is, and about thirteen
  things are calibrated against it at startup, so it is not something a
  board may move.)
- **Nothing of the tracked game rides along.** No LiveSplit number (his
  counter is Ninja Gaiden's; a different board has its own sequence, and
  mixing them would let `fill-run-numbers.sh` invent lifetime ordinals
  across unrelated games), no splits (the acts are Ninja Gaiden's six), no
  baseline (Ninja Gaiden's is about 11:35 and every Big 20 goal is minutes,
  so folding it in makes every foreign finish a "new record"), and no chat
  announcement (`record_label`, the milestones and the season are the
  tracked game's; the bot has nothing true to say about a Die Hard time
  yet). Recording it and talking about it are separate decisions.
- **A close the gate has convicted, with nothing to file it under, is
  dropped.** A run can start between the first convicting pass and the
  second (the feed runs until suspension), and it starts as the tracked
  game. A named board sets the target at suspension and the run carries it;
  an unnamed one — a one-row Mini Putt pane whose title reads "Traditional"
  — leaves nothing, and the close would be filed as a Ninja Gaiden reset
  carrying Mini Putt's attempt counter. `close_would_fabricate` refuses it
  (`RUNNING -> DROPPED`, "gate convicted, board unnamed"). The cost is a
  real run lost when his own header misreads twice running, which a replay
  recovers.

  That detail text is historical: it is kept first so a query for it still
  finds every drop, but the rule has three inputs and the gate convicting is
  only one. Since 2026-12-16 the detail goes on with `cause=` and what the
  run was, and the WARN line says the same in words:
  `cause=orphaned` (convicted while the run was open, nothing named it),
  `gate-convicted`, `gate-not-yet-clear` (no pass has acquitted the pane
  this session), or `foreign-pane` (the header read as another game on two
  passes running, *the gate clear*), then `finish final_ms=…` or
  `reset last_ms=… reason=…`, `attempt=#…`, `ls_attempt=…` (or
  `counter_seen=…`, the last counter read within two minutes) and
  `splits=…`. The 11:43.92 finish dropped on 2026-12-15 at 23:52:27 was a
  `foreign-pane` drop — his category line "Any% Boy" read as the title, and
  null-title passes between neither count nor clear — and was recorded as
  "gate convicted". The stream-end drop writes the WARN only, as before. The
  log says each step toward these at info: `layout identity convicting on
  … — n/2 toward suspending` when the convicting evidence changes shape or
  the count moves, and `layout header … reads as another game: n/2 toward
  dropping a closing run` when the other-game count rises to the threshold
  or clears.

  A run open when a marathon board or an untracked event board takes the
  timer is dropped too (the timer is the event's total from then on). That
  used to leave no line at all; it now logs `dropping the run open when the
  board took the timer: cause: …` with the timer it was at. Runs *inside*
  such a hold never open — the state machine is fed `Illegible` — so
  nothing closes to be dropped; the observation log's `fed` and `held_by`
  keys are where that time shows, and the gate's `recording resumed` line
  adds `as far as the gate goes; the timer is still held by an event board`
  when a board still withholds it (2026-12-14: resumed at 23:41:28, the
  board let go at 23:53:39, the counter moving 97571 to 97575 between).
- **A foreign run's finish arrives as a reset.** The state machine calls a
  frozen timer under `detection.min_final_ms` too short to be a finish, and
  that floor is eleven minutes because a Ninja Gaiden run is 11:35. Every
  Big 20 goal is shorter, so under the tracked game's floor a Die Hard *win*
  is written as a death — `replays/diehard` holds five of exactly that.
  `game.other_min_final_ms` (default 30 s) is the floor that applies to a
  retargeted run instead.
- **A foreign freeze is a finish only when the pane says so.** Above that
  floor the state machine still cannot tell a finish from a *pause*: both
  are a timer that stops. A week of practice held three pauses filed as
  bests (Crisis Force 1:18, Uninvited 3:14, New Ghostbusters II 10:01). The
  pane can tell them apart: LiveSplit writes the final split's cumulative
  time into its row when a run ends, so a finished board carries the
  timer's value in a split row, and a paused one does not — the pixels at
  a pause show "11:18.4" (the comparison) over a timer at 1:18.44, at a
  finish "11:21.2" over 11:21.21. So a foreign run's freeze is *held*
  (`held_freeze`), a pane pass is forced on the next frame while the frozen
  board is still up, and `freeze_confirmed` decides from the pass's raw
  words — not `read_board`'s rows, which stop above the timer crop while a
  short board's final row sits inside it: a time-shaped word under a
  quarter of the crop's height (a row; the timer's own digits are taller
  and read the frozen value by definition) within 150 ms of the timer is a
  finish, provided no row stands more than a second OVER it: a finished
  run's time is the largest on its pane, and a row over the value is the
  comparison of a split not reached, which makes the row at the value a
  comparison too (The Flintstones, 2026-10-21: stopped at 5:24.50 in split
  4 of 8, whose comparison was 5:24.6, filed as a finish). The pane can also correct the timer: the glyph reader's crop can
  drift off the digits and read "3:14.54" for a timer at 13:14.54 (Uninvited,
  2026-09-15, after a stretch the reader could not follow), while the pane
  pass reads the same digits whole as the words inside the timer's own
  rectangle (told from the rows by that rectangle, not by height: a larger
  pane's rows are taller than a quarter of the timer crop, and its final row
  carrying the frozen value was counted as the timer, a finish filed as a
  pause); when that reading and a row agree with each other and not with
  the frozen value, the run ended at theirs. (A step rule — "the row is the frozen value plus ten
  minutes" — was tried and is wrong: a paused Crisis Force board had its PB
  row, 11:18.4, exactly ten minutes over the paused timer at 1:18.44.)
  Rows that read but do not match are a reset with reason `paused`;
  a pane with no row-sized time on it decides nothing, and the freeze goes
  through as a finish with a warning — unless the value is a fifth or more
  under his best for the game, which no finish is and a pause before a
  reset often is (Excitebike frozen at 5:49 against a best of 8:50, reset
  four seconds later, was filed as his best); that is a reset with reason
  `paused`. The same for one no pass
  reached within five seconds (a layout that lost its lock in the same
  moment). Only foreign runs are held; the tracked game's floor is its own.
  A foreign timer stopped OVER the tracked game's floor is held and judged
  the same way, though the state machine calls it a finish: that floor says
  nothing about a game of forty minutes (Faxanadu, 2026-12-07, abandoned in
  split 3 of 7 with the timer stopped at 11:23.30, was filed as his best).
  There only the pane's "paused" overturns the finish; a pane that could
  not be read leaves it one.

Measured on `2868800526`, which is the broadcast that produced the
fabricated runs: the Die Hard window records ten Die Hard runs (five
finishes at 2:01–2:25, five resets) and zero Ninja Gaiden; a Ninja Gaiden
window is row-for-row identical to the same window under `"log"`, down to
the attempt numbers; and a Life Force block — an NES game on no shipped
roster — records nothing at all, which is the narrowness holding.
`follow_title` ships defaulting to `"log"`; the reference deployment turned
it on on 2026-09-10 (session #192), and back to `"log"` is a one-word edit
and a rollout — every run it writes carries `category = "Other"` and can be
removed on its own.

What the first live day showed, all of it as designed:

- A run **started** as Ninja Gaiden two seconds before the gate convicted —
  the session had only just opened, so no pass had spoken yet — and closed
  as Kid Klown in Night Mayor World. That is close-time resolution earning
  its keep on real footage; under a start-time target it would have been
  another fabricated Ninja Gaiden run.
- 1225 of 1225 frames of it read, the timer visibly frozen at `22:54.38`,
  filed with no LiveSplit number and no splits. Ninja Gaiden's count did
  not move.
- The next run, Excitebike, was targeted from its first frame and closed as
  an Excitebike reset at 8:12.7.

And one thing that was not. The finish logged as *"NEW season best for Kid
Klown in Night Mayor World"* — `record_label` is the tracked game's word,
and it was the first time ever recorded for that game. Nothing reached his
channel (announcements are suppressed for a foreign run), but a foreign
finish now gets its own sentence rather than borrowing Ninja Gaiden's.

**Board signature.** What a pane *is* comes from its split rows, not from
its title. The title is the least reliable text on screen — on one frame of
this streamer's own pane it read `"Golden (NES)"`, and on his marathon
board only the first of the title's two words clears the confidence gate.
The rows are not read perfectly either, but their *structure* is: the row
count, the columns, a running total that climbs, the attempt counter, all
survive damage that destroys any one name, and the names read well enough
to group once damage is forgiven. So `signature.rs` measures
the rows and says what the board is: how many there are, whether their
labels are one word counting up (`Act 1`…`Act 6`, the segments of one run)
or different names (`Astyanax`, `King Kong 2`, different games), how many
time columns they carry, whether the last column climbs the way a running
total must and how far it reaches, whether an attempt counter sits above
them, and whether sequential labels skip a number, which is what LiveSplit
scrolling a list longer than the pane looks like. From those it reaches a
verdict: a **run board**, whose timer resets and whose rows are one run's
acts, or a **marathon board**, whose rows are games completing one after
another and never resetting. Damage is expected and forgiven, in the three shapes it
actually takes: the number lost from the end (`Act`, `Acté`), a word of
gameplay glued to the front (`AE Act 6`), and a label worn down to a
fragment (`a`). Six damaged labels still collapse to one and ten game names
still stay ten, and because a whole row's name can come back as junk read
off the picture behind the pane, two labels in three agreeing is enough.
Three legible names are the fewest that decide anything: two that collapse
are as likely to be two games sharing a word — his boards carry `Batman`
beside `Batman: ROTJ` — as a short run board. A verdict is evidence from
one frame rather than a fact about the day, so anything acting on it should
want the same answer from several passes. `locate` prints the signature and
the verdict for any frame, VOD or live stream, which is how you find out
what a new scene needs before configuring anything.

**Marathon days (`mode = "board"`).** The streamer also runs "Arcathlon"
days: ten NES games back to back, one split row per game. The pane's big
timer is then the event's running TOTAL — it pauses between games and never
resets — so the run state machine has nothing to read, and a `[[games]]`
entry with `mode = "board"` turns on tracking a board by its rows instead
(`src/marathon.rs`):

```toml
[[games]]
name = "Arcathlon"
category = "10 games"
match = ["arcath", "randomized"]
mode = "board"          # default "runs"
```

**What decides that a board is tracked this way is the board's own
signature, not this entry's `match`.** The rows say what a board is —
different games over a running total, or one game's segments counting up —
and the title is the least reliable text on the pane, so the title's job is
to say WHICH board-mode entry an event belongs to. With exactly one such
entry there is nothing to be ambiguous about and it is not consulted for
that at all. It is still heard on two things, one in each direction: a board
the rows cannot yet measure — the first game of a randomized day is alone on
the board when it finishes, the others still "???" — is tracked when the
title names a board-mode entry, and a board whose rows measure like a
marathon is NOT one when the title names a game this configuration tracks
some other way, `[game]` included. That second rule is what keeps a run
board out of completion tracking when its labels come back damaged: six
"Act" rows with three of them misread are ten different games as far as the
signature can tell. Belt and braces, an event is taken up only once three
consecutive pane passes read its board, the way it is let go only after
three read somebody else's — a marathon board reads as one for hours, and a
damaged run board never did so more than twice in a row over eight measured
broadcasts. A run-shaped board never starts a marathon, and a board still
carrying the marathon's own rows never ends one.

So `match` disambiguates between events; it does not gate the feature.
Turning board mode on means every marathon-shaped board the bot sees whose
title does not name another of its games is tracked that way, and its rows
recorded under that entry's name — a one-off multi-game block, a guest
layout, a charity relay included. For a multi-game day that is not this
event, give it its own `[[games]]` entry in board mode (the title then picks
between them), or leave board mode off while it runs.

Two things narrow that. An entry whose roster is a dated event that has
been run (`date` in the roster file; the Big 20's) is started by a title
that names it and by nothing else from the day after: his Arcathlon #10
shares four games with the race, and a month after it the race's entry was
still taking Arcathlon boards by their rows. And a board of the shipped
events that NO entry tracks by its rows — the Arcathlon under the live
configuration, where its entry is in runs mode — is still recognised
(`marathon::sighting`) and suspends the timer for as long as it is up: the
total on it is not a run of anything, and the event is recorded from the
VOD instead (docs/marathons.md, *Live, a marathon records nothing*).

A marathon has no resets — he plays each game to the end — so every row
completes exactly once, and when it does the board prints the authoritative
time. Each completed row is recorded as one finished run: `game` is the
game's canonical name where a `roster` is configured (see below) and the
row's own name as the board prints it otherwise (`Astyanax`, `SMB3
(Warpless)`), so his times for a game accumulate across events in the
`runs.game` every report and chat query already groups by;
`category` is the entry's `name`
(`Arcathlon`), and its `category` field then describes the board rather than
the runs; `final_time_ms` is the row's segment time; `last_timer_ms` is the
marathon total the row ended at; `ended_at_ms` is the pane pass that saw it
(for a row first read late, that less what the total has run past it)
and `started_at_ms` that minus the segment. The session is tagged with the
event and its number when the title prints one (`Arcathlon #6`). While such
a board is on screen nothing else is recorded from the timer, and a
`[[games]]` entry in board mode may not name `game.name` — that would put
the tracked game's own board into completion tracking.

What it takes to read a board rather than a timer: a cumulative counts only
once two pane passes agree on it, since a single-frame digit slip does not
repeat in static text re-read a minute later; rows are matched to slots by
name — on an event run in a fixed order (`ordered = true` in its roster) by
the game's position in that order — so a row that goes unread does not
shift the ones below it into each other's games; a numbered event prints its comparison times from the first
frame, so a row is finished when its cumulative *changes* from the one it
first showed, which on one measured board was a difference of five seconds;
a randomized event instead reveals each game as it is drawn, and its first
row appears out of nothing with its result already in it, so a row arriving
alone with the marathon total standing at its cumulative is a game that has
just finished, while a whole board arriving at once is comparison times. The
row's own segment column is the run's time, checked against the difference
between its cumulative and the previous game's and replaced by that
difference when the column will not agree (the log says so). A completion is
recorded once and only once: within a session by its slot, and across a
restart mid-event by reconciling `last_timer_ms` against the database. Games
finished before the bot first read the board are not recorded — nothing says
when they happened — so a marathon has to be watched from its start; a
session that HAS watched its total run from zero files the rows it first
reads late, since nothing on its board was finished before it looked
([marathons](marathons.md), *The first game*). Replay
one with `scripts/replay-arcathlon.sh <vod_id>`.

**One canonical name per game (`roster`).** `runs.game` groups by exact
string, so the name a row is filed under decides where its history goes, and
the name is an OCR reading like everything else here. Left alone it splits: a
spelling missing its first character or two (`nax` for Astyanax, `aws` for
Jaws, `Harry` for Hammerin' Harry), a damaged numeral (`Castlevania Il`,
`Joumey to Silius`), the runner's own abbreviation on a randomized board
(`SMB2`, `Kabuki Q Fighter`, `Leg of Wizard` for LOTW). Over 38 replayed
broadcasts that made **119 distinct names for a pool of 90 games** — each
variant its own game on the site.

Point the board entry at a roster file and the readings are folded onto the
names in it (`src/roster.rs`, `assets/arcathlon-rosters.toml`):

```toml
[[games]]
name = "Arcathlon"
category = "10 games"
match = ["arcath", "randomized"]
mode = "board"
roster = "assets/arcathlon-rosters.toml"
```

The file is a list of `[[event]]` blocks, each a name and the games of that
event's board — data, not code, so correcting a name or adding next season's
event needs no rebuild and another streamer's marathon is another file.

**The events, and not just a list of names, are what make the matching
safe.** Against all ninety games at once a fragment is ambiguous where it
matters most: `Castlevania` fits three of them, `Duck Tales` two, `Mega Man`
six. But each numbered event holds exactly one of each family, so the bot
first works out which roster a board is — by how many of its legible row
names fit each — and then matches only against those ten. Inside a roster the
net is wide: a reading that is a substring of a roster name or contains one,
that abbreviates to the same initials, or that is within an edit or two of
some stretch of it. Where no roster fits — a randomized draw crosses all nine,
so none does — the fallback is the whole pool, and there a trailing sequel
number has to agree exactly after the ways OCR mangles a numeral (`Il` for
`II`, `Ill` for `III`, `l` for `1`) are normalised. Without that rule the same
wide net would file `Ninja Gaiden Ill` under Ninja Gaiden II.

**One game per row.** An identified event holds ten *distinct* games, so two
rows of it may not come out as the same one — and OCR does produce that: on
one broadcast the last two rows are Zelda and Zelda II, the numeral was lost
on most passes, both rows read `Zelda`, and an 84-minute Zelda II went into
Zelda's history. So inside a roster the rows are assigned to games one-to-one
rather than a row at a time: the most confident (row, game) pair on the board
takes its game, the game leaves the field, every row still open is read again
against what is left, and so on until nothing fits. Assigning by descending
confidence rather than down the board is what keeps the answer from depending
on which row is looked at first; where two rows fit one game equally well the
earlier row wins, because a roster lists its games in the order the board
prints them. Not across the pool — a randomized draw crosses every roster,
nothing says its ten are distinct families, and two of its rows naming the
same game is legitimate.

A row that fits nothing, or that lost every game it could have had, is still
recorded, under the name as read: the log says so and the count goes in the
session's health events, so a roster that has gone stale shows as something
rather than as nothing. With no `roster` configured nothing is folded and
every row is filed under its reading, which is what the bot did before this
existed.

Over the same 38 broadcasts the shipped rosters take the 119 names to **89**,
every one of the 363 recorded rows under one of the file's 90, none
unmatched, and no game recorded twice in one broadcast. Names already in the
database keep the spelling they were written with; merge those by hand
(`SELECT DISTINCT game FROM runs WHERE category = 'Arcathlon'`, then
`UPDATE`).

**Checking a marathon change: the board is its own answer key.** A board
prints two kinds of time in one column and they look identical in a single
frame — a game he has finished shows his result, one he has not reached shows
the comparison. Over a whole broadcast they are not identical at all, because
the row he plays changes exactly once and no other row changes at all. So a
board log says which of the event's ten games he played, and in what time,
with no video, no timer, no title and no answer key read off the stream by
hand. `scripts/audit-arcathlon.sh` replays every captured broadcast through
the tracker's own decision sequence and prints that key beside what the
tracker recorded, with the differences in both directions; run it before and
after any change to `src/marathon.rs`, `src/roster.rs`, `src/signature.rs` or
the gate in `src/sanity.rs`, and diff the two. The key is OCR like everything
it checks — it disagrees with the keys read off the video by hand in one
known place, 2827296024's Astyanax, where the hand-read key is right — so
read a row off the board log before believing either.

**Splits, run numbers and golds.** LiveSplit shows the comparison time in
rows not yet reached and the actual time in completed ones, so a split is
detected by *change*: the column is read every `splits.read_every_secs` (5)
while a run is in progress (a column that has not changed pixel-wise is
replayed without OCR), each row's first value is its baseline, and a row
that later differs by more than `tolerance_ms` for `confirmations`
consecutive reads is that act's cumulative time, accepted only while the
timer itself was read within the last 5 s, not more than a few seconds past
the timer, after the previous act, and not below 90% of the previous act's
configured boundary (60% of its own for the first act). An act whose actual
time ties its comparison shows no change and is backfilled when a later act
proves it happened. The final act's split is never taken from the column,
where it could only be a misread of the comparison row; it is the finish
time, written when a run that already has splits finishes. The attempt
counter is read every 2 s until the run has a number, and only while the
timer was accepted within 3 s, into the tracker of the game the run is
filed under — one per (game, category), seeded with that game's highest
recorded number, since every splits file counts on its own; a foreign run
(a practice game under `track`) reads its own board's counter into its own
tracker, and keeps the number only if it closes under that game: LiveSplit bumps it the instant the runner
restarts, before the old run's reset is seen, so a dying run must not take
its successor's number. `counter.rs` decides which reading to believe: a
value far ahead of the last one for the time elapsed is refused, the first
value of a session needs three identical reads (two afterwards) and must
not be another recent reading with a digit lost ("1" beside "11" where the
pane's edge clips the counter), a value
below half the last one means the streamer's counter restarted and numbering
follows it, and an adopted number is reverted (and cleared from the runs
that carry it) only when two runs in a row settle on lower values that
continue the sequence from before it. Golds are the fastest segment per act
that is at least 85% of that act's *median* segment (a misread column is far
further under), for the final act only from finished runs. `!golds` appends
their sum as Sum of Best once every act has one; the site shows it as "Sum of
best (tracked)" next to the runner's own Sum of Best row read off the layout
(`[lifetime_sob]`).


### Calibrating the crop rectangle

1. `ngtwitchtimer calibrate --full-frame` — with the stream live (or
   `[stream] source` pointed at a VOD or file, see below), saves
   `calibration/full.png` (scaled to the 1920x1080 canvas). Open it, note the
   timer's x/y/w/h, put them under `[timer]` in config.toml.
2. `ngtwitchtimer calibrate` — saves `calibration/crop.png` (raw crop) and
   `calibration/processed.png` (what tesseract sees: should be clean black
   digits on white), and prints live tesseract readings. Tune `threshold` /
   `invert` / the crop until readings parse cleanly. With `reader = "glyph"`
   the bot reads the raw crop instead: `ngtwitchtimer glyphs boxes
   calibration/crop.png` shows what the template reader makes of it.

### Reading the timer with templates instead of tesseract

The timer is one font at one size, and a general-purpose OCR engine is the
wrong tool for it: over ~15,000 labelled frames of the reference channel,
tesseract misreads the small hundredths digits on 2-4% of frames ("11" as
"14", "77" as "71") and fails outright on a few more. `reader = "glyph"`
under `[timer]` switches the timer to a purpose-built reader: it cuts the
crop into glyphs at empty columns (cutting touching glyphs where the
templates agree on both halves), frames each in its place in the digit band
and matches it against templates harvested from the streamer's own footage
by normalised correlation. Anything uncertain it declines, and tesseract
reads that frame instead — so tesseract stays a requirement, also for the
splits and counter crops. (One exception: while the layout is still being
probed, a position with nothing glyph-shaped in it at all, no digit band or
ink in far too many pieces, is skipped without tesseract on light-on-dark
themes, `invert = true`; glyph-shaped ink the templates do not know still
goes to tesseract, so an unknown theme can still lock.) On the same frames
it reads 99% with no verified error, in about 2 ms a frame rather than 100+.

The templates ship in `assets/glyphs.json`, trained on the reference
channel's two themes. To retrain for another font, size or theme:

1. Replay a VOD window with every locked crop saved, reading the timer with
   tesseract: `reader = "tesseract"` under `[timer]` in the replay config,
   not a copy of `live.toml`, which uses the glyph reader. Labels are
   tesseract's readings; frames the glyph reader read are skipped when the
   corpus is loaded, so templates never learn from the reader's own output,
   and a replay made with `reader = "glyph"` ends in `glyphs train`
   reporting "no confirmed frames in the corpus". The simplest way is
   `scripts/replay-window.sh` with the variable in its environment:
   `NG_DUMP_TIMER=all scripts/replay-window.sh replay.toml <vod_id> <start_secs> <dur_secs>`
   leaves `replays/<label>/obs.jsonl` and, beside it,
   `replays/<label>/calibration/timer-<frame>.png` for every locked frame
   that was OCR'd (a frame identical to the previous one is not). That
   directory is a corpus: `glyphs train` reads `<dir>/obs.jsonl` (the name
   is fixed) and `<dir>/calibration/timer-<frame>.png`. Without the script,
   set `[debug] obs_log = "<dir>/obs.jsonl"` and run
   `NG_DUMP_TIMER=all ngtwitchtimer --config replay.toml run`; the crops land
   beside the log, or in `./calibration/` when the log path has no
   directory. A frame labels its glyphs only when tesseract's reading,
   trimmed to two fraction digits, matches what the tracker accepted within
   150 ms, at the primary threshold, inside a run.
2. `ngtwitchtimer --config replay.toml glyphs train corpus-a corpus-b --out assets/glyphs.json`
   harvests templates from those frames (a few thousand per theme is plenty;
   `--per-class`, default 24, bounds the templates kept per character). The
   config supplies `[timer] threshold`, the ink level the crops are cut at:
   use the one the bot will read with. It is recorded in the template file,
   and a reader that loads the file at another threshold warns that glyphs
   may segment differently. `glyphs test` and `glyphs boxes` take the
   threshold from the config the same way.
3. `ngtwitchtimer glyphs test held-out-corpus --templates assets/glyphs.json`
   scores a corpus the templates were not trained on: right, declined (by
   reason, with an example each) and disagreeing frames against tesseract's
   labels, plus the margin and score distributions of the right readings,
   which is how the reader's decision floors (0.55 score, 0.12 margin) were
   set; `--min-score N --min-margin N`, given together, try other floors.
   `--dump-wrong dir` saves the disagreements and the first two dozen
   declines to look at (most disagreements turn out to be tesseract's), and
   `ngtwitchtimer glyphs boxes crop.png` shows how one crop is cut and
   scored.

### Reading the timer with a learned net

`reader = "cnn"` under `[timer]` puts a small convolutional net in front
of both: it reads the frame, the glyph reader (when its templates are
present) takes what it declines, and tesseract what the glyph reader
declines in turn. The net is trained by the
[timer-ocr](../../timer-ocr) project from the streamer's own VODs —
tesseract labels the frames offline, the monotonic-timer constraint says
which labels to believe, and twenty epochs on a GPU take a quarter of an
hour — and exported as `assets/timer_ocr.json`: about 26k weights with
batch norm folded in, and the slicing geometry beside them. `src/cnn.rs`
is a copy of that project's `net.rs` and `tiles.rs` (keep them in step)
and is the whole inference: no ML runtime, no tesseract on the timer
path at all.

The reader is indifferent to where the crop sits, how large the timer is
drawn and what colour it is. It stretches the crop so its background is
black and its ink white (the 25th percentile and the 99th), finds the
digits' bounding box (the band of consecutive inked rows with the most
ink, so a separator line or the text row under the timer cannot stretch
it), and lays fixed slots off that box's right edge leftwards — the timer
is right-aligned and grows to the left, so the leftmost slots are blank
until the minutes need them, and blank is a class. The slots' scale comes
from the ink's width, not the band's height: the glyph count is one of
five LiveSplit formats (S.hh, SS.hh, M:SS.hh, MM:SS.hh, H:MM:SS.hh), each
spanning a known number of nominal pixels, and the count whose implied
scale sits nearest the band's wins. The band is a short lever (33 px on
the race total), and a pixel or two of it moved the far slot half a
cell. Dark ink on a light pane is turned over first. A column inked top
to bottom is the pane's border and the crop ends there, unless a glyph
sits right behind it in the band: that is a glyph touching the text under
the timer (a 1 over the race's segment timer), not the border. Each slot is resized to 24x32 and read; a slot blank between two
that are not, ink against the crop's edge, no digit band, or any slot
under 50% confidence declines the frame. The countdown's minus is a class
too, dropped from the reading as tesseract and the glyph reader drop it.

A `[[layouts]]` entry may name its own `cnn_weights`: the same net
exported with that layout's slot geometry, read wherever that layout is
active or probed. `assets/timer_ocr_race.json` is the Big 20 race total
(dark navy on light blue, MM:SS.hh and H:MM:SS.hh, a third the Ninja
Gaiden timer's size, the segment timer three pixels under it), trained
on the September 24 and 25 practice days with September 24 held out:
99.9% of its tiles. Replaying two ten-minute windows of September 24
through the bot, it reads 89% and 91% of the locked frames with
hundredths where tesseract read 44% and 73%, mostly without them. The
Ninja Gaiden reader was retrained alongside (same weights file, both
geometries carry it) and reads the same frames to the hundredth.

Measured on the two VODs it was built with (2026-08-25 and 2026-08-27,
1080p60): on a VOD never trained on, every one of grindlog's 50 recorded
runs found from the readings alone, none missed or invented, and on the
three finished runs where its final time differed from grindlog's by
40-120 ms the pixels sided with the net every time — tesseract's small
hundredths again. `tests/fixtures/cnn/` holds real crops named by their
reading, and a test reads them with the shipped weights.

### A learned reader for the pane's words, in shadow

`src/textnet.rs` is a second reader for the words on the pane (row names,
the header): a small net with CTC decoding, trained by the sibling
`timer-ocr` project (`text ...`, weights `models-text/text_ocr.json`
there; they are not shipped in this repository). Nothing recorded uses it.
With `NG_TEXT_SHADOW=<text_ocr.json>` in the environment every pane pass
also reads, with the net, each board row's name column (from the pane's
left edge to the row's first time cell, as `board::read_board_spans` found
them) and the band above the first row, and appends one JSON line per pass
to `NG_TEXT_SHADOW_LOG` (default `text-shadow.jsonl`) holding tesseract's
reading and the net's side by side. The net was trained on 852-pixel-wide
frames, so the pass scales the pane image down from the canvas first.

The log is scored without labels on a marathon day, where the roster's
order is the truth of a ten-row board:

```
NG_TEXT_SHADOW=text_ocr.json NG_TEXT_SHADOW_LOG=day.jsonl \
  scripts/replay-window.sh live.toml <vod or file> 0 28800
NG_TEXT_SHADOW_EVAL="day.jsonl" NG_TEXT_EVENT="#6" cargo test --release \
  scores_a_shadow_log -- --ignored --nocapture
```

It prints how often each reader's row was placed on the right game, on
another, or on none, the same for "tesseract, else the net", and how often
each read the header as the event. On the two days it had never seen
(Arcathlon #6 and #7, December 2026; 1940 rows) the net placed 91-92% of
rows right against tesseract's 84-88%, the two together 93-96%, and
neither placed a row on a wrong game; it read the event's header on
94-100% of boards against 9-38%. Both days had already landed 10/10 on
tesseract alone (the tracker needs each row named on some pass, not on
every one), which is why it stays a shadow: the day to try it in earnest
is one whose audit comes in short because a row was never named. Two
things it does not do yet: its row readings carry the digits of a faint
delta column the cell pass did not find ("Jackie Chan91"; the roster
placement absorbs them), and on a one-game pane the band above the rows
often yields the category line rather than the title.

### Finding the timer geometry-free

The slot net reads a crop whose geometry it was trained on: where the
digits sit in it and how wide each slot is. A pane no `[[layouts]]` entry
fits defeats it twice over, because no crop covers the digits and the
slots would not fit them if one did. The week after the Big 20 he ran
Dragon Warrior II and Crystalis, whose one-game pane put the run timer
lower than every configured crop, and five broadcasts recorded nothing.

`src/gread.rs` is the geometry-free reader from the sibling `timer-ocr`
project, with its net in `assets/timer_ocr_any.json` (`[timer]
any_weights`), trained on glyph tiles cut from six channels' footage and,
since 2026-12-23 (the project's `models-g4`), four days of the Arcathlon's
marathon total labelled from its own clock (`timer-ocr glabel`). On a
fifth day held out, 2026-12-21, wrong readings went from 43 to 21 of
26,300; in the bot's replay of that day the frames left to tesseract went
from 1,087 to 537. A
timer is cut into its glyphs by their own ink: each glyph is a run of
inked columns in the digit band, a run as wide as two digits is split
where the ink is faintest, and each glyph becomes a tile centred on it,
three quarters of the band high. What it needs from a layout is only where
to look, and for that there are two uses:

- **A fallback reader.** After the slot net and the glyph reader decline
  a crop, the geometry-free reader reads it before tesseract (`"any"` in
  the observation log's `reader` field), in the probe and the locked
  path alike. The print is parsed strictly (`gread::parse_print`:
  LiveSplit's forms and nothing else), because a glyph reading that lost
  its point must not become a time. One lost point is put back
  (`gread::restore_point`): colon parts ending in four digits, "45:0636"
  for 45:06.36, which spell nothing else LiveSplit prints, and only when
  every glyph read at 0.99 or better. The point is the faintest glyph over
  a textured ground, and the marathon total lost it on a fifth of its
  frames; measured against the clock the plain readings agree on, such a
  reading was right 119 times in 120 at that floor and 246 in 342 at the
  reader's own 0.5. The finder does not ask: a split cell that lost a
  colon would come back as a time.
- **A finder.** When no configured crop reads a timer on a probe frame and
  nothing holds the lock, every fourth probe scans the capture in strips
  for the tallest digit band that reads as a time, which is the run timer
  on every LiveSplit layout (a split row's time cell and the segment timer
  under the run's are both smaller). Two looks agreeing on where it is
  place a crop around it as the timer crop of one layout more than the
  config has, named `found`. The crop keeps seven band heights to the left
  of the ink's right edge whatever the ink's width: LiveSplit right-aligns
  the timer, so a crop placed around "0.91" at the start of a run has to
  hold "1:19:59.92" an hour later, and the first cut of this lost the
  leading digit at ten minutes (19:59 read 9:59, 20:00 read as a reset,
  every ten minutes of a Dragon Warrior II day). That is a
  candidate like any other: it has to read consistently over the same
  streak as a configured layout before it takes the lock, and it loses the
  lock the same way. `tests/fixtures/pane/` holds the capture's union crop
  of both panes; the finder reads 1:28:47.83 off one and 1:29:26.63 off
  the other.

A lock that explains the timer and nothing else is let go. The same day
the Ninja Gaiden layout locked on Pac-Mania's timer seven seconds into the
broadcast, before the pane could be read; its header crop read garbage for
two hours, four runs were dropped as unfilable, and the layout whose pane
reads "Pac-Mania (NES)" never got to compete, because a lock that keeps
reading a timer was never judged again. Now a timer-granted lock whose pane
names nothing is let go (`lock::LockState::pane_named`): three passes
running that read a title and named nothing (not the tracked game,
nothing the rosters, an alias or the vote name), after two minutes of it,
with nothing named for a quarter hour — a pass with no title read is no
evidence either way, and a pane named within the vote's memory is known,
so Double Dragon II's header reading in pieces for ten minutes does not
cost the right layout its lock. The layout let go is shunned by the next
lock's choice among the layouts that fit the timer, and the judge sits
again a quarter hour later at the earliest — unless the layout it chose
reads titles and names nothing either, a minute in, when the shun and
the wait are both lifted: nothing may start on an unnamed foreign pane,
so a layout that reads the timer and names nothing records nothing for
as long as it holds the lock (two Double Dragon II attempts, once). That
lift is taken once until the pane names something: taken on every hop, two
layouts that both fit R.C. Pro-Am's timer, its pane named by nothing,
traded the lock every 2m40s (about sixty releases on each of 2026-11-02
and 11-04), and after the one lift the hops are a quarter hour apart. What
the judge remembers (`lock::Judge`) is dropped when the stream has been
gone a quarter hour, so a new broadcast's first scene is not judged on the
last one's choice; a shorter drop is the same broadcast. A layout the judge
chose has to prove itself: on it a pass with no title read counts against
as well, until it names something. A
foreign-named run in progress counts the pane as named whatever its
header reads between the passes, and a run orphaned under the old layout
(a garbage header convicted the gate with nothing named) is judged afresh
by the new one. The run in progress at the
switch is kept: a close the fabrication rule would drop, arriving within
five minutes of a lock switch while nothing has named the pane since,
is held for one forced pass and decided by what it names (the
first Pac-Mania of the day, 10:21, closed nineteen seconds after the
switch). In replay the lock walks `ng-theme` to `big20-mid` to `default`
and files the Pac-Mania runs.

The attempt counter is read two ways on a foreign pane: the counter crop
every two seconds at the crop's upscale, and the header line once a
minute at the pane's. On a foreign pane the crop is inherited geometry
and the header line the surer read: a re-lock twelve pixels up read Kid
Klown's 14 as 44 on nine attempts while the header line read 14 through
28 on two hundred passes, so there a crop read that disagrees with a
recent header-line read is discarded. On the tracked game's own pane the
crop is the calibrated reader and is believed as before (deferring to the
header line there cost six of thirteen attempts their number).

What the finder does not do: read splits or the counter for a found pane
(`found` inherits the base layout's rectangles for those), or move the lock
off a configured layout that is reading. Where it finds a timer, the pane
is also one `follow_title = "any"` can name, and the two together are what
would have recorded that week.

### Finding the LiveSplit pane automatically

`ngtwitchtimer locate` OCRs a whole frame (from the configured source, or
`--image some-frame.png`, resized to the canvas if needed) and picks out the
time-shaped words: the big timer, the split rows above it, the attempt
counter, the "Sum of Best" row. It prints a ready-to-paste `[[layouts]]`
entry, says how far the pane sits from each configured layout (`offset
+18,+12 px`, `digits CLIPPED`), and draws the boxes into
`calibration/locate.png`. It also reads the rows and says what kind of
board this is and how it should be tracked (see *Board signature*), which
is the quickest way to find out what a scene you have never seen needs:

```
What the rows say:
  6 rows (3 named, counting up), 2 time column(s), last column climbing to 11:39.2, attempt counter
  rows: Act 1, Act 2, ?, ?, Act 5, ?
  the title row says "Golden (NES)" (recorded, not used to decide)
  -> a run board of 6 segments — the timer resets and each attempt is a run; track it by the timer, with these rows as its acts
```

Use it to add a new OBS scene as a layout, or to
check whether the streamer moved the window. With `source = "vod"`,
`stream.start_secs = 7200` seeks two hours in. It always drives the
`tesseract` CLI (`ocr.tesseract_cmd`), whatever `ocr.engine` says. From a
source it looks at one frame every five seconds and gives up after
`--frames` (12) without a timer, leaving the last one in
`calibration/locate-last.png`.

