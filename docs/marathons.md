# Marathon days

The streamer runs "Arcathlon" marathons: ten NES games back to back on
a different OBS scene, tracked by which board rows have completed rather
than by the timer. They have their own replay, their own import and their
own audit, and every one of those differs from the Ninja Gaiden path in a
way that has already caused damage once.

A marathon day is a different scene and a different tracker, so it has its
own replay: `scripts/replay-arcathlon.sh <vod_id>` writes the whole
broadcast into `arcathlon-db/vod-<id>.db` with its board log beside it, and
every completed row of the board lands as a run of its own game under
category `Arcathlon`. It bakes its own config (the marathon total as the
timer, the pane crop raised to take in the title row, `[[games]] mode =
"board"`, and `measure_pane = false` so that every pane pass reads that whole
crop: with the measured geometry the passes after the first read the time
columns alone, no row had a name, and by November 2026 the replay recorded
nothing), so it needs no live config and cannot touch the live database.
Start it at second 0: a row that already carries its time when the board
first comes into view was finished before the bot looked and is not
recorded. `debug.board_log` is what to read when a game is missing — the
board is cumulative, so an unreadable stretch delays a reading, it does not
destroy it.

**The first game is the one that rule could cost**, and two things keep it.
The board has no row at all while the first game is played (the reader
finds rows by their times; the probe reads "0 rows" under a title that is
the ninth game's name) and one row from its finish to the second game's.
Nothing holds the layout lock through that: the total reads as a timer from
second 0 without ever winning it, and the board probe asked three rows of a
pane before the board could (the rows are what tell several layouts apart,
and this config has one). On the days the timer happened to lock in the
pause after game 1 the board was read in time (5 s after it on 2924192300,
41 s on 2925989970); on 2926878392 and 2927773950 it was first read 35 and
13 minutes after, and game 1 — its time on the board all that while, the
total long past it — was a row finished before the bot looked: nine rows
recorded of ten.

- **The board is taken up on its first row**: the config's
  `board_probe_min_rows = 1` (`[layout_search]`, default 3, which is what
  live runs). The probe counts frames of the probing branch, and a paused
  scene skips three in four of those, so "two probes running" is 40 s while
  the total runs and up to 160 s while it stands; on those two days the
  board now takes the lock 92 and 219 s after game 1 ends. That alone
  filed both games, inside the tracker's three-minute "just finished"
  window and not by much: the paused frame of 2926878392 read row 1 with
  one of its two cells on every pass (a row that reads one time says
  nothing), and the row was filed with the total 70 s past it.
- **A session that watched the total from zero has watched every game
  finish** (`Marathon::watched_from`). The rule is about a tracker that
  comes to an event part-way, and a replay from second 0 does not: it reads
  the total every second from 0:03 on, lock or no lock. The run loop tells
  the tracker where the clock it follows began (`sanity::Monotone::since`:
  its first reading, or the first of the readings that last replaced what
  was held), and where that is within a minute of zero, the tracker is the
  first this broadcast has had for the event (not one rebuilt over rows
  already filed, nor carried across a restart), no roster of the entry is
  an ordered one, and no row on the pass stands ahead of the total (a
  comparison board shows itself by the rows he has not reached), a row
  carrying its time at first sight is judged as a completion instead of
  taken for a baseline. The row above vouches for it once filed; the first
  row has only its own two columns, which must settle on the same time
  (its segment is its cumulative). The log says `carrying 40:06 when first
  read, the total at 48:49; this session has watched the total since 0:00`,
  and the run is dated back by as far as the total has run past the row.
  Replayed over the old, late board logs of those two days
  (`audit-arcathlon.sh`), this alone files both first games and moves no
  other row of the 47 captures.

Started mid-event (`ARCA_START` past the first finish), the clock begins
where the replay does and the rows already on the board are finished before
it looked, as before. The `board_probe_min_rows` field needs a binary that
knows it (config parsing rejects unknown fields), so the script and the
build it runs go out together.

`scripts/import-arcathlon.sh` lands those games in the live database, and it
is **not** `import-vod.sh`: that one replaces a broadcast *day*, which is
right for a Ninja Gaiden VOD and destructive here, because he has run Ninja
Gaiden in the morning and a marathon in the afternoon of the same day (2026
-07-23 has two VODs and 45 Ninja Gaiden runs the marathon import must not
touch). The marathon import is additive and scoped to its own VOD by the
session's `vod_id`, and it re-counts the day's other categories afterwards
and stops if any went missing. Rehearse it with `LIVE=<a copy>` first.

Its one write outside its own rows is the attempt numbers. A game's
`attempt_number` within (game, category) is its ordinal by start time, and
marathons are not imported in date order: a VOD retried or replayed after a
newer one has landed. So in the same transaction as the insert, every
(game, category) the import added a row to or removed one from is numbered
1..n again by `started_at_ms` (ties by row id), the other marathons' rows of
those games included; no other game's numbers move, and `ls_attempt` (the
counter read off the screen) is never touched. The import then says how many
rows it numbered and how many of its games' rows are out of start order, and
stops if that is not 0. The first version numbered a new row "rows before it
+ 1" and never moved the rows after it, which left 17 duplicate numbers over
15 games until a hand renumber on 2026-12-03 (596 rows);
`tests/marathon_import.rs` imports out of order and holds the numbers.

