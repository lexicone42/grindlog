# Working on grindlog with Claude

Notes for an AI assistant (or a new contributor) working in this repository.
The README explains what the bot does and how to run it; this file is about
how to change it without breaking the deployment that depends on it.

Deeper detail lives in `docs/`: [overview](docs/overview.md) (the map:
pipeline, kinds of record, glossary, reading order), [detection](docs/detection.md) (how video
becomes runs, and why each step is shaped that way),
[operations](docs/operations.md) (running the deployed bot),
[marathons](docs/marathons.md) (the ten-game days and their own tooling),
[big20](docs/big20.md) (the race he ran on 2026-10-10, Big 20 #23, and the
practice days before it), [install](docs/install.md) (ffmpeg and tesseract,
including without root), [minimal](docs/minimal.md) (developing in a
sandboxed `min` session from `minimal.toml`, and what stays on the host).

## What this is

A Rust bot that watches a Twitch stream, reads the streamer's LiveSplit
timer off the video, logs every attempt to SQLite and publishes a records
site. One binary, `ngtwitchtimer`, with subcommands (`run`, `calibrate`,
`locate`, `pane`, `report`, `glyphs`, `audit`). The reference deployment follows one
streamer around the clock and is the thing every change here ends up running
against.

Layout of `src/`:

- `app.rs` — the run loop: capture, layout probe/lock/re-anchor, timer read,
  splits and counter reads, state machine, database, chat, observation log;
  `lock.rs` — the layout lock as a state machine (probing, held by the
  timer, held by the board) and the judges that let it go.
- `gread.rs` — the geometry-free timer reader and finder (weights
  `assets/timer_ocr_any.json`): glyphs cut by their own ink, no slots, and
  a scan of the capture for the tallest band that reads as a time, offered
  as layout "found" when no configured crop reads;
  `glyph.rs` — the purpose-built timer reader (templates in
  `assets/glyphs.json`); `ocr.rs` — preprocessing and the tesseract engines.
- `state.rs` — the run state machine; `sanity.rs` — the smoothed clock;
  `counter.rs` — which attempt number to believe; `splits.rs` — per-act
  splits by change against the comparison column; `timeparse.rs` — timer
  text to milliseconds.
