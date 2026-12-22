# Operations

Running the deployed bot: the scripts, the schedule, and the things that
have bitten before.


| script | purpose |
|---|---|
| `scripts/build-release.sh` | build `target/release/ngtwitchtimer`, with the in-process OCR engine when the `~/.local/opt/ocr-dev` toolchain is staged (see Requirements), else the CLI engine |
| `scripts/start-supervisor.sh` | start `run-live.sh` in tmux on the bot's own server (socket `grindlog`), where `tmux attach` never lands; idempotent, and retires a session left on the default server by an older crontab (bot and all, so between runs). A grindlog `ngtimer` session with no `run-live.sh` in it is left alone: tmux refuses the duplicate and the script says `NOT started` and exits 1 (it used to say `started`); look at it, then `tmux -L grindlog kill-session -t ngtimer` and run it again. Watch with `tmux -L grindlog attach -t ngtimer` |
| `scripts/run-live.sh` | supervise the live bot (restart on exit, log rotation, `logs/live.log`); started by `start-supervisor.sh` |
| `scripts/rollout.sh [--allow-dirty] [--smoke-vod <id>\|<window.mp4>]` | ship a build to the live bot: refuses unless on `main` with a clean tree, builds (`build-release.sh`), runs the tests, smoke-replays two minutes of Ninja Gaiden footage (second 2400 of its VOD) and refuses unless the timer read ≥80%, waits (up to an hour) for the bot to be between runs or offline, SIGTERMs it so the `run-live.sh` supervisor restarts it on the new binary (refuses if no supervisor is running), and confirms the new process came up. The smoke footage is the pinned window `vods/windows/a26-2857064807-2000.mp4` (ignored by git, so copy it to a new box), which never expires; only without that file does it fall back to the newest VOD session holding tracked-game runs, and those age out of Twitch after about 60 days. `--smoke-vod` takes an id or a file `replay-window.sh` takes, but a file only works when it covers seconds 2400–3240 of its VOD (the smoke's two minutes from 2400 and the twelve the replay plays past them); among the pinned Ninja Gaiden windows only `a26` does |
| `scripts/replay-window.sh <cfg> <vod_id>\|<window.mp4> <start_secs> <dur_secs> [binary] [label]` | replay one window of a VOD and score the capture against the runner's own attempt counter (runs found, run numbers, lock events); run it with the old and the new binary before trusting any OCR or detection change. An existing `.mp4`/`.mkv` in place of the id replays a local recording (`source = "file"`); a file named `<label>-<vod>-<start>.mp4` is taken to begin at second `<start>` of its VOD, so the start is still given on the VOD's timeline, and its runs are dated from a placeholder epoch so the window count works. Like `replay-big20.sh` it refuses a generated config that still names the live database (and gives one with no `path` line its own) |
| `scripts/obs-accuracy.sh <obs.jsonl>` | the label-free misread check over an observation log: consecutive running frames must advance by one frame interval within ±60 ms (`TOL_MS`); resets, frozen timers, values under 10 s, event frames and the frames after a lock are excluded and counted by reason. Prints the rate per pair and per frame, per reader, and the worst frames with the readings around them |
| `scripts/obs-diff.sh [-q] <a.jsonl> <b.jsonl>` | join two observation logs of the same window on the frame number and list the frames where OCR text, parsed value, phase, layout offset or events differ; summary line first, exit status like `diff`. Warns when the logs are not frame-aligned |
| `scripts/backfill-vods.sh <vod_id>...` | analyze Twitch VODs one after another straight from Twitch (no download), one database each in `backfill-db/vod-<id>.db` with its obs log in `backfill-logs/`; run several chains in parallel. It writes its own config per VOD with the reference deployment baked in (channel, acts, 480p30, 2 fps, the learned reader as live, `min_final_ms` and `illegible_reset_count = 360` as live, the AppImage `tessdata_path`), so edit the heredoc for another streamer. It is deliberately not derived from `live.toml`: under `follow_title = "any"` a pass would hold every game and `import-vod.sh` would then replace the Big 20 and marathon rows of the day. Only the two Ninja Gaiden layouts (`ng-theme`, `arcathlon-ng`) are copied from `live.toml` at run time, and it refuses to start without them; anything else live changes in how it reads Ninja Gaiden has to be ported to the heredoc by hand (2026-12-16 it had drifted to the glyph reader, the default reset count and no marathon-scene layout). Workers run under `nice`; a rerun replaces an earlier pass over the same VOD |
| `scripts/replay-arcathlon.sh <vod_id>...` | replay marathon broadcasts, one database each in `arcathlon-db/vod-<id>.db` beside its board log, obs log and bot log; run several chains in parallel. It writes its own config per VOD — the marathon total as the timer (its own crop and threshold, the offset search off, tesseract rather than the glyph templates), the pane crop raised to include the title row, and the `[[games]]` entry in `mode = "board"` — so every completed row lands as a run of its own game under category `Arcathlon`, and the base `[game]` is title-gated so the timer records nothing. `ARCA_OUT`, `ARCA_FPS`, `ARCA_BIN`, `ARCA_START` and `ARCA_NICE` override the output directory, frame rate, binary, starting second and worker priority; a rerun replaces an earlier pass. Start it at second 0: a row already carrying its time when the board first comes into view is not recorded |
| `scripts/audit-arcathlon.sh` | check every replayed marathon broadcast against the answer key its own board derives — over a whole broadcast the row he plays changes exactly once and no other row changes at all, so the board says which of the event's ten games he played and in what time, with no video, no timer, no title and no key read off the stream by hand. Replays each board log through the tracker's own decision sequence (`ngtwitchtimer audit`, `src/audit.rs`) and prints per broadcast: the roster its rows identify, every row with the first and last value it settled on, and the differences in both directions — a game played and not recorded, a run recorded the board does not account for, a run filed under a game the board gave to another row, and two runs of one broadcast under one name (which an event of ten distinct games can never have). Run it before and after a change and diff the `REC`, `BAD` and `SUM` lines; also runs as `ARCATHLON_DB=arcathlon-db cargo test --release replays_every_captured -- --ignored --nocapture`. `ARCA_OUT`, `ARCA_BIN`, `ARCA_ROSTER` override the capture directory, binary and roster file. The key is OCR like the thing it checks and disagrees with the hand-read keys in one known place (2827296024's Astyanax, where the hand-read key is right) |
| `scripts/import-vod.sh <vod_id> [--deploy] [--force]` | replace one broadcast day in the live database from its completed VOD database (refuses a VOD whose sessions are not all closed); one transaction, safe while the bot is running, held under the site build's lock (`.build-site.lock`, up to 120 s) so it cannot commit in the middle of a feed build; normalises finished runs' final-act split to the finish time, renumbers attempts chronologically and runs `fill-run-numbers.sh`. It replaces only the day's runs in the (game, category) pairs the pass holds, and never deletes an open session. Before replacing it compares the incoming pass with the rows it would replace (runs and numbered runs of those days in those pairs; the session span is printed for the whole day) and refuses with exit 3 when the new pass holds under 90% of either count, so a pass that died partway cannot overwrite a fuller day; `--force` replaces anyway. Against the real database it refuses with exit 2 while a session there is open on or before the last day the VOD covers (the bot capturing that day; `import-when-done.sh` retries). `LIVE=copy.db` targets another database for a dry run, where an open session is only the moment of the copy and does not block; `--deploy` is then skipped with a line saying so, since `deploy-site.sh` builds from `ninja-gaiden.db` |
| `scripts/import-arcathlon.sh <vod_id>... [--deploy]` | import a marathon broadcast's games from its `arcathlon-db/vod-<id>.db` into the live database. Unlike `import-vod.sh` this is **additive and scoped to the VOD**, never to the day: he has run Ninja Gaiden in the morning and a marathon the same afternoon (2026-07-23, two VODs), so replacing the day would delete the morning's runs. It removes only what an earlier import of this same VOD left — matched on the session's `vod_id` — then inserts that VOD's session and one run per completed board row, each under the game the board named and category `Arcathlon`. One transaction per VOD, safe while the bot is running, idempotent on a re-run. Afterwards it re-counts the day's runs of other categories and stops if any went missing. `LIVE=copy.db` rehearses against a copy (and skips `--deploy`, which would publish the real database) |
| `scripts/replay-big20.sh <vod_id>` (practice days and full runs on the race board alike) / `import-big20.sh <vod_id>... [--replace-live] [--deploy]` | the Big 20 pipeline, documented in [big20.md](big20.md) and [marathons.md](marathons.md#the-race-board-big-20): replay a practice day from second 0 into `big20-db/vod-<id>.db` with the live config (`BIG20_OUT`, `BIG20_BIN`, `BIG20_CFG`), the race board alone with a board-only config (`RACE_OUT`), and import a VOD's practice runs and full-run rows additively (`--replace-live` lets the replay's pass win over what the live bot captured in the VOD's span — the mid-run restarts and misreads it repairs). Rehearse with `LIVE=copy.db` first |
| `scripts/after-broadcast.sh [--rollout] [--now] [--out <dir>] [--dry-run]` | the evening after a practice run, detached: waits for the live session to close (not for the run to end: he practises for hours after it), rolls `main` out with `--rollout`, then waits for the day's VOD to be listed and to stop growing before replaying it with `replay-big20.sh` into `--out` (default `big20-db-<date>`), and prints the `import-big20.sh --replace-live --deploy` line to land it, or, when the replay did not finish (`replay-big20.sh` exits 1), says so and exits 1 |
| `scripts/deploy-site.sh --infra` | also updates the CloudFormation stack from `infra/site-stack.yml` (parameters reused). The stack holds the bucket, the certificate, the DNS alias and the distribution, whose viewer-request function serves `<dir>/index.html` for a directory URL with or without its slash (`/big20`, `/big20/`), so a shared address works without the file name |
| `scripts/deploy-site.sh --prune-only` | lists the orphaned generated pages in the bucket against `site/generated-pages.txt`, the pages the last complete build produced (no build, no upload; `build-site.sh` writes that list in one rename at its end, under its lock, so a deploy never prunes from a tree another build is refilling): keys shaped `game/<slug>/index.html`, `arcathlon/…`, `rando/…` and `big20/runs/<day>/index.html` that the build did not produce, such as a renamed game's old page. Every deploy prints the same list ("prune (dry run): would delete …"); deletion happens only with `NG_PRUNE_PAGES=1` in the environment (the crontab's top, like `NG_ALERT_URL`), and is refused, with a `!!!` line, when there is no page list, the bucket cannot be listed, a prefix has no page in the list, or more than half its pages and over 20 would go (`NG_PRUNE_FORCE=1` overrides). A dry run never prints `!!!` (healthcheck.sh would call the deploy failed): it says on a plain line what a live run would refuse, and prints the whole list anyway. Nothing outside those prefixes, `api/` included, is ever considered. `build-site.sh` empties the generated page directories before each build, so the local tree holds only current pages |
| `scripts/identity-report.sh` | what the identity gate decided, session by session, from the health events |
| `scripts/import-when-done.sh <vod_id>...` | detached: import each VOD as its chain finishes and redeploy the site. A VOD the import gate refuses is left unmarked and reported; it is retried only when its database changes, and the final line names the refused ids (exit 3) |
| `scripts/list-vods.sh <channel> [--game <substring>]` / `list-vods.sh <channel> --live` | list a channel's archived VODs newest first (`id  date  hours  title`) from Twitch's GraphQL endpoint with `curl` + `jq`, so a backfill can be assembled without guessing ids; `--game` filters titles case-insensitively; falls back to `yt-dlp` (no dates) when GraphQL declines. `TWITCH_CLIENT_ID` overrides the web client-id; `--live` prints only the id of the VOD being recorded right now (nothing when offline), which the self-audit and the archiver skip |
| `scripts/rebackfill.sh [--chains N] [--label L] [--dry-run] <vod_id>...` | re-run VODs safely: archives their earlier passes to `backfill-db/rerun-<stamp>/` and `backfill-logs/rerun-<stamp>/`, strips the ids from `backfill-db/imported.txt`, then launches N detached `backfill-vods.sh` chains and one `import-when-done.sh` over the ids. Refuses ids a running chain or worker is already processing |
| `scripts/merge-backfill.sh [--swap]` | full chronological rebuild into `ninja-gaiden-merged.db` from every completed VOD database, plus live-tracked sessions on days no VOD covers (settings copied from the live db, run numbers filled); `--swap` moves it into place and keeps the old database as `ninja-gaiden-pre-merge-<timestamp>.db`. The rebuild is **lossy**: it drops every marathon and Big 20 import (the `source = 'vod'` sessions not in `backfill-db/`), other games' live runs on VOD-covered days and all VOD ids, so `--swap` refuses unless `NG_MERGE_SWAP_LOSSY=1` is set, and refuses while the bot or its supervisor runs (stop the supervisor: it restarts the bot). Land days with `import-vod.sh` instead |
| `scripts/fill-run-numbers.sh [db]` | clear a LiveSplit run number that falls outside its two agreeing neighbours (a misread), then infer missing numbers where the arithmetic between known neighbours is unambiguous; safe to run while the bot is writing the database; reports `outliers_cleared`, `filled`, `coverage` |
| `scripts/build-site.sh [cfg]` / `deploy-site.sh [--infra]` / `deploy-if-live.sh` | `build-site.sh` bakes `report --json` into `site/index.html` under a lock (two builds overlap in normal operation), merging the WR and lifetime PB from speedrun.com when reachable (`curl` + `jq`; the game/category/user ids are hardcoded at its top; layout-read values win) and validating the JSON with `jq`. `deploy-site.sh` runs `fill-run-numbers.sh` on the live database, builds, uploads to S3 and invalidates CloudFront (`aws` CLI; `--infra` also deploys `infra/site-stack.yml`). `deploy-if-live.sh` is for a ten-minute cron and deploys while an `hls` session is open, once more on the first tick after one closes (within 20 minutes of the close), and on any tick that finds a run filed since its last deploy, so the last game of a day reaches the site then rather than at the nightly deploy, including a race final filed when a tracker set aside at the stream's end is closed 15 minutes later; the newest close and run id it has deployed are kept in `logs/deploy-if-live.last-close`, and `DB=`, `DEPLOY=`, `STATE=` and `NOW_MS=` override its inputs for a dry run |
| `scripts/backup-db.sh [db]` | nightly snapshot of the live database through sqlite's online `.backup` (safe while the bot writes), gzipped into `backups/`, 30 days kept; with `NG_BACKUP_S3=s3://bucket/prefix` also copied there (the public site bucket is refused) |
| `scripts/healthcheck.sh [-v]` | dead-man check for a ten-minute cron: the tmux supervisor exists with `run-live.sh` alive in it, exactly one live bot process, the clock within a minute of the site's server (a reboot without a time daemon; deploys then fail to sign), no crash loop (at most 3 starts in 30 minutes), the observation log still grows while a live session is open, an offline poll within 35 minutes inside `active_hours`, over 5 GB of disk, the database readable, and the last deploy (`logs/deploy.log`, entries start with `=== <time> deploy start`) reached its `live:` line and printed no `!!!` line (the per-day feed not built) when it started within the last 20 minutes. Each failing signal alerts once an hour and once more as an all-clear on recovery (state in `logs/health-state/`, record in `logs/health.log`); `-v` prints every signal. Always exits 0 | Since 2026-09-17 it also reads the deploy's failure text (a deploy that dies in seconds leaves neither `!!!` nor `live:`), counts board-tracker rebuilds in the last hour (three is churn), flags a marathon in force with no completion for an hour, raises `tracker-unvouched` for a row the board shows finished that nothing has vouched for in ten minutes (the tracker's "nothing vouches for it" line with no "filed after" since) and `tracker-total` when the marathon total has been refused as beyond the board on five passes (the timer misread); since 2026-09-24 `tracker-runner` when the runner's row on an ordered board (the tracker's `runner on row N` line) has not moved in 45 minutes with the run in force, and `tracker-echo` when two or more of the day's board rows carry the previous run's time to the second (the tracker's own `is the previous run's time to the second` warning, one row at a time); it also fetches the public page while a session is open to catch one over 30 minutes old (counted from the later of its build and the session's start, so the nightly page does not alarm in the minutes before the first deploy after going live, as it did 43 times) — the page's address is the last `live:` line a deploy wrote. Since 2026-11-30 `deploy-failing` counts the deploys in a row that failed since the last one that reached `live:`, over the whole of `logs/deploy.log`, and alerts at two: the 20-minute `deploy` signal fired once while every deploy of 2026-11-19..25 died on `SignatureDoesNotMatch` (906 lines). The scripts that read `logs/live.log` use `grep -a`: NUL bytes from the 2026-11-27 reboot make GNU grep call it binary and drop every line after them ("binary file matches"). `recording-idle` alerts when a session open two hours has filed nothing while a timer is running, or three hours with another game's title on the pane. A marathon board nobody tracks by its rows (an Arcathlon) is the one silence that is meant, and since 2026-12-03 the signal reads it from the session's own log lines (`event board …: a marathon nothing here tracks by its rows` and `event board gone; the timer records again`, only those since the session opened): while the last of them has the board up it is ok and says since when (`a marathon board has suspended recording since 10:25`), once the board has gone the two and three hours count from that moment, and a board up for over six hours alerts as a sighting that never let go. It had alerted on each Arcathlon day of 2026-12-01..03. `NG_NOW=<epoch seconds>` sets the moment the log and database signals are measured against (the active-hours test, the clock check, the process and site signals and the stamp in `health.log` still read the real box), which is how the test in `tests/site_scripts.rs` drives it and how a past day is replayed over copies of the log and the database.
| `scripts/daily-summary.sh [YYYY-MM-DD]` | one plain-text block for a day (default today): attempts, finishes and the best time with its LiveSplit run number, the rows filed under every other game and category (most first; on a day without a Ninja Gaiden attempt that line or the board line is the headline, not "attempts: 0"), resets by act, coverage against his own counter span, sessions with capture health, glyph reader totals, a race board's run-through (games recorded against the roster, SHORT when the tracker refused any, ECHO when a row repeats the previous run's time; on a board day with no Ninja Gaiden attempt it is the headline and the notification's subject), VOD imports that landed, the rows `suspects.sh` flags and the day's healthcheck alerts; cron runs it at 23:58 |
| `scripts/fetch-pbs.sh [--max-age DAYS]` | his posted full-game personal bests from speedrun.com's public API (the account that links live.toml's Twitch channel; `NG_SRC_USER` names another) to `bench/personal-bests.tsv`, ignored by git: the one benchmark the bot did not measure. Replaced only by a complete answer. The daily summary refreshes it when it is a week old and, that night, carries the two rules that read it over the last thirty days (a best is posted after the day it was made); `suspects.sh` reads it and never fetches |
| `scripts/suspects.sh [--day D \| --days N \| --all]` | rows with the shape of a known recording defect, from the database alone: a reset just under a whole ten minutes or hour with a run right behind it (`rollover`, `period`), a finish under 60% of the game's median (`short`), a row starting inside another (`overlap`), a finish under the personal best he has posted on speedrun.com (`pb`, from `bench/personal-bests.tsv`), a posted best made while the bot was recording that no finish matches (`posted`: a real finish filed as a reset, or missed; a best the leaderboard does not take from his timer is listed in `assets/pb-not-timer.tsv` and left out). A suspect is a row to look at, not a wrong row. The self-audit replays on the deployed build and so cannot see a defect of the build; this can, and every row mended by hand on 2026-12-06 has one of these shapes. The daily summary carries the day's |
| `scripts/notify.sh <subject>` (body on stdin) | delivery for the monitoring scripts (`healthcheck.sh`, `daily-summary.sh`, and `self-audit.sh` over its threshold): `NG_ALERT_URL` posts ntfy-style (a URL containing `discord` gets a JSON `content` body), else `NG_ALERT_MAIL` goes through `mail`, else the message is appended to `logs/health.log`. Set the variables at the top of your own crontab, not in the tracked example |
| `scripts/crontab.example` / `install-cron.sh [--show]` | the reference deployment's schedule: a `@reboot` line that restarts the supervisor in tmux, the two site deploys, the backup, the ten-minute healthcheck and the daily summary. The installer replaces the grindlog lines in the user's crontab with the example's and leaves everything else alone |
| `scripts/archive-vods.sh [--dry-run] [--max N] [<vod_id>...]` | download the channel's VODs not yet under `vods/archive/` (480p, oldest first, index.tsv appended), skipping archived, empty and on-air VODs, stopping above a free-space floor, one run at a time; see *VOD retention and archiving* |
| `scripts/make-test-video.sh` | synthetic timer video for end-to-end tests |
| `infra/site-stack.yml` | CloudFormation for the site (S3 + CloudFront + certificate + Route53 alias); pass your own `HostedZoneId` |

Typical rhythm: the live bot runs all day under `run-live.sh` in its own tmux server from
the tracked `live.toml`; a change reaches it through `rollout.sh`; cron
(`scripts/crontab.example`, installed by `install-cron.sh`) runs
`deploy-if-live.sh` every ten minutes, `deploy-site.sh` and `backup-db.sh`
nightly, and restarts the supervisor after a reboot; old VODs are backfilled
in a few parallel `backfill-vods.sh` chains with `import-when-done.sh`
landing each day as it completes.

The scripts are written for the reference deployment and hardcode its names:
`live.toml`, `ninja-gaiden.db` and `obs-live.jsonl` in `run-live.sh`,
`rollout.sh`, `deploy-if-live.sh`, `deploy-site.sh` and `merge-backfill.sh`
(`import-vod.sh` takes `LIVE=` and `fill-run-numbers.sh` a `[db]` argument
to override), and `backfill-vods.sh` embeds its own config, channel and crop
rectangles included (only its two Ninja Gaiden layouts come from `live.toml`). Edit those for another deployment. Beyond the bot's own
ffmpeg and tesseract, the scripts need `bash` and `sqlite3`, the site
scripts `curl`, `jq` and `flock`, and `deploy-site.sh` the AWS CLI.



- Twitch occasionally rotates the web player client-id or retires the GraphQL
  persisted query. Symptoms: GQL 400s in the log. Fix: see the comments at
  the top of `src/twitch_hls.rs` (one-line updates, current values are in
  streamlink's `twitch.py`).
- When the streamer starts a new season (he resets his splits file, and with
  it the comparison column and Sum of Best) nothing needs editing: the season
  best is read off the layout's own reference rows at each lock and every
  minute, stored in `settings` as `ls_season_best_ms` once seen twice (three
  times to replace an earlier value) and adopted as the record to beat for
  chat and the site, on restart too (`layout season best: …` then `PB to
  beat is now … (from the layout)` in the log). `game.baseline_best` only
  stands in until the layout has been read once; a theme whose rows cannot
  be read, or a `lifetime_sob` rectangle that does not span them, leaves the
  previous value in force. Delete the `ls_season_best_ms` row from
  `settings` to fall back to the config value.
- That works only while his layout prints a season-best row. The layout of
  November 2026 has none, and the 11:35.1 read in the summer stayed the time
  to beat into a season whose best was 11:45.0. So a season is declared:
  add its first day to `game.seasons` in `live.toml` (`seasons =
  ["2026-11-25"]`, oldest first, the machine's days) and roll out. From that
  day the record to beat, in the log, in chat (`!pb`, `!pace`) and in the
  feed's `latest.json`, is the best finish since; a season best read off
  the layout counts only if it was read since the season began (its time is
  stored as `ls_season_best_at_ms`); and `report --json` carries `seasons`,
  one per season with its own record progression and golds. The page shows
  the season in force and links the earlier ones (`?season=1`,
  `?season=all`), and every card about the tracked game is of that season:
  the daily log, the attempt and hours tiles, the death chart and survival
  funnel (`seasons[].streaks`, `death_chart`, `survival`), the daily grind
  (with a line where he was away for more than a fortnight) and the hours
  chart; "all" is every run, and its headings say "best", not "season best".
  His sum of best off the layout goes with the season it was read in
  (`ls_sob_at_ms`, stamped from this change on; an older unstamped reading is
  taken for the latest season's). A new field: the binary ships first, the `live.toml`
  line in a second pull request.
- The binary re-execs itself once with `OMP_THREAD_LIMIT=1` when the variable
  is unset (libgomp reads it before `main`, so setting it later is too late):
  on these small crops one OpenMP thread is faster per call, and several
  workers sharing the cores no longer spin-wait each other to a crawl. A
  value you export yourself is honoured instead. The supervisor, backfill
  and replay scripts export it too.
- `NG_DUMP_PANE=1` makes the lock-time pane analysis save what it saw to
  `calibration/pane.png` (and each counter crop to `calibration/counter.png`)
  and log every word it read at debug level — the first thing to look at when
  a new layout reads its splits as blanks.
- `NG_LOG_FORMAT=json` makes every log line one JSON object (timestamp,
  level, target, message, fields) for `jq`; the text form is what the
  scripts under `scripts/` read, so the live supervisor leaves it unset.
- `NG_DUMP_TIMER=1` saves the raw timer crop every 25th frame as
  `calibration/timer-<frame>.png` (in a `calibration/` directory beside the
  `obs_log`, or the working directory without one) and logs the threshold
  Otsu would pick against the configured one, for threshold tuning against
  real pixels. `NG_DUMP_TIMER=all` saves every frame: the glyph-reader
  training corpus described under *Reading the timer with templates* on this page.
  With `all` the luma crop goes beside each one as `luma-<frame>.png`: what
  the learned readers are given (tesseract gets the brightest channel).
  `NG_GREAD_CROPS=<that directory> cargo test --release
  diagnoses_a_directory_of_crops -- --ignored --nocapture` then says, crop
  by crop, what the geometry-free reader made of it and why it declined
  the ones it did: no contrast, a band cut by which edge of the crop, a
  glyph under the confidence floor, or glyphs that spell no time.
- `glyph reader declined N of the last M timer frames` in the log (checked
  per 600 frames, emitted when declines outnumber hits) means the templates
  do not cover what is on screen, a new theme or font; tesseract is reading
  those frames at roughly fifty times the cost. Retrain as described under
  *Reading the timer with templates*.
- `session #N closed (...)` is the session's summary: frames read, layout
  events, OCR passes skipped as static, the cnn and glyph readers' read /
  declined, the identity tally, and then the tesseract calls made and the
  whole seconds spent probing with no lock held (the candidates, the board
  probe and the work of granting a lock; static frames skipped while
  probing are not in it). From 2026-12-16 the skipped, cnn and glyph
  counts are per session, reset when a session opens; before that they
  were the process's running totals, so close lines (and the glyph reader
  line of `scripts/daily-summary.sh`, which sums them over the day) from a
  bot that had been up for days overstate them, and expect a step down in
  `logs/summary.log` from that day. The identity tally in the same line is
  still the process's (the gate lives as long as the bot). A session the
  supervisor SIGTERMs, or a replay that runs out of input, closes without
  this line: it logs `session #N ending: identity ...; K tesseract calls,
  S s probing`, the tally and the two cost counters only, which is where
  a replay's probe cost is read.
- Sessions record capture health; the site shows each day as `N of his M
  attempts captured` (M is the span of his own run counter) and flags a day
  (red dot on its chip, red "capture" word) under 85%, or, with no run
  numbers, when under 60% of frames read or fewer than half of 5+ runs carry
  a number. A weak day is the cue to replay that window with
  `scripts/replay-window.sh` and read its lock events; if the layout never
  locked at all, run `locate` on a frame from that VOD.


## The live board log

`live.toml` sets `[debug] board_log = "boards-live.jsonl"`: one JSON line per
pane pass — the board as read, title, counter and every row with its name and
time cells. It is what explains a board day afterwards (which rows were read,
at which pass a name settled, what a phantom completion was read off), and
it is what a replay of the same VOD is compared against. A replay writes its
own board log in its work directory, never this one; before 2026-09-21
`replay-window.sh` and `replay-big20.sh` appended to the live file, so a
pass in it from before then may be a replay's, stamped with that VOD's
clock. The supervisor rotates it with the obs log at 100 MB. For a frame in front of you, `pane` is
quicker: `ngtwitchtimer --config live.toml pane [--image calibration/full.png]
[--threshold N]... [--layout NAME]` prints, per layout and threshold, the pane
rectangle the pass would read, the rows and names it gets, the title, and
what `classify` calls it — the board probe's view, on demand. With `--layout`
and `--dump-fixture FILE` it writes that pane as a `tests/fixtures/board`
fixture, rows AS READ, for hand-correction against the frame. For a frame at
an offset of a VOD, a copy of `live.toml` with `source = "vod"`, `vod_id` and
`start_secs` is the config; `locate --frames 1` on it writes
`calibration/locate.png` with every layout's crops drawn.

## The nightly self-audit

Every failure of the first week under `follow_title = "any"` lived in the
first minutes of a scene — the wrong layout locked before the pane could be
read, a header read in pieces until the roster or the vote caught up — and
every fix was proven by replaying the day on the fixed build. The cron line
runs that replay by itself: `scripts/self-audit.sh` takes the newest archived
VOD that is over and not yet audited, replays it on `target/release` with
`live.toml` into `self-audit/` (`replay-big20.sh`, at nice 19: the replay of
an eight-hour day runs past 10:00, when the next broadcast starts on the same
cores), and compares every row of the pass, the tracked game's included,
with what the live database holds for that VOD: the live bot's rows in the
VOD's span, together with the rows of its import when it was imported (a
`vod` session with its id). The imports are additive — `import-big20.sh`
lands only the rows live lacked and never a row of the tracked game,
`import-arcathlon.sh` only the marathon — so the site shows the union, and
held against the import alone every row live already had read as missed
(37 and 33 `REPLAY-ONLY` on 2026-10-06 and 10-07, against 4 and 1 with the
union). A VOD still on air (`list-vods.sh --live`, or the bot's open
session) and an empty 0.0 h listing are skipped; when nothing is left the
line says how many VODs are listed and that all are done. The report goes
to `logs/self-audit.log` (printed as well to a terminal or a pipe, not to
cron's file), one block per VOD:

- `REPLAY-ONLY` — a run the live bot missed;
- `LIVE-ONLY` — a live row the replay has no counterpart for (the same game
  and category, and the same attempt number when both rows carry the
  timer's counter, else starting within thirty seconds of each other; or
  the same finish to the millisecond), flagged `UNNAMED` when the name is not known (below) — what a
  minted spelling looks like (`MONSIer rary [Any%]`);
- `MINTED` — a replay row under a name nothing knows: the replay's own
  mistake, and the reason an import is refused;
- `MARATHON` — on a day with a marathon, one line with the number of rows
  the marathon import landed for the VOD (`import-arcathlon.sh`: a `vod`
  session of it holding nothing but category `Arcathlon`). Those rows come
  from a replay of their own that tracks the board; live records nothing
  on a marathon board and neither does this replay of `live.toml`, so they
  are set aside, not held against it. Before that every one read
  `LIVE-ONLY`: ten on 2026-12-02 (2947251815), where nothing else
  differed, and ten of the nineteen on 11-30 (2945411961), in front of
  the nine that were real (below);
- and last a one-line count, `self-audit <vod>: LIVE-ONLY n (UNNAMED m)
  REPLAY-ONLY n  MINTED n  [MARATHON n]  against live [and the import]`
  (`MARATHON` only on a day that has one; it never counts towards the
  alert), followed by
  `names to vouch for or fix (k): …` when any name was flagged, each once.
  When the LIVE-ONLY and REPLAY-ONLY rows plus the distinct flagged names
  reach `SELF_AUDIT_ALERT` (default 50), the line and the head of the block
  go out through `scripts/notify.sh`. A name counts once, not once per
  row: a real game on no roster is MINTED on every row of every day until
  it is vouched for, and counted per row one new game would alert every
  night. (Over the 39 blocks of 2026-10-22..11-29, under the earlier
  per-row count and import-only comparison, the total had a median of
  about 25 and passed 50 on 11 days; the threshold has not been re-tuned.)

The nine `LIVE-ONLY` left on 2026-11-30 are the replay's own miss, in the
first minutes of a scene again: the marathon board went at 23:16 UTC and
live resumed the tracked game on that pass (header, category, counter and
rows all for it), while the replay read the header in pieces ("inja Ga:
Nes", "inja (NES)", "Any% a)") and stayed undecided until 23:33, so
attempts 97147 to 97155, a 12:14 finish among them, are in the live
database and not in the pass. An import of that pass with `--replace-live`
keeps them (below).

A name is known when a shipped roster lists it, it is the tracked game or a
`[[games]]` entry of `live.toml`, it is vouched for in
`scripts/self-audit-names.txt` (tracked) or `self-audit/known-names.txt`
(this box), or the live database held three rows of it before the VOD —
unless an earlier audit flagged it (`self-audit/flagged-names.txt`, seeded
from the log the first time). The live bot mints the same spellings day
after day, so without that exception a misread vouched for itself from its
third row: "Quest II" (for Gargoyle's Quest II) had three rows by
2026-11-16 and the audit of that day called it known. A flagged name that
turns out to be a real game goes in `self-audit-names.txt`.

Rows that carry the timer's attempt number (nearly every row of the tracked
game) are paired on it, one to one: by start time alone two in three of the
tracked game's rows had another within thirty seconds, so a missed reset
beside a captured one went unseen. Rows without one are paired on absolute
start times, so on a day logged under a wrong clock (2026-11-18..11-25, when
the box's clock ran 412 s slow) the other games read as LIVE-ONLY and
REPLAY-ONLY pairs; on 2026-11-25 (2940519441) the tracked game's 65
numbered rows all pair and its one unnumbered replay row is the only one
left.

`scripts/self-audit.sh <vod> --import` lands the pass with
`import-big20.sh --replace-live --deploy`, only when the replay minted
nothing (exit 3 when it did, and exit 4, with the import's last lines in
the log, when the import refuses or fails; neither marks the VOD done, so
the next run takes it again); live rows the replay lacks are kept, and a live row under a minted
name is never deleted by it — those are listed with their ids for a hand
`DELETE`. The cron line is report-only on purpose: read the block, then
import. `SELF_AUDIT_PASS=<dir>` compares an existing pass instead of
replaying. On 2026-10-20 the block read seven `REPLAY-ONLY` (six Monster
Party and one Mega Man 6 that live had filed under "MONSIer rary" and "Mega
hian") against seven `LIVE-ONLY … UNNAMED`, and nothing else: that is the
shape of a day worth importing.

A replay that did not finish is a failed audit, not a clean one (since
2026-12-16). `replay-big20.sh` exits 1 when the bot did (a capture that
died, which leaves the pass's session open, or a lookup that failed before
any session was opened); until then it exited 0 whatever happened, and a
dead pass was compared as if it were the whole day: an empty span read
`LIVE-ONLY 0 REPLAY-ONLY 0` and the VOD was marked done, never to be
audited again. Now the log gets one line, `self-audit <vod>: replay
failed; not compared, not marked done …`, or, for a pass with no closed
session whatever its replay said (`SELF_AUDIT_PASS` included), `self-audit
<vod>: the replay did not finish (n session(s), m open in …)`; the script
exits 1 and the next night takes the VOD again (unless a newer broadcast
is waiting: the newest not-done VOD goes first). Nothing alerts on it:
read the log.

Only one self-audit replays at a time: the replay branch takes
`self-audit/.self-audit.lock` with `flock -n`, and a second run that would
replay logs `another self-audit's replay … holds self-audit/.self-audit.lock;
nothing done` and exits 0. A replay runs 8 to 14.5 hours, and a hand run in
that window picked the same VOD (it is marked done only at the end) and
`replay-big20.sh` deleted the database the first bot was writing. A
`SELF_AUDIT_PASS` comparison replays nothing and does not take the lock.
The bot inherits it, so a self-audit killed while its bot carries on still
holds it until that bot exits.

## VOD retention and archiving

Twitch keeps a past broadcast for about 60 days: on 2026-11-30 the listing
began at 10-01 and 09-29 was gone. After that a day can never be replayed
again, by a reader fix, by the self-audit, or to settle what it held, and
the race of 2026-10-10 came within days of expiring with only the live
bot's capture of it. The archive under `vods/archive/` (ignored by git) is
the copy that stays: `<date>-<id>.mp4` in the rendition the bot streams
(480p, `[stream] quality = "480p30"`, about 0.6 GB an hour, so 4.5–5 GB a
broadcast day), with one line per file in `vods/archive/index.tsv` (`date
id size title`). Pinned replay windows under `vods/windows/` link into it.

On 2026-12-01 the archive (92 files, 391 GiB) was copied to the NAS,
`bryan@192.168.1.220:/volume1/NetBackup/grindlog-vods/`, verified by
checksum, and the local copies deleted except the ten files a pinned window
links to. `index.tsv` stays here and still lists every file, and
`vods/archive/MOVED-TO-NAS.txt` carries the `rsync` line that fetches one
back. A script handed `vods/archive/<date>-<id>.mp4` (`reanalyse-archive.sh`,
a file replay) needs the file fetched back first.

`scripts/archive-vods.sh` fills it: every VOD the channel lists that is not
archived yet, oldest first since those expire first, with `yt-dlp -f 480p`
at nice 10. It skips what is already there, a VOD `index.tsv` lists whose
file has been moved off the box (delete its line to fetch it again), 0.0 h
listings, the broadcast
still on air (`list-vods.sh --live`) and a VOD another process is
downloading (a fresh `.part` file); it stops before a download would leave
less than `ARCHIVE_FLOOR_GB` (default 100) free; `flock` keeps two runs from
overlapping; an interrupted download resumes. `--dry-run` lists what it
would fetch and the space it needs and downloads nothing; `--max N` caps a
run. The cron line in `crontab.example` runs it at 01:00 (on since 2026-12-04,
the owner's call: about 5 GB of disk per broadcast day, kept). Moving files
on to the NAS is still done by hand; a file moved there stays listed in
`index.tsv` and is not fetched again.

## The clock

The box's clock has to be right, and `chronyd` is what keeps it so. Deploys
sign their AWS requests with it, and AWS refuses a signature more than five
minutes off; the rows' absolute times come from it too (durations and final
times do not). From 2026-11-18 14:51, when the daemon stopped (most likely a
chrony reinstall: its log directory is dated 14:53), to 2026-11-25 15:59:22, when chronyd came back and logged
"System clock was stepped by 411.810504 seconds", the clock ran about 412 s
slow:

- every deploy from 2026-11-18 23:50 to 11-25 15:50, 907 of them (the
  ten-minute cron retries while a run is waiting to ship), failed with
  `SignatureDoesNotMatch ... Signature expired` (906 lines in
  `logs/deploy.log`) and the site stayed frozen for the week, while the
  healthcheck's `clock` signal raised the right alert every hour into
  `logs/health.log` and nothing sent it anywhere (`NG_ALERT_URL` unset);
- the runs and sessions of 2026-11-19, 11-20, 11-23, 11-24 and 11-25 up to
  run 11101 (ended 15:52:29) are stamped about 412 s early, which is also
  why the self-audit of those days pairs the other games badly (rows
  without an attempt number are matched on start times within 30 s).

The healthcheck now also raises `deploy-failing` after two failed deploys in
a row. Neither alert helps unless `NG_ALERT_URL` or `NG_ALERT_MAIL` is set in
the crontab, and the reboot of 2026-11-27 came up with the clock hours off
again (+30010 s, then +2401 s and +6600 s) before chronyd took it in hand,
which points at the hardware clock as well. After a reboot or a system
update, check `chronyc tracking`, and that chronyd is enabled at boot.
## The nightly marathon import

A marathon day is not recorded live at all (the board's timer is a running
total; docs/marathons.md, *Live, a marathon records nothing*), so the log
of such a morning shows `event board ... records nothing until the board
goes` and then no runs until `event board gone`. That is the bot working.
The games arrive the night after, by `scripts/import-marathons.sh --deploy`,
which replays every VOD titled Arcathlon that it has not handled yet with
`replay-arcathlon.sh`, checks the pass, rehearses the import on a copy of
the database and then imports.

**Its cron line (05:30) has been on since 2026-12-03.** It was held back
until the script had done a marathon end to end on the box: November's junk
rows were removed on 11-30 (the script refuses a marathon while the live
database holds runs of its own inside it, so that a day is never on the
site twice), and on 2026-12-02 it replayed, checked, rehearsed, imported
and deployed 2947251815 (Arcathlon #3, 10 rows) in one run. The day before,
it refused 2946322488 on a false alarm of the audit's key, mended in #218;
a refusal leaves the pass under `arcathlon-db/` and a line in the log, and
the day is landed by hand with `import-arcathlon.sh` once the pass has
been read.

One line per step goes to `logs/import-marathons.log`:

    vod 2945411961: replay took 31 min: 10 row(s), 0 twice, 1 session(s) (0 open), board taken up 1x
    vod 2945411961: audit: SUM 2945411961 #1 10/10 unread=0 extra=0 misfiled=0 dup=0 unsettled=0 recorded=10
    vod 2945411961: rehearsed on a copy: 10 row(s) land, nothing else moves
    vod 2945411961: imported 10 game(s) of Arcathlon

A failure (`NOT imported: <why>`) is alerted once through `notify.sh` and
the VOD parked in `arcathlon-db/marathons-failed.txt`; look at
`arcathlon-db/log-<id>.txt` and the board log, fix what was wrong (a scene
the replay's crops no longer fit shows as a board never taken up, or rows
missing: `locate` on a frame of the VOD), then `scripts/import-marathons.sh
<id>`. What it has dealt with is in `arcathlon-db/marathons-done.txt`.
Twitch keeps a VOD for sixty days, so a failure left alone that long is a
marathon lost.
