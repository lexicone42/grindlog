#!/usr/bin/env bash
# Roll a new build out to the live bot, safely and in one command:
#   1. refuse unless on main with a clean tree (or --allow-dirty),
#   2. build the release binary (in-process OCR when available) and run the
#      test suite,
#   3. smoke-replay two minutes of tracked-game footage (second 2400 of its
#      VOD; a pinned local window by default, see below) and
#      refuse if the timer does not read at least 80% of frames (the gate
#      asks only whether the binary reads the timer at all),
#   4. wait until the live bot is idle (no run in progress) or offline,
#   5. stop it — the run-live.sh supervisor restarts it on the new binary —
#      and confirm the new process comes up tracking.
#
#   scripts/rollout.sh [--allow-dirty] [--smoke-vod <id>|<window.mp4>]
#
# --smoke-vod takes a VOD id or a local recording (anything replay-window.sh
# takes) whose footage covers seconds 2400-3240 of its VOD: the smoke starts
# at 2400 and the replay plays twelve minutes past its two. It defaults to the pinned window vods/windows/a26-2857064807-2000.mp4
# (ignored by git; it never expires), and only when that file is missing to
# the newest VOD session holding runs of the tracked game in ninja-gaiden.db;
# with neither the smoke is skipped. Without a running bot the script stops
# after the build and tests (exit 0); a bot not started by run-live.sh is refused
# (exit 1), since nothing would restart it. Idle or offline is judged from
# obs-live.jsonl (offline = no new frame for a minute) and waited for up to an
# hour; the restart is confirmed from logs/live.log.
set -euo pipefail
cd "$(dirname "$0")/.."
allow_dirty=0; smoke_vod=""
while [ $# -gt 0 ]; do
  case $1 in
    --allow-dirty) allow_dirty=1 ;;
    --smoke-vod) smoke_vod=$2; shift ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done
branch=$(git branch --show-current)
if [ "$allow_dirty" -eq 0 ]; then
  [ "$branch" = "main" ] || { echo "on $branch, not main — merge first (or --allow-dirty)" >&2; exit 1; }
  [ -z "$(git status --porcelain --untracked-files=no)" ] || { echo "uncommitted changes — commit or --allow-dirty" >&2; exit 1; }
fi
echo "== tests ($(git rev-parse --short HEAD) on $branch)"
# The tests run in a target directory of their own. An integration test
# (tests/site_scripts.rs) makes cargo build the binary too, with the test
# run's plain flags, and in the shared directory that replaced the production
# binary with one that has no in-process OCR: the rollout of 2026-12-01 then
# restarted the bot onto a build that exits with "cannot execute tesseract",
# and the supervisor looped on it until the binary was built again.
CARGO_TARGET_DIR=target/rollout-tests cargo test --release 2>&1 | grep -E 'test result|FAILED|panicked' | head -5
CARGO_TARGET_DIR=target/rollout-tests cargo test --release >/dev/null 2>&1 || { echo "tests failed; not rolling out" >&2; exit 1; }
echo "== building"
./scripts/build-release.sh | tail -1
# What is about to be started has to be the build just made: if the OCR
# toolchain is staged, the binary must be linked against it.
if [ -f "${OCR_DEV:-$HOME/.local/opt/ocr-dev}/rt/libtesseract.so.5" ] && ! ldd target/release/ngtwitchtimer | grep -q libtesseract; then
  echo "target/release/ngtwitchtimer is not linked against libtesseract; not rolling out" >&2; exit 1