- `board.rs` — the pane read as a board (title, rows, time cells) and which
  game a title files under; `marathon.rs` — a board whose rows are ten
  different games, tracked by which of them have completed rather than by
  the timer (`[[games]] mode = "board"`); `roster.rs` — which of an event's
  ten games a row's OCR-read name is; `audit.rs` — the harness that scores a
  replayed marathon against the key its own board derives (`audit`;
  `NG_MARATHON_TRACE` prints every guard's answer per row).
- `identity.rs` — the gate that decides whether the pane is timing the
  tracked game or another (header, category, counter, rows), which is what
  files a foreign run under its own game or drops one nothing names;
  `known.rs` — the games a damaged header may be read as under
  `follow_title = "any"` (the rosters, `assets/games.toml`, the database's
  well-evidenced names) and the matching that places a clipped reading;
  `locate.rs` — finding the pane in a frame (`locate`); `pane.rs` — what a
  pane pass reads, per layout and threshold (`pane`, `--dump-fixture`).
- `capture.rs` / `twitch_hls.rs` — stream and VOD decoding via ffmpeg;
  `config.rs` — the TOML config (every field documented in
  `config.example.toml`); `db.rs`, `stats.rs`, `report.rs` — persistence and
  the site's JSON; `chat.rs` — Twitch chat.

## Ground rules

- **Rust only.** No Python in the toolchain or the scripts. Scripts may use
  bash, sqlite3, curl, jq, flock and the AWS CLI. Ad-hoc analysis in a
  scratch directory is fine; nothing committed depends on it.
- **Never push to `main`.** Branch, `gh pr create`, wait for CI, then
  `gh pr merge --squash --delete-branch`. Branch protection requires the CI
  check and linear history.
- **CI denies warnings.** Before pushing, run what CI runs:
  `cargo fmt --all`, `cargo clippy --release --all-targets -- -D warnings`,
  `cargo test --release`, and `for f in scripts/*.sh; do bash -n "$f"; done`.
  On the reference box run them in a worktree or with `CARGO_TARGET_DIR`
  set: `cargo test --release` in the deployed checkout rebuilds
  `target/release/ngtwitchtimer` without in-process OCR (an integration
  test needs the binary), and the supervisor's next restart then dies on
  "cannot execute tesseract" until `scripts/build-release.sh` is run again.
- **`live.toml` is tracked** and read by the deployed binary, the site
  importer and the backfill workers. Config parsing rejects unknown fields,
  so a new field must ship in the binary first (`scripts/rollout.sh`) and be
  enabled in `live.toml` in a second PR and rollout. The reverse order
  crash-loops the live bot on its next restart.
- **Deploy with `scripts/rollout.sh`**, never by hand: it builds from a
  clean `main`, runs the tests and a two-minute smoke replay, waits for the
  live bot to be between runs, and restarts it under its supervisor. Check
  `logs/live.log` afterwards for the new session and its startup lines.
- **Tests carry the behaviour.** The state machine, parser, counter tracker,
  geometry and glyph reader are unit-tested (`tests/fixtures/glyph` holds
  real crops); `config.example.toml` and `live.toml` are parsed by a test,
  and every commented-out `# field = value` in the example is switched on
  and must validate. So in `config.example.toml` a comment line that starts
  with `# word = ` is read as a field: write prose comments so they don't
  look like one. Add a test with any behaviour change.

## How to test a change safely

Validate on recorded footage before the live stream ever sees it:

1. `scripts/replay-window.sh <config> <vod_id> <start_secs> <dur_secs>`
   replays a window of a Twitch VOD with a given binary and config and
   prints capture metrics (frames parsed, runs, run numbers against the
   streamer's own counter span, lock events). Compare a candidate build
   against the current one on the same windows; pick windows that contain
   the thing you changed (scene switches for probing, the NES-styled theme
   for legibility, a stretch with no timer for cost). A local recording
   works in place of the VOD id: the reference box keeps pinned windows
   under `vods/windows/<label>-<vod>-<start>.mp4` (ignored by git), which
   replay identically to the stream and survive Twitch's VOD expiry.
2. `[debug] obs_log` writes one JSON line per frame (OCR text, parsed value,
   smoothed clock, phase, events, layout offset, which reader read it).
   `scripts/obs-diff.sh <a.jsonl> <b.jsonl>` joins two logs of the same
   window on the frame number and lists where OCR text, parsed value,
   phase, offset or events differ; that diff explains most regressions.
3. `scripts/obs-accuracy.sh <obs.jsonl>` is the label-free accuracy check
   that needs no ground truth: between consecutive frames of a running
   timer the reading must advance by the frame interval; a jump beyond
   ±60 ms is a misread. It excludes resets, the frozen timer after a
   finish, values under 10 s and the frames after a lock, reports the rate
   per reader and prints the worst frames with their neighbours.
4. Only then `scripts/rollout.sh`.

**Marathon days are a different scene and a different tracker**, with their
own replay, import and audit — see [docs/marathons.md](docs/marathons.md).
Three rules that must not be got wrong:

- `scripts/replay-arcathlon.sh <vod_id>` starts at **second 0**. A row
  already carrying its time when the board first appears was finished
  before the bot looked, and is not recorded. Game 1 is not lost to that
  rule in a replay from second 0: its baked config sets `[layout_search]
  board_probe_min_rows = 1` so the board is taken up on its first row (the
  default, 3, is what live runs, and `live.toml` does not set it), and a
  session whose clock has run from zero files the rows it first reads late
  (`Marathon::watched_from`; docs/marathons.md). Started later, the rule
  holds as it did.
- Land them with `scripts/import-arcathlon.sh`, **never `import-vod.sh`** —
  that one replaces a broadcast *day*, and he runs Ninja Gaiden in the
  morning and a marathon in the afternoon of the same one. Rehearse with
  `LIVE=<a copy>` first; doing so is what caught an import that would have
  deleted 1888 Ninja Gaiden runs.
- **Live records nothing on a marathon board, on purpose.** Its timer is the
  event's total and every pause reads as a finish (776 junk rows in November
  2026), so a pane that sights an event board (`marathon::sighting`: the
  header's title, three rows naming three shipped games, or two games as
  the header) suspends the timer until the board goes. The marathon lands
  the night after through `scripts/import-marathons.sh` (in cron at 05:30 since 2026-12-03:
  replay, sanity, audit, a rehearsal on a copy with before/after counts,
  then the import). A new event needs its roster in
  `assets/arcathlon-rosters.toml` and a rebuild, or its rows are filed as
  read; a new title wording needs a fragment in `roster::EVENT_TITLES`.
- Run `scripts/audit-arcathlon.sh` before and after any change to
  `marathon.rs`, `roster.rs`, `signature.rs` or the gate in `sanity.rs`,
  and diff the `REC`, `BAD` and `SUM` lines. Run `scripts/audit-race.sh` too: it
  replays every Big 20 day captured so far (live logs and VOD replays, the
  corpus under `race-audit/`) and fails on any row that moved against
  `race-audit/expected.txt`; read the diff, and `--update` only when the
  new answer is the better one. Two rules that mended one day's log each
  cost rows on other days, and only this comparison said so. And
  `scripts/audit-disrupt.sh`: the same corpus with a stream drop or a
  restart at every pass, held to `race-audit/disrupt-expected.txt` (a day
  that got worse fails); it takes about half an hour.
  `tests/fixtures/race/` holds two whole practice days that CI replays. For a race board (the Big 20),
  `NG_MARATHON_TRACE=<row name|slot|all> ngtwitchtimer --config live.toml
  audit --dir <dir with boards-<vod>.jsonl and obs-<vod>.jsonl>` replays the
  tracker over a board log in a second and says, per pass, which guard
  refused each row — see docs/marathons.md. It takes about a second over
  all 38 captures. Its denominator hides its own misses: a clipped row is
  filed as "never settled" and dropped from the count, so a broadcast that
  lost a game can still print `9/9`. The `SUM` line's `unread=N` counts those rows where a
  roster names them and nothing was recorded, and the nightly import logs it.

The unit tests run without ffmpeg or tesseract. Anything that needs video
needs `ffmpeg`; anything that reads splits, the counter or a fallback timer
frame needs `tesseract` (see [docs/install.md](docs/install.md)). A clean
build needs `cmake` and a C compiler: the TLS library behind the chat
client (aws-lc, through rustls) compiles from source once per target dir.

## Operating facts

- The live bot runs supervised (`scripts/run-live.sh`, in a tmux session on
  the bot's own tmux server: `scripts/start-supervisor.sh`, socket
  `grindlog`, so a plain `tmux attach` never lands in it) and logs to
  `logs/live.log`; observations go to `obs-live.jsonl`. `kill` (SIGTERM) is
  a clean stop; the supervisor restarts it; `tmux -L grindlog attach -t
  ngtimer` watches it. The schedule lives in `scripts/crontab.example` (a
  reboot line that restarts the supervisor, the site deploys, the nightly
  `backup-db.sh`, the ten-minute `healthcheck.sh` and the 23:58
  `daily-summary.sh`); `scripts/install-cron.sh` installs it idempotently.
  The 04:30 `self-audit.sh` replays yesterday's broadcast on the deployed
  build and reports what live missed, misnamed or invented
  (`logs/self-audit.log`; docs/operations.md, *The nightly self-audit*);
  it imports only when told to.
  Backups land in `backups/` (ignored by git), 30 days kept.
- Monitoring writes to `logs/health.log` and `logs/summary.log`; it only
  leaves the box when `NG_ALERT_URL` (ntfy topic or Discord webhook) or
  `NG_ALERT_MAIL` is set at the top of the owner's crontab. Those values are
  secrets and never go in the tracked example. `scripts/healthcheck.sh -v`
  shows every signal's state on demand.
- tesseract must run with `OMP_THREAD_LIMIT=1`; the binary re-execs itself
  with it set, and the scripts export it. Several tesseract workers on one
  box otherwise spin-wait each other to a crawl.
- The backfill (`scripts/backfill-vods.sh`) analyses whole VODs into
  per-VOD databases under `backfill-db/`; `scripts/import-when-done.sh`
  imports each finished one into the live database and redeploys the site.
  It treats any per-VOD database with a closed session as finished, so
  re-run VODs through `scripts/rebackfill.sh`, which archives the old
  passes and strips the ids from `backfill-db/imported.txt` before it
  launches the chains; by hand, do those two steps first. `import-vod.sh`
  refuses to replace a day with a thinner pass (under 90% of the runs or
  numbered runs); `--force` is for days whose earlier rows were phantom
  fragments. `scripts/list-vods.sh <channel> --game "ninja gaiden"` gives
  the ids with dates.
- The site (`site/template.html` + `report --json`) is one self-contained
  page, plus a page per event, per game, and the Big 20 pages under
  `site/big20/` (the prep page, the results page once the race date has passed, the runs grid and a page per full run), all rendered by `scripts/build-site.sh`; `scripts/deploy-site.sh`
  uploads them from an explicit page list — a new kind of page has to be
  added there or it silently never ships. Its generated directories are emptied on each
  build, and orphaned pages in the bucket (a renamed game's) are listed on
  every deploy and deleted only with `NG_PRUNE_PAGES=1`, from the list of pages the last complete build wrote
  (`site/generated-pages.txt`), never from the directories (`deploy-site.sh
  --prune-only` for the list alone; docs/operations.md). A single uncaught JavaScript error blanks the whole page, so
  check it in a browser after touching the template.
- The same build writes the machine-readable feed (`site/api/v1/`, see the
  README's *Machine-readable data*, fields in site/static/api/v1/README.md): `latest.json` comes from
  `scripts/api-latest.jq`, `summary`/`report`/`index` from `jq` in
  `build-site.sh`, and the per-day feed (`days/<day>.json`, `history.json`,
  `schema.json`, `manifest.json`) from `report --api-dir` in `src/api.rs`,
  whose structs are the contract: the schema is generated from them, and a
  closed day's bytes must not change between builds unless its rows did
  (no timestamps in day files, sorted rows; the tests check it). Within
  `/api/v1/` only add fields; a change of meaning is a new version path. The
  feed and the page now DO name the channel — the owner asked for a link to
  the stream in the live panel on 2026-09-09, so `channel` is in the report
  and the page links it. That was his call to make and he made it; it is
  still not a default to flip for anyone else's deployment. What stays off
  is `game.public_vod_links`, which publishes a deep link to the moment of
  every individual run: naming the channel and timestamping every attempt
  he has ever made are different disclosures, and they are deliberately not
  wired to the same switch.
- The board reader (`src/board.rs`) runs on every pane pass, and it is no
  longer a shadow: under `game.follow_title = "track"` or `"any"` (live runs
  `"any"`) the title it reads decides which game a run the identity gate
  convicted is filed under (`identity.rs`, `TitleVote`, and a runs-mode
  `[[games]]` entry pinning a spelling: `board::runs_alias_for`), and a
  `mode = "board"` entry is tracked from its rows (`marathon.rs`). What is
  still shadow is its report, and only under `"log"`
  (`board::Snapshot::wanted`): `layout snapshot:` lines and `layout`
  session events, one per distinct board, naming the `[[games]]` alias or
  the title it would file the board under, changing nothing recorded; the
  live bot writes none. Its fixtures (`tests/fixtures/board/`) are real
  panes with ground truth; a change to the reader must keep them passing.
  `build-site.sh` strips only the `title` events from the page's copy of
  the report; `layout` events stay (a handful per session).
- A board-tracked event (the Big 20) survives a drop or a restart: the
  tracker is saved after every pass to `ninja-gaiden.db.marathon.json`
  (ignored by git) and carried on with by the next bot, and a stream that
  goes offline sets it aside for 15 minutes rather than closing it. So a
  restart mid-race costs nothing, but a rollout mid-race is still not
  something to do on purpose. See docs/marathons.md, *Across a drop or a
  restart*.
- `pkill -f`/`pgrep -f` patterns must not appear literally in the same
  command line (`ngtwitchtimer --config live.toml ru[n]`), or they match the
  shell running them.
- Read `logs/live.log` with `grep -a`. The 2026-11-27 reboot left a run of
  NUL bytes in it, and GNU grep (the one cron finds) then calls the file
  binary and silently drops every line after them; `-c` and `-q` still
  answer, which hides it.

## Game names

Under `follow_title = "any"` a header is filed under a name from a
dictionary damage cannot add to (`src/known.rs`; docs/detection.md, *The
dictionary of known games*). Three rules:

- A game he starts playing that the pane reads badly, whose name has no
  word of four letters, or whose name is the tail of a known one, gets a
  `[[game]]` block in `assets/games.toml` with its categories. The file is
  compiled in: it ships with a rollout, and needs no `live.toml` change.
- A change to `known.rs` or to the vote in `identity.rs` is replayed over
  board logs before it is believed: `NG_BOARDS=<boards-*.jsonl>
  NG_BOARDS_READS=1 cargo test --release replays_the_title_vote --
  --ignored --nocapture` prints what every header was named, with and
  without the dictionary, in a second. Read the list for a header placed
  on the wrong game. How often a game nobody listed would be is pinned by
  `a_name_taken_out_of_the_dictionary_is_seldom_placed_on_another`.
- Never widen the snap to "every name the database holds": that is what
  it was, and a damaged name filed once became a spelling every later
  header was measured against. A database name gets in on evidence and
  only when no known name could be what it is a damaged reading of
  (`Known::admit`, `Known::resembles`); loosen that and a misread with
  one finish is a name read whole ever after.

## The glyph reader

A learned reader can sit in front of it: `[timer] reader = "cnn"` reads the
timer with the net in `src/cnn.rs` (weights `assets/timer_ocr.json`, trained by
the sibling `../timer-ocr` project from the streamer's VODs; `src/cnn.rs` is a
copy of its `net.rs` and `tiles.rs`), and the glyph reader and tesseract take
only what it declines. See docs/detection.md, *Reading the timer with a
learned net*.

The timer is read by templates harvested from the streamer's own footage
(`assets/glyphs.json`), with tesseract for the frames it declines. The
session-close line in the log reports `glyph reader N read / M declined`;
a window of mostly declines logs a warning that the templates do not cover
what is on screen (a new theme or font). Retraining is documented in the
docs/detection.md under *Reading the timer with templates*; the corpus must come from
a replay with `reader = "tesseract"`, because templates are labelled by
tesseract's readings and frames the glyph reader read are skipped.

## Things that looked like bugs and were not

- tesseract reads the small hundredths pair systematically wrong on some
  themes ("11" as "14", "77" as "71"). A disagreement between the glyph
  reader and tesseract is not evidence against the glyph reader; look at
  the pixels.
- The layout's crop rests anywhere within a few pixels of its anchor; where
  it settles is path-dependent and harmless for the glyph reader.
- The health line's "layout events" count includes the once-a-minute title
  reads, not just re-anchors.
- The attempt counter is static text: a misread repeats identically frame
  after frame, so "seen N times" proves nothing. `counter.rs` is what
  decides.