**And a marathon board is its own answer key**, which is what makes a change
to it checkable at all. A game he has finished shows his result and one he
has not reached shows the comparison; in a single frame they are the same
kind of number, but over a whole broadcast the row he plays CHANGES exactly
once and no other row changes at all. So a board log says which of the
event's ten games he played and in what time, with no video, no timer, no
title and no key read off the stream by hand.
`scripts/audit-arcathlon.sh` (the `audit` subcommand, `src/audit.rs`) replays
every broadcast under `arcathlon-db/` through the tracker's own decision
sequence and prints, per broadcast, the roster its rows identify, every row
with the first and last value it settled on, and the differences both ways:
a game played and not recorded, a run recorded the board does not account
for, a run filed under a game the board gave to another row, and two runs of
one broadcast under one name — which an event of ten distinct games can
never have, so that last one is a defect on the board's own evidence with no
key having to be right. Run it before and after any change to
`src/marathon.rs`, `src/roster.rs`, `src/signature.rs` or the gate in
`src/sanity.rs`, and diff the `REC`, `BAD` and `SUM` lines; it takes about a
second over all 38 captures. The same check runs as a test:

    ARCATHLON_DB=arcathlon-db cargo test --release \
      replays_every_captured -- --ignored --nocapture

A row that never changes in its log is taken for played unless another
running of the same event shows the game standing at that value, which is
what a comparison does. Only an EARLIER running's result can be a later
board's comparison, though, and the key holds to that order (by VOD id):
Arcathlon #1's Batman was 13:56 on 2026-11-09 and 13:58 on 11-30, inside the
two-second tolerance, and until the order was asked the first day's Batman
was "not played", its recorded run `extra=1`, and a nightly import of that
pass would have been refused for it.

Two more things the key holds to, both found when the two November days
were replayed again and their passes, right in every row, audited as wrong.
*Which passes are the board's*: where the names on a pass fit an event's
roster (ten such passes or more), the key is read off those passes alone.
The practice pane after a marathon has a column of times too, and on
2927773950 its nine-row passes outnumbered the marathon's ten-row ones; the
key was read off a board of nine rows ending at 16:10, 16:44, 18:04, and
nine recorded games were ones "the board does not account for". *What a
row came to rest on*: the last settled reading, unless the row went back to
another value after first showing that one — a finished row keeps its time,
so two values that alternate are a time and a misreading of it, and the one
read more often since is the time. Hebereke's 2:36:09 came back "2:38:09"
on a fifth of the passes all afternoon, and whether the broadcast's last
pass was one of them decided `extra=0` or `extra=1`. Over the captures that
rule took three standing `BAD` lines away, each a recorded time the board
does show on most passes (2815906003 Hebereke 2:29:59 against a "2:20:59"
read 34 times of 250, 2838900611 Castlevania II, 2930665710 Jurassic Park),
and one "played, not recorded" that was a comparison (2827131990); no `REC`
line moved, since the tracker is not what changed.

And two it learned from Arcathlon #2 on 2026-12-01 (2946322488), whose
pass the nightly import refused with `extra=2` over two rows recorded right.
*The splits reset at the end.* When the run is over he resets LiveSplit and
every row shows its comparison again. "A row that goes back to a value it
showed before was misread" is true of a finished row and false of that
moment: the reset board was read on one pass, Robowarrior had read its
comparison on 247 passes and its result on 59, Rygar 286 and 27, and both
were "not played" (the rows finished earlier outvoted the
comparison and showed nothing, which is why this hid). So the key stops
reading at the reset: the first pass on which two rows or more that had
left their first value read exactly it again, with not one such row still
at what it had come to, and after which no row settles on a value it had
not shown before (a second run of the event would, and that broadcast is
read as it always was). One row doing it is a digit slipped. *A finish on
the board's last pass.* A value counts once two passes a good minute apart
agree on it, and a game finished within the minute of the board's going has
one. It is that row's last word where its segment cell on that pass is its
cumulative less what the row above came to rest on, to the second: both
columns would have to be damaged so as to cancel. The same day's TMNT
(22:48 / 4:30:42 under Rygar's 4:07:54) is one; 2925072423's TMNT is
another, and so was 2827951577's Vice: Project Doom, a `BAD` line that had
stood since that capture over a row recorded right (one of its two passes
came back a row short, and a short pass is not read). With both, the earlier
running of #2 (2925072423) lost its two `BAD` lines as well: its
Robowarrior and Rygar were "comparisons" only because the later day's rows
had been read as never changing.

Two honest limits. Its key is OCR like everything it checks, and it
disagrees with the keys read off the video by hand in one known place
(2827296024's Astyanax, where the hand-read key is right) — so read the row
off the board log before believing either. And it folds names onto games
with the same `src/roster.rs` the tracker uses, so it cannot score that
module: a roster that named the wrong game would name it wrong for both.
What it scores is the plumbing — which rows were played, which were
recorded, at what time, under which of the event's games — and `roster.rs`'s
own tests hold the other end.


## A last row the pane clips

The audit's score has a blind spot. A row that never settled on a value
says nothing either way, so it is left out of `found/played`, and where
the crop loses the last row's time on every pass (Arcathlon #9 and #10 in
December 2026: Strider on 2938537811, Uninvited on 2939516301 and
2955793234) a broadcast that lost its tenth game scores `9/9`. The `SUM`
line says so beside the score: `unread=N` counts the rows a roster names
that never settled and that nothing was recorded on. It is not counted
against the pass, because a game he never reached reads the same way, and
`import-marathons.sh` logs it without refusing the import. When it is not
zero and he finished the event, the last game's time is the stopped
total minus the row above's cumulative; add it by hand.

## The last game, read once

Every completion is held to two passes a good minute apart, and the
event's last game cannot always meet that: he finishes, and within the
minute the splits are reset or the scene changes. Arcathlon #2 twice:
on 2946322488 TMNT read 22:48 / 4:30:42 on one pass (the pass before,
`+5.0 / 24:45 / 4:30:23`, still running) and the next showed the
comparisons again; on 2925072423 it read 24:45 / 4:30:23 on one pass and
the next was another game's pane. And on 2819119565 the board log ends on
the pass that first read Wacky Races' 25:16 / 3:47:56. Nine rows recorded
of ten on all three, with the tenth on the board.

So a row not yet filed is filed from its last reading alone
(`Marathon::last_pass_finish`) once the board is gone, which is one of
three things: **the board resets** (`Marathon::board_reset`: two rows or
more this tracker filed read exactly their comparisons on one pass, and
not one still reads what it was filed at), **the board is let go** for
another (three passes of somebody else's board, which the pane pass goes
on reading for while a marathon is in force even after the timer's lock
has gone dark: `pane_read_due` in `app.rs`; tied to the lock, a
timer-held one let go at the event's end left nothing reading the board
and the marathon in force to the end of the broadcast), or **the broadcast or the
recording ends** (`Marathon::close`, which until this did nothing for an
Arcathlon). And only where three readings that have nothing to do with
each other agree:

- the reading is the last the row's cumulative column gave, and the row
  above has not been read since either — the board's last pass, not a
  reading it later took back (a row that goes back to its comparison
  clears its votes, as it always did);
- the row above is filed, and the row's segment cell on that pass is its
  cumulative less the row above's, to the second (16242 less 14874 is
  1368 s, 22:48). A digit slipped in either column breaks that, and a row
  still being run does not satisfy it: it shows its comparison, which is
  no candidate at all, or nothing;