fi
# Smoke replay: a pinned local window unless given. Twitch keeps a VOD for
# about 60 days and the newest VOD session holding Ninja Gaiden runs aged out
# in November 2026, after the streamer moved to other games: the default then
# failed every rollout and #209 went out with --smoke-vod pointed at this
# window by hand (99% parsed). The window begins at second 2000 of its VOD and
# is 2520 s long; replay-window.sh maps second 2400 to 400 s into the file, so
# the two minutes and the 12 minutes it plays past them end at 1240 s, well
# inside it. The database query below is only the fallback for a checkout
# without the file.
pinned=vods/windows/a26-2857064807-2000.mp4
if [ -z "$smoke_vod" ] && [ -f "$pinned" ]; then smoke_vod=$pinned; fi
if [ -z "$smoke_vod" ]; then
  # The newest VOD session that actually holds runs OF THE TRACKED GAME.
  #
  # "The newest vod session" was enough until practice days started being
  # backfilled: the first import of one put a Big 20 broadcast at the top of
  # that list, the smoke replay pointed at 40 minutes into a Monster Party
  # block, the Ninja Gaiden crop read 0% of frames and a perfectly good
  # build was refused. The gate asks whether the binary reads THIS GAME's
  # timer, so it has to be shown this game.
  smoke_vod=$(sqlite3 ninja-gaiden.db "
    select s.label from sessions s
     where s.source='vod'
       and exists (select 1 from runs r
                    where r.session_id = s.id
                      and r.game = (select game from runs
                                     group by game order by count(*) desc limit 1))
     order by s.started_at_ms desc limit 1" | grep -oE '[0-9]+' || true)
fi
if [ -n "$smoke_vod" ]; then
  # Two minutes: a fresh process spends its first frames finding the layout,
  # and one minute is too short for that to wash out. The gate asks only
  # "does this binary read the timer at all", hence 80%.
  echo "== smoke replay: $smoke_vod, two minutes from second 2400 of its VOD"
  # Failures must be loud: keep the replay's stderr, and never let pipefail
  # end the script before the reason is printed.
  set +e
  line=$(./scripts/replay-window.sh live.toml "$smoke_vod" 2400 120 ./target/release/ngtwitchtimer rollout-smoke 2> replays/rollout-smoke.err | tail -1)
  rc=$?
  set -e
  echo "   ${line:-<no output>}"
  pct=$(echo "$line" | grep -oE 'parsed +[0-9]+%' | grep -oE '[0-9]+' || true)
  if [ "$rc" -ne 0 ] || [ -z "$pct" ]; then
    echo "smoke replay failed (exit $rc); its stderr:" >&2
    tail -5 replays/rollout-smoke.err >&2
    exit 1
  fi
  [ "$pct" -ge 80 ] || { echo "smoke replay read only ${pct}% of frames; not rolling out" >&2; exit 1; }
  rm -rf replays/rollout-smoke replays/rollout-smoke.err
else
  echo "== no pinned window and no VOD session in the database to smoke against; skipping"
fi
# The bot process itself, not `... live.toml report --json` from the site cron.
pid=$(pgrep -f 'ngtwitchtimer --config live.toml ru[n]' | head -1 || true)
[ -n "$pid" ] || { echo "no live bot running (start it with scripts/run-live.sh); build is in place" >&2; exit 0; }
# Without the supervisor nothing brings the bot back after the kill.
pgrep -f 'run-live\.s[h]' >/dev/null || { echo "the live bot is not under scripts/run-live.sh; restart it by hand when idle" >&2; exit 1; }
echo "== waiting for the live bot (pid $pid) to be idle or offline"
n=0
while :; do
  last=$(tail -1 obs-live.jsonl 2>/dev/null || true)
  age=$(( $(date +%s) - $(stat -c %Y obs-live.jsonl 2>/dev/null || echo 0) ))
  # A marathon in force: the board holds the lock and the run state machine
  # is fed nothing, so every frame reads IDLE while twenty games are being
  # tracked. The log says when a board was taken up and when it ended.
  inforce=$(sed 's/\x1b\[[0-9;]*m//g' logs/live.log 2>/dev/null | awk '/marathon board: /{s=NR} /marathon (over|set aside)/{e=NR} END{print (s>e) ? 1 : 0}')
  # No fresh frames for a minute = offline; IDLE = between runs.
  if [ "$age" -gt 60 ]; then break; fi
  if [ "${inforce:-0}" = 0 ] && echo "$last" | grep -q '"phase":"IDLE"'; then break; fi
  sleep 2; n=$((n+1))
  [ $((n % 30)) -eq 0 ] && echo "   still in a $([ "${inforce:-0}" = 1 ] && echo marathon || echo run) ($((n*2))s)..."
  [ "$n" -gt 10800 ] && { echo "gave up waiting after six hours" >&2; exit 1; }
done
echo "== restarting (SIGTERM; the supervisor brings it back on the new binary)"
kill "$pid"
for _ in $(seq 1 40); do
  sleep 1
  new=$(pgrep -f 'ngtwitchtimer --config live.toml ru[n]' | head -1 || true)
  [ -n "$new" ] && [ "$new" != "$pid" ] && break
done
[ -n "${new:-}" ] && [ "$new" != "$pid" ] || { echo "the bot did not come back; check logs/live.log" >&2; exit 1; }
sleep 3
echo "== new pid $new: $(tail -3 logs/live.log | sed 's/\x1b\[[0-9;]*m//g' | grep -aoE 'tracking .*|arcus is .*|session #[0-9]+ opened.*' | tail -1)"