- the marathon total *as read on that pass* stands at the cumulative, not
  more than ten seconds short of it and not three minutes past it. The
  total at the close will not do: by then the timer may be another
  game's.

One misread pass cannot mint a row this way: two columns would have to be
misread so that they cancel, on the pass the timer says a game ended. The
first row has no row above and is never filed like this; neither is a row
whose total did not read on its one pass, nor one that finished when only
one row had been filed before a reset (one row back at its comparison is a
misreading, not a reset). The run is dated to the pass that read it. The
log says `finished in 22:48 at 4:30:42 on the board's last pass ... filed
from that pass: the board has been reset`. The race board is not touched:
an ordered event keeps the rule under *The broadcast's last pass* below,
and `last_pass_finish` returns nothing for an entry with an ordered
roster. Over the 51 captures (`audit-arcathlon.sh`) this files those three
tenth games and moves no other row.

A pass already replayed keeps its nine rows: `arcathlon-db/vod-<id>.db` is
what the replay wrote, so the VOD has to be replayed again with a build
that has the rule before `import-marathons.sh <id>` can land ten.

## Live, a marathon records nothing

The live bot does not track an Arcathlon by its rows. Its crops are drawn
for his run panes, where the names column is out of frame and a re-anchor
follows the timer; the replay's are drawn round the whole board with the
re-anchor off (see the last section). So live has one job on a marathon day,
and it is to keep out of the database: the big timer there is the event's
running total, it pauses between games and never resets, and the run state
machine reads every pause as a finish. With `follow_title = "any"` and the
Arcathlon entry in runs mode, November 2026 went in as 605 finished runs of a
game called "Arcathlon" (344 on one day, every one starting in the same
minute), 169 more under whichever row or fragment of the header a pass took
for the title ("Shadowgate", "thion 2"), and two under the Big 20's board.

Three rules, none of them configuration:

- **An event board nobody tracks suspends the timer** (`marathon::sighting`,
  `marathon::Untracked`). A pane pass is a sighting of one when the header
  carries the event's title on either line (`roster::EVENT_TITLES`, compiled
  in, not in the roster file: "arcath", "randomized", and the clipped
  "athlon"/"thlon" a crop starting inside the pane reads), when three rows
  name three different shipped games, or when the header's two lines are
  two games with no rows under them (the last two rows read as a header:
  "Rygar" over "TMNT"). Two sightings running take it up, and from then the
  frame loop feeds the state machine nothing and drops what it had open,
  exactly as under a tracked marathon. Three passes running that read as
  something else let it go: the tracked game's header, or, over two split
  rows or more, a header with a shipped game or a category on one of its
  lines ("Kid Icarus" over "Any%"), which is what a practice pane's header
  is. A pass that would otherwise say nothing counts the same way when the
  pane shows the tracked game's own LiveSplit attempt counter, a number
  within 10 under and 500 over the last one it read
  (`marathon::sighting_with_counter`): the Ninja Gaiden pane after a
  marathon often reads no header at all, and on 2026-12-14 that kept the
  board up nine minutes into an 11:48 run and over the three resets before
  it. No event board in the 226 board logs on the box shows such a number.
  While the board is up and no layout holds the lock, the layouts are
  probed once in ten seconds, not on every frame (`held_probe_waits` in
  `app.rs`), and the pane pass keeps its cadence without a lock
  (`pane_read_due`). A probe of this scene is some eleven tesseract
  calls, every crop lying over a row of times; on 2026-12-23 the live bot
  spent 10,143 s of a three-hour session probing, and the self-audit of
  the day before ran at 0.45 frames a second for nine hours and did not
  finish.
  Nothing else lets it go but the end of the broadcast. A header nothing can
  place over rows without names says nothing, because that is how this
  board reads under crops that do not fit it ("In #6 ee" for "Arcathlon
  #6", for two hours of 2026-11-16), and neither a time limit nor the timer
  going back to zero lets it go: the board has gone half an hour and more
  without a sighting, and under the live layouts the crop sits on the
  game's own segment timer for whole stretches, which restarts at every
  game (48 times inside the eleven November marathons). The cost is that
  practice after a marathon on a pane whose header reads as neither a
  shipped game nor a category is not recorded for the rest of that
  broadcast. The log says `event board ... records nothing until the board
  goes` and `event board gone`; the session's events carry both.
  Measured over the nightly self-audit's board logs
  (`NG_BOARD_LOGS=self-audit cargo test --release sightings_over_board_logs
  -- --ignored --nocapture`): on the 25 broadcasts from 2026-10-01 to 11-06
  with a board log, none a marathon, one sighting in 20,849 passes and
  nothing ever taken up; on each of the eleven November marathons, taken up
  once and standing on every pass from the one after its first sighting to
  its last, and let go before the first practice run after it finished. Two of those
  days are fixtures (`tests/fixtures/untracked/`), with every finish the
  deployed build made of the timer: all of the marathon's fall while the
  board stands, and none of the practice after it.
- **A dated event that has been run is claimed by its title alone**
  (`marathon::classify_at`). The Big 20's entry was the only board-mode one,
  two rows naming two of its games was all it asked of an untitled board,
  and Arcathlon #10 shares four games with the race: the `big20-race`
  layout took the lock on Arcathlon boards 613 times in November. From the
  day after the roster's `date` the entry is started by a title that names
  it and by nothing else. An undated file (the Arcathlon's) is never over.
- **A roster game's practice run keeps the category his pane prints.** A
  game on a roster with no category of its own was filed under
  `other_category`; with #10 on the roster that would have moved Kid Icarus
  from "Any%", where the vote had filed 43 runs, to "Other". Under `any` the
  line read under the header is the category, `other_category` only when
  none reads.

The marathon itself is landed from its VOD the night after, by the next
section's script.

## Landing a marathon by cron

Nobody has to be there for a marathon to reach the site: a replay of the
VOD tracks the board (the live bot does not), and
`scripts/import-marathons.sh` runs that replay, checks it and imports it.
It runs from cron at 05:30 (on since 2026-12-03, after it had done one
marathon end to end on the box; docs/operations.md, *The nightly marathon
import*):

1. It lists the channel's VODs whose title contains "arcathlon", oldest
   first, and skips the ones in `arcathlon-db/marathons-done.txt` and
   `marathons-failed.txt`, the 0.0 h stubs Twitch lists beside a restarted
   stream, and the broadcast still on air: it asks Twitch which archive the
   channel is recording now, because an open session in the live database
   only says so while the bot is up, and a VOD replayed while it grows
   gives a pass of five to nine rows that passes every check below. When
   Twitch cannot be asked, nothing is replayed that night. Two a night at
   most (`MARATHON_MAX`).
2. `replay-arcathlon.sh <id>` from second 0.
3. The pass has to be sane: the session closed, between five and ten rows
   (`MARATHON_MIN_ROWS`), no game twice, and `audit --dir` finding nothing
   recorded that the board's own key does not account for (`extra=0
   misfiled=0 dup=0`). A pass with no rows on which no board was ever taken
   up is a day titled Arcathlon that was not one ("Arcathlon #10 planning")
   and goes in the done list as that.
4. The live database must hold no run of its own inside the marathon, from
   its first row's start to its last row's end. The bot stands aside on an
   event board, so there is none; the days from before it did (November
   2026) are refused until their junk rows are removed, or the site would
   show each of them twice, the right rows beside the wrong ones.
5. A rehearsal on a `.backup` copy of the live database:
   `import-arcathlon.sh` with `LIVE=<copy>`, and a fingerprint of everything
   it must not touch taken before and after (every run not of this VOD's
   own import, every other session, the splits, the settings; not
   `attempt_number`, which the import renumbers in the games it lands, see
   above, and refuses to leave out of start order). Only a
   rehearsal that lands exactly the pass's rows and moves nothing else is
   followed by the import, which is checked the same way.
6. `--deploy` rebuilds the site once at the end.

Anything that fails is said once through `scripts/notify.sh`, logged in
`logs/import-marathons.log`, and listed in `marathons-failed.txt` so it is
not replayed every night; `scripts/import-marathons.sh <id>` retries it,
`--dry-run` stops after the rehearsal, and `--no-replay` takes the pass
already in `$ARCA_OUT` (after a replay by hand). It never touches a session
it did not write, and it does not remove anything the live bot recorded for
the day: the junk rows of November 2026 (the marathon's total filed as
runs, before the live bot learned to stand aside) are a separate,
deliberate DELETE, and until it is done the script refuses those days (step
4).

## The race board (Big 20)

**Placed by the roster, not the window.** The race is run in a fixed order
and the board prints it so, two rows a game (the game, its category in
brackets under it) in a window that scrolls with the last row pinned. An
event marked `ordered = true` in its roster file has every row placed by its
game's position in the list — the game at slot 2k, its category row at
2k + 1 — from the names on each pass, never from where the row sits in the
window (`Marathon::align_ordered`). Rows the names do not place take the
slot between the placed rows either side where the spacing agrees, and a
bracketed row directly under a placed game is its category row. Nothing
scrolls, nothing is superseded, and the pinned last row has one slot from
the first pass on. Before this, the pinned row moved slots with every
scroll and a nameless transition row was filed under its stale name as a
0:30 "Moon Crystal"; a transition row that never got a slot put the
arithmetic of the rows either side off by exactly its length. Until the
event is identified (a file of one event needs one row naming one of its
games) nothing is placed at all.

**The board's own spellings.** The roster's `board = [...]` list, by
position like `goals`, is what his splits print for each game: "Flintstones",
"Kid Klown", "Celeste Mario". A row is matched against both the board
spelling and the full name, the better fit winning and a tie going to the
board spelling ("World" is Parallel World's row, not the tail of Kid
Klown's name). And on an ordered board the slot itself says what a row's
run is filed under — the even slots are the games in order, the odd ones
their category rows, never filed as games whatever their name came back as
("(Any%)" read "au" and its 0:30 went in as a game before this), and
recorded whether or not it came back at all: a category row whose name
never reads still ends at the cumulative the row under it is measured
from, and left unrecorded it breaks the chain for every row below (four
games of one twenty-game run, the board showing every one) — so a
row that read as nothing any roster folds ("4ydiide Aly?" was Hydlide's)
is still filed as its game; the reading stays in the log. Before this
"Funtstones", "Kid Kiown" and "World" were filed as read.

**What the total is worth.** The total is bounded by the board: a reading
more than an hour past the largest time any cell has shown, comparisons
included, is not this clock and is ignored ("7 4:24:11" off the crop's
edge parsed as 74:24:11 on a quarter of the frames, and the monotone clock
followed it for four hours; the parser now drops a lone digit in front of
a time that has its hour, and refuses a two-digit hour past 23). The log
says when a total is ignored (`tracker-total` in `healthcheck.sh` at five
refused passes: the timer is being misread), and says once per row when a
settled, coherent cumulative has gone five passes with neither the total
nor the row above to vouch for it ("nothing vouches for it"), and again
when such a row is filed after all ("filed after N unvouched passes") — a
row said and not filed within ten minutes is a lost anchor or a wrong
total, `healthcheck.sh` raises it as `tracker-unvouched`, and the
session-close line lists the rows still unfiled.

**A first time under a watched row.** At 480p the board's "-" cells often
do not read, so a game's row carries no vote at all until its time
appears — and a first reading with a time was a baseline, "finished before
the bot looked". Under a row THIS tracker watched finish, and exceeding
it by the row's own segment, a first time is a completion to judge
instead. Crisis Force, "11:30 / 51:59" on four passes under a recorded
40:28, was never filed for this. In a tracker taken up again mid-event the
same holds under a row recorded before the restart: that row is this
run's, and a time continuing it to the second is this run's too.

**Across a drop or a restart.** A tracker rebuilt from the database alone
takes whatever a row shows on its first passes for that row's comparison,
so a game finished while the bot was away, or still settling when the drop
came, was never filed, and every row under it waited behind it. The close
at a drop made it worse: a game in progress is the row above plus a
segment growing in step with the total, which on one pass is exactly what
a game that has just finished looks like, and it was filed at whatever its
segment had reached. `scripts/audit-disrupt.sh` measures all of this: it
replays every day of the race corpus once per pass with a disruption at
that pass (a 30 s reconnect, 2 and 8 minutes offline, a crash, a SIGTERM)
and counts the passes at which one costs a row against the same day
undisturbed. Before: a two-minute drop cost a row at 749 of 15,100
passes, a crash at 627, a reconnect that kept the tracker at 24. So the
tracker is kept. When the stream goes offline it is set aside, not closed,
and carried on with when the same event's board returns (`Resume`: the
same event, a board it does not disown three passes running, a clock not
behind what it has filed); it is closed only if the board stays away for
`ASIDE_GRACE_MS` (15 minutes), when a finish on its last pass is filed. It
is saved after every pass beside the database (`<db>.marathon.json`, live
streams only), and a restarted bot carries on from it for up to
`CHECKPOINT_RESUME_MS` (30 minutes); a SIGTERM on a live stream leaves it
there and closes nothing. A carried-on tracker judges, rather than takes
for a baseline, a row at or above the runner showing a time behind the
clock that it has not filed, and once the total has stood still for 30 s
away from zero (a race clock runs without pause to the last split) a row
reading exactly that total is the final split. `audit --disrupt <kind>
--gap <s> [--only <day>] [--at <pass>]` replays one sweep, and with
`--at` prints what each replay files; `marathon::replay_disrupted` is the
model, and the run loop's `MarathonKeep` is the same thing for real.

**The hour carried down.** A cumulative reading as minutes and seconds
under a recorded row past the hour has lost its hour digit — the column is
monotone down the board — and takes the hour from the nearest recorded row
above (one more where that still leaves it short). With nothing recorded
above — a tracker started mid-run — the hour is the one that puts the
reading nearest the row's own comparison, or the row above's. On the
finish board every total read "33:41" for 4:33:41 for ten passes running.

**Filed from the row below.** At 480p the theme trades 5, 6 and 8 for each
other, so a game's cumulative can come back "1:38:25", "1:35:28", "1:35:25"
on successive passes and never twice the same — and a cumulative that never
settles is never a completion. The row under it is the transition into the
next game: half a minute long, read the same on every pass, and its
cumulative includes the game. So once a row is recorded with a settled
segment beside it, the tracker files the unrecorded row above it at the
recorded cumulative less that segment, bottom up, each recorded row
answering for the one above. The segment is the row's own column where it
agrees with the arithmetic to within two seconds (a derived value carries
two roundings), the arithmetic where the row above is recorded too and the
column disagrees. A row the tracker first saw EMPTY is filed this way, and
so is a row that arrived carrying its comparison once the runner's row has
been below it for four passes (its own column's chance to settle) — on a
comparison board every row arrives with the previous run's time, and a
game played since is told by the row under it saying it ended somewhere
else. Jaws on 2026-09-29: its cumulative read "3:52:11", "3:54:13", "3:52:12"
and never right, 11:38 in its column on every pass, the transition under it
0:30 / 3:51:41 on ten passes, Moon Crystal under that recorded clean. A row
that has settled on the very cumulative the row below derives is left to
the ordinary path, which reads the segment column beside it; one settled
somewhere else was the misreading the row below has just given the lie to.
A category row whose column went with the runner standing on the row above
it derives by the fixed transition its comparison showed. The derived
cumulative snaps to the row's own reading, or its comparison, within a
second (the board prints each time rounded, so a difference of two is out
by a second half the time), and a split he skipped (the row blank for three
passes) is not filed. The log line says "filed from the row below" and the
completion carries `backfilled`.
Measured before the rule, a full run of the twenty filed four games by the
columns alone, with the transition rows read cleanly all the way down.

**Why a row was or was not filed.** `NG_MARATHON_TRACE=<part of a row name,
or a slot number, or all>` prints, on every pass, each cumulative an
unrecorded row has voted for and every guard's answer, asked the way the
harvest asks it (settled, coherent, denied by its segment, vouched by the
total, vouched by the arithmetic, the first row watched from zero,
anchored by a finish above, ahead of the total, backed by the arithmetic,
one digit from its own comparison), with the row's baseline and whether it
sits under the runner's row with a comparison still in it. Run it under
`audit --dir` over a board log
(`boards-<vod>.jsonl` + `obs-<vod>.jsonl`): the tracker is deterministic
over its inputs, so a game that went missing in a replay can be asked why
in a second, without the replay. That loop is what found every rule above.

**Comparisons.** From the second run on, his splits carry the previous run
as the comparison, so every unrun row shows a time from the first pass — a
baseline, as on an Arcathlon board — and three rules keep a comparison from
being taken for a completion. A comparison read with and without its hour
digit ("12:28" for 1:12:28) is one baseline, kept under the reading that
has the hour, and a reading that is the baseline without its hour clears
the row's votes as the baseline does. "Just now" — a row arriving with its
time where the total stands — speaks only for a row that has never yet
shown a time: the unrun rows were on the board with their comparisons all
along, and a tracker started with the total at 51:00 filed Crisis Force's
51:59 comparison on its second pass before this. And a candidate the total
ALONE vouches for (nothing recorded above it, no settled segment agreeing
with the arithmetic) is refused when it is the row's own comparison with
one digit read wrong: the pinned last row's 5:04:57 read "4:04:57", the
clock passed 4:05 with the row's neighbour still unrun, and yesterday's
Moon Crystal was filed as today's — and today's, at 4:38:17, refused as
already recorded. A segment under half his own best for the game is a
misread, not a run: that candidate is refused and the next most voted one
is tried on the same pass, so a misreading read once more than the real
completion cannot hold the row.

**The runner's row.** A finished row and the row being run print a delta
beside their times; a comparison has nothing to differ from, so on an
ordered board the lowest row with a delta is the runner's row or a finished
row above it, and a row recorded puts him on the next game. The rows under
that row are unrun whatever their columns show: what they read feeds their
baseline (the latest settled reading, so a comparison read wrong on its
first passes is put right by the passes after) and never a completion, and
the harvest files nothing under the runner's row that carries a comparison.
Behind the previous run's pace the marathon total sweeps past the
comparisons of rows not yet reached, the arithmetic among comparisons
agrees with itself, and a comparison read wrong on its first passes looks
like a change when it reads right — on 2026-09-24, forty minutes behind,
seven rows were filed with the day before's times to the second and the
three real finishes among them refused as out of order. A row the board has
shown without a time before is exempt: on a board without comparisons a
time appearing there is a finish, and the only word on where the runner is
when no delta reads. A baseline anchors the row below only from above every
recorded cumulative, since the board's cumulatives only grow. The row moves
down the board and never up; the log says `runner on row N` and why as it
does, and the close line carries it.

**The row being run.** A finished row keeps its delta beside its times, and
the row being run has one too, so the lowest row with a delta is the row
being run only while its delta moves from pass to pass. That row gives no
vote on such a pass: what its other two cells show is not a finish (the
comparison while he is behind it; the comparison less his lead while he is
ahead — Crisis Force 10:42 / 43:45 on the row being run, filed as done with
fourteen minutes to go). The pass a game finishes on reads its final delta,
which moved, so a finish takes one pass more than it used to; the segment
from that pass is held for the close. A finish that lands on the
comparison's own cumulative to the second (Pac-Mania 5:50 at 8:22 against
5:28 at 8:22) shows as a change in the segment column alone, so the
baseline keeps its segment beside it — and a changed segment counts only
where the board's arithmetic from the row above backs it (within 2.5 s).
The comparison's own segment column misread is the other way a segment
changes: 12:59 / 1:26:37 read "12:39 1:26:37" on two passes as the total
approached 1:26:37 and was filed as the finish a minute before the real
12:57 / 1:26:33 (2026-09-28). Where nothing above anchors the arithmetic
the segment is taken at its word. Between candidates tied on votes the one
the board's arithmetic vouches for is tried first.

**The start of a run.** The board appears with the rows carrying the
previous run's times, and the first row's comparison stands just ahead of
the total — by exactly the time he has left in it. A row's first reading is
taken for a finish only when it is at or behind the clock (within 5 s); one
ahead of it is the comparison (2026-10-01: Die Hard 2:06 and Pac-Mania 6:34
filed three minutes in, the day before's times, while the real ones were
4:27 and 5:30). And a baseline settles only on the reading with the most
votes so far: a comparison read two ways ("9:31" twice, "9:11" four
times) otherwise settled on whichever pair came first, and the right
reading then looked like a change.

**A skipped split.** A split he skips keeps its comparison on the board and
then prints "-" for its times, which the reader returns as no cells at all;
the next row's segment spans both games (Monster Party skipped on
2026-09-28, Parallel World's row reading 27:10 at 2:17:45). A row blank
for three passes beside rows that have their cells anchors no arithmetic:
the row under it is measured from the first row above it that is not
blank, and a segment also agrees with the arithmetic when it is the
difference from the last row recorded. The skipped game is no run; the
spanning segment is filed as the board shows it.

**Rounding.** Every cell is rounded on its own, so a row's segment can sit
two seconds off the difference of two cumulatives and still be what the
board printed (Steel Legion 14:44 at 1:42:00 under a transition recorded
at 1:27:18). The segment column refuses a candidate only past 2.5 s; it
vouches for one, and is taken as read, only within a second, and outside
that the arithmetic's value is filed as derived.

**The broadcast's last pass.** A finish in the last minute of a broadcast has
one pass on the board and no second one coming — on 2026-09-24 Moon Crystal
finished at 4:54:30 and the stream ended within the minute — so when the
broadcast ends the tracker files the runner's row from that pass alone,
provided the row recorded above it plus the pass's segment is where the
total stood as last read (a few seconds either way). A row still being run
shows its comparison, and that sum is nowhere near the total. The log says
`filed at the broadcast's end`; the audit's replay does the same at the end
of a board log.

**The segment column's word.** The column refuses a candidate only when no
settled reading of it agrees with the arithmetic (the comparison case:
"20:34 throughout" where 16:16 was wanted). Any settled disagreement used
to refuse, and then the strongest reading did; at 480p a segment of 11:14
came back "13:14" on four passes and "12:14" on five beside twelve of
"11:14", and 11:16 came back "13:16" six times against two of "11:16" —
in both the cumulative was right on every pass and the delta column agreed
with it. Between readings tied on votes, the one the arithmetic agrees with
is the column's word: the last game's 13:14 read 13:14, 13:24, 13:14,
13:24, 13:34 beside a cumulative read the same five times, the tie went to
the larger value, and the row was still waiting when the stream dropped a
minute later. Where the column's strongest reading still disagrees,
`segment_for` waits its patience out and files the arithmetic's value,
marked derived.

**After a restart.** A rollout mid-run (three of them on 2026-09-18) hands
the new tracker a board where the games already finished are baselines,
not completions it watched, so nothing above the runner is recorded and
the next completion had only the total's three-minute window — a
cumulative read three ways in three minutes missed it. On an ordered board
a settled baseline of a row above that has never been followed by a
settled other reading, and that is behind the clock, is a finished row's
real cumulative and anchors the arithmetic for the row below (Steel Legion
14:03 against the 1:31:45 above it). Behind the clock matters: a baseline
ahead of it is the comparison of a row not yet reached, and without that
check Faria's 2:01:38 vouched for Monster Party's 2:15:10 from the day
before. The games finished between two restarts are still lost live; the
replay from second 0 is what files them.

**What the timer is worth here.** The marathon total is the timer read off
the big clock, and it is the only witness for a row nothing above it
anchors. Two things made it worth more. The clock is right-aligned and
grows LEFT with the hours: the `big20-race` timer crop that fitted "10:18.3"
cut the hour digit of "3:55:28.3" four hours in, tesseract read "155:09.3",
and the total was hours from the truth on the frames it parsed at all. Widened
to start at 320, the crop then began over the pane's corner ornament, which
tesseract read as a "7" in front of the time ("7 4:24:11", 74 hours) on a
quarter of the frames, and it ended before the hundredths; it now starts at
the first digit and ends past them (`live.toml`, `crop_x = 376`, `crop_w =
236`: on the same two minutes of footage, prefixed reads 224 to 3, parsed
frames 232 to 803). And with a marathon
in force the frame loop takes readings the timer parser declines
(`timeparse::parse_marathon_total`): a lost tenths digit with its separator
kept ("15:08:", "3:55:28."), a colon read as a point ("15.16" for 15:16 —
a total under a minute is not a reading of anything, so the point can only
have been the colon), bare digits ("1526"). The tracked game's own timer is
untouched. The board's cells get one repair of their own: a digit read as
the letter it looks like ("$:22" for 5:22, "18:S2" for 18:52) is put back
where the word has a colon and the result is time-shaped
(`board::glyph_repair`) — left as it was, "$:22" glued onto the name and
the row read as one cell, which is no reading at all; Mini Putt was filed
seventeen minutes late for it.

The Big 20 race — and his full practice runs of it, from 2026-09-17 — is
the same pane in the same place with twenty games instead of ten, and each
game as **two rows**: the game (`01 - Die Hard`) and its category in
brackets under it (`(Any% Beginner)`), which is the transition into the next
game. The board **scrolls**: LiveSplit shows a window of nine or so rows
with the last pinned, and moves it down as he plays.

A race-board broadcast is replayed like any practice day, with
`scripts/replay-big20.sh <vod_id>` and `live.toml` as deployed: the live
config carries the race roster (`assets/big20-roster.toml`), the board entry
matching the title and the race layout with its own timer net, so the replay
files one row per completed game under category `Big 20 #23 run`, exactly as
the live bot does. Land it with `scripts/import-big20.sh` (docs/big20.md).
(`replay-big20-race.sh` baked its own config, as the Arcathlon replay does;
it fell behind `live.toml` and by 2026-10-06 filed nothing, reading the race
clock with tesseract on the default layout, so it is gone.) Three things the tracker
does for this board that an Arcathlon never needed:

- **A bracketed row is a segment, not a game.** It is filed under nothing,
  but its cumulative stands, because the row under it derives its segment
  from it: Pac-Mania's 7:26 is 10:18 less the 2:52 the bracketed row
  reached. The mark is a name that starts with a bracket, or ends with one
  and has no opening bracket anywhere (OCR loses the opening one far more
  often); "SMB3 (Warpless)" carries its own and is a game.
- **Rows that scroll into view are tracked.** Rows are placed by name where
  a name anchors a slot; under the last anchor they continue positionally
  into new slots — but only where the first anchored row sits at least two
  slots below its position, one game of this board, which a fixed board
  never shows. (Continued unconditionally, the Arcathlon audit recorded a
  game never played: the pane's footer read as an eleventh row.) Rows that
  scroll off keep their slot and its record. An anchor has to keep the
  board's spacing: LiveSplit PINS the last row ("20 - Moon Crystal") at the
  foot of the window whatever scrolls above it, and its early, low slot
  would otherwise anchor the bottom of every pass and leave the games
  scrolling in above it unplaced — it is treated as a row that has moved,
  taking the next slot and leaving its stale one cleared, which is also what
  stopped a bracketed row's transition time landing there as "Moon Crystal
  finished in 0:30". And a tracker is only rebuilt on three CONSECUTIVE
  passes that disown its board: one pass in five or six on this board comes
  back with its names damaged past matching, and counted across the good
  passes between them, three such passes rebuilt the tracker every minute of
  the first live run.
- **Live, the layout locks on the board, not the timer.** The timer's digits
  sit between the decimal point and a logo with pixels to spare on neither
  side; no crop reads them without cutting a digit or taking the logo in,
  and the probe refuses both. While unlocked, and only where the
  configuration tracks some board by its rows, one layout at a time is read
  as a pane every ten seconds; a pane that classifies as a board-mode board
  twice running grants that layout the lock through the same path a timer
  does. A board-granted lock is exempt from the timer's dark/poor-quality
  unlocks, feeds the run state machine nothing, and is let go when no
  marathon is in force five minutes after the grant. `live.toml` carries
  the entry (`[[games]] name = "Big 20 #23 run", mode = "board"`) and the
  `big20-race` layout whose splits crop takes the names column in and whose timer crop is wide enough for the clock past the hour (see "What the timer is worth here"). The pane binarises differently per theme — at the deployment's
  `[splits] threshold` (150) the race board reads one to four rows a pass,
  at 100 ten, and at 100 his Ninja Gaiden pane's title reads as noise and
  the gate convicts its own board — so the board probe tries the configured
  threshold and then 100, remembers which found the board, and the pane
  pass reads at that threshold only while the lock is board-granted. The
  probe tries every threshold and keeps the reading with the most rows THAT
  HAVE NAMES (150 gives the race board eight rows off their time cells with
  no readable names; 100 gives ten, named), and it keeps running at a third
  of its cadence while the timer holds the lock, because the default crop
  lies over this board's time cells and locks on them as a timer first.
  Once the board holds the lock, the timer candidates do not compete for
  it, the layout's configured rectangles stand (no measured geometry is
  adopted), and every pane pass reads only that layout's own rectangle —
  the union of every layout's crops is what ffmpeg decodes, and the game
  screen's edge and the sprites in it bent tesseract's page analysis over
  the whole image: "2:01:07" came back "01:07" with the "2" in the name
  column, and the same rows read clean off the pane alone.
