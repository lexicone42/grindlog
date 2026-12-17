#!/usr/bin/env bash
# Land the channel's marathon broadcasts without a human: list the VODs,
# replay the ones whose title says Arcathlon, check each pass, rehearse its
# import on a copy of the live database, and only then import it.
#
#   ./scripts/import-marathons.sh [--deploy] [--dry-run] [--no-replay] [<vod_id>...]
#
# The live bot records nothing on a marathon board (src/marathon.rs,
# `sighting`): its timer is the event's total and its rows are read by a
# replay with its own crops (scripts/replay-arcathlon.sh). This is that
# replay run the night after (cron, 05:30, on since 2026-12-03;
# docs/operations.md), so a
# marathon is on the site the next
# morning. With no ids it takes, oldest first (the oldest expires first),
# every archived VOD of the channel in live.toml whose title contains
# "arcathlon" and that is
#   - not in the done list ($ARCA_OUT/marathons-done.txt, one "<id> <what
#     became of it>" per line; delete a line to have a VOD looked at again),
#   - not a stub (Twitch lists a 0.0 h VOD beside the real one when the
#     stream restarts in its first minutes: 2935150318 beside 2935158660),
#   - not the broadcast still on air: Twitch is asked which archive the
#     channel is recording now (and an open session of the live database
#     carries its id too, but the bot can be down, or between sessions,
#     while he is still on air, and a VOD replayed while it grows gives a
#     pass of five to nine rows that every check below would accept, for
#     good). When Twitch cannot be asked, nothing is replayed that night.
#     MARATHON_ON_AIR=<id>, or =none, answers in Twitch's place;
# at most $MARATHON_MAX a run (default 2: a pass is a whole broadcast at
# 1 fps, 30 minutes alone on the box and an hour beside other work).
#
# Per VOD, in this order, stopping at the first thing that is not right:
#   1. scripts/replay-arcathlon.sh <id>, from second 0, into $ARCA_OUT.
#   2. The pass is sane: its session is closed; it holds between
#      $MARATHON_MIN_ROWS (default 5) and 10 rows of category Arcathlon; no
#      game twice (an event is ten different games); and the board's own
#      answer key (`audit --dir`, docs/marathons.md) finds no row recorded
#      that the board does not account for and none filed under another
#      row's game (extra=0 misfiled=0 dup=0). Five, because he has stopped
#      a marathon early and half of one is still worth having, and a pass
#      that recorded two rows of a five-hour event is a replay gone wrong
#      (the crops no longer fit the scene), not a short marathon.
#      A pass on which no marathon board was ever taken up, with no rows, is
#      a title that said Arcathlon over a day that was not one ("Arcathlon
#      #10 planning", four days of practice): noted in the done list and
#      not an error.
#      And the live database must hold no run of its own inside the
#      marathon (from the first row's start to the last row's end, a
#      minute's grace at each end). The bot stands aside on an event board
#      now, so there is none; a day from before it did (November 2026:
#      the total clock filed as hundreds of runs of "Arcathlon", the top
#      row as a game) has to be cleaned first, or the site shows the day
#      twice, the right rows beside the wrong ones.
#   3. A rehearsal: scripts/import-arcathlon.sh with LIVE=<a .backup copy of
#      the live database>, and a count of everything the import must not
#      touch before and after it — every run that is not an Arcathlon row of
#      this VOD's own import (count, and sums of id, start, end, final time
#      and session), every session it does not own, every split, every
#      setting. Any difference, or a number of rows landed that is not the
#      pass's, and nothing is imported. This is the check that once caught
#      an import about to delete 1888 Ninja Gaiden runs.
#   4. The import, with the same counts taken on the live database around it
#      (over the rows that existed before it: the bot may be writing).
# A VOD that fails 1-3 is left out of the done list and reported once
# through scripts/notify.sh, then listed in $ARCA_OUT/marathons-failed.txt
# so that the next night does not replay it again; remove its line there,
# or name the id, to retry. `--deploy` rebuilds and uploads the site when
# anything was imported. `--dry-run` stops after the rehearsal. `--no-replay`
# takes the pass already in $ARCA_OUT (after a replay by hand) instead of
# replaying.
#
# Environment: LIVE (default ninja-gaiden.db), ARCA_OUT (default
# arcathlon-db/), MARATHON_MIN_ROWS, MARATHON_MAX, and replay-arcathlon.sh's
# own (ARCA_BIN, ARCA_NICE, ARCA_FPS). Logs to logs/import-marathons.log.
# One run at a time (flock). Exit 0 when every VOD it took was imported or
# was no marathon, 1 when any failed.
set -uo pipefail
cd "$(dirname "$0")/.."
export LIVE=${LIVE:-ninja-gaiden.db}
export ARCA_OUT=${ARCA_OUT:-arcathlon-db}
bin=${ARCA_BIN:-./target/release/ngtwitchtimer}
min_rows=${MARATHON_MIN_ROWS:-5}
max=${MARATHON_MAX:-2}
mkdir -p logs "$ARCA_OUT"
log=logs/import-marathons.log
done_list=$ARCA_OUT/marathons-done.txt
failed_list=$ARCA_OUT/marathons-failed.txt
touch "$done_list" "$failed_list"

deploy=false dry=false replay=true ids=()
for a in "$@"; do
  case "$a" in
    --deploy) deploy=true;;
    --dry-run) dry=true;;
    --no-replay) replay=false;;
    -*) echo "unknown option $a (usage: $0 [--deploy] [--dry-run] [--no-replay] [<vod_id>...])" >&2; exit 1;;
    *) ids+=("$a");;
  esac
done

exec 9> "$ARCA_OUT/.import-marathons.lock"
flock -n 9 || { echo "$(date -Is) another import-marathons.sh is running; nothing done" >> "$log"; exit 0; }

say() { printf '%s %s\n' "$(date -Is)" "$*" | tee -a "$log"; }
q() { sqlite3 -cmd '.timeout 10000' "$1" "$2"; }
[ -f "$LIVE" ] || { say "no live database at $LIVE"; exit 1; }

# Everything an import of VOD $2 must leave as it was in database $1, as one
# line, over the rows with ids up to $3/$4/$5 (runs/sessions/splits: the
# live bot appends while this runs, and what it appends is not ours to
# count). What the import owns is what import-arcathlon.sh says it owns: the
# source = 'vod' sessions of this VOD that hold no run of another category,
# and their runs. attempt_number is left out on purpose: the import
# renumbers every game it lands, other marathons' rows of it included, and
# checks that numbering itself (it exits non-zero when it is not 1..n).
untouched() {
  q "$1" "
    WITH mine AS (
      SELECT s.id FROM sessions s
       WHERE s.vod_id = '$2' AND s.source = 'vod'
         AND NOT EXISTS (SELECT 1 FROM runs r
                          WHERE r.session_id = s.id AND r.category <> 'Arcathlon'))
    SELECT 'runs ' || COUNT(*) || ' ' || COALESCE(SUM(id),0) || ' ' || COALESCE(SUM(started_at_ms),0)
           || ' ' || COALESCE(SUM(ended_at_ms),0) || ' ' || COALESCE(SUM(COALESCE(final_time_ms,0)),0)
           || ' ' || COALESCE(SUM(COALESCE(session_id,0)),0) || ' ' || COALESCE(SUM(LENGTH(game)+LENGTH(category)),0)
      FROM runs WHERE id <= $3 AND (session_id IS NULL OR session_id NOT IN (SELECT id FROM mine))
    UNION ALL
    SELECT 'sessions ' || COUNT(*) || ' ' || COALESCE(SUM(id),0) || ' ' || COALESCE(SUM(started_at_ms),0)
           || ' ' || COALESCE(SUM(LENGTH(COALESCE(tag,''))),0)
      FROM sessions WHERE id <= $4 AND id NOT IN (SELECT id FROM mine)
    UNION ALL
    SELECT 'splits ' || COUNT(*) || ' ' || COALESCE(SUM(run_id),0) FROM splits
      WHERE run_id <= $3 AND run_id NOT IN
        (SELECT id FROM runs WHERE session_id IN (SELECT id FROM mine))
    UNION ALL
    SELECT 'settings ' || COUNT(*) || ' ' || COALESCE(SUM(LENGTH(key)+LENGTH(value)),0) FROM settings;" \
  | tr '\n' ';'
}
# The Arcathlon rows database $1 holds from an import of VOD $2.
landed() {
  q "$1" "SELECT COUNT(*) FROM runs r JOIN sessions s ON r.session_id = s.id
           WHERE s.vod_id = '$2' AND s.source = 'vod' AND r.category = 'Arcathlon'"
}
# Import VOD $2 into database $1 with the counts around it. Prints why on
# failure and returns 1.
guarded_import() {
  local db=$1 id=$2 want=$3 mr ms before after got out
  mr=$(q "$db" "SELECT COALESCE(MAX(id),0) FROM runs")
  ms=$(q "$db" "SELECT COALESCE(MAX(id),0) FROM sessions")
  before=$(untouched "$db" "$id" "$mr" "$ms")
  if ! out=$(LIVE="$db" scripts/import-arcathlon.sh "$id" 2>&1); then
    echo "import-arcathlon.sh refused: $(printf '%s' "$out" | tail -2 | tr '\n' ' ')"; return 1
  fi
  after=$(untouched "$db" "$id" "$mr" "$ms")
  [ -n "$before" ] && [ "$before" = "$after" ] || {
    echo "rows the import must not touch changed: before [$before] after [$after]"; return 1; }
  got=$(landed "$db" "$id")
  [ "$got" = "$want" ] || { echo "$got row(s) landed, the pass holds $want"; return 1; }
  return 0
}

# The archive the channel is recording right now, as Twitch says: its id,
# "none" when he is offline, "unknown" when he is live and Twitch names no
# archive. Fails when Twitch cannot be asked. The query is the one
# src/twitch_hls.rs sends, with the client-id scripts/list-vods.sh uses.
on_air() {
  local resp
  if [ -n "${MARATHON_ON_AIR:-}" ]; then printf '%s\n' "$MARATHON_ON_AIR"; return 0; fi
  resp=$(curl -sS -m 30 -H "Client-ID: ${TWITCH_CLIENT_ID:-kimne78kx3ncx6brgo4mv6wki5h1ko}" \
    -H 'Content-Type: application/json' \
    --data "$(jq -cn --arg login "$1" '{query: ("{ user(login: " + ($login | tojson) + ") { stream { archiveVideo { id } } } }")}')" \
    https://gql.twitch.tv/gql 2>> "$log") || return 1
  jq -er 'if type != "object" or .error or ((.errors // []) | length) > 0 or .data.user == null then empty
          elif .data.user.stream == null then "none"
          else (.data.user.stream.archiveVideo.id // "unknown") end' <<<"$resp" 2>> "$log"
}
channel=$(grep -E '^channel = ' live.toml | head -1 | sed 's/.*= *"\(.*\)".*/\1/')
air=$(on_air "$channel") || {
  say "could not ask Twitch whether $channel is on air; nothing replayed"
  echo "import-marathons: could not ask Twitch whether $channel is on air, so nothing was replayed (see $log)" | scripts/notify.sh "grindlog: marathon import failed"
  exit 1; }

if [ ${#ids[@]} -eq 0 ]; then
  open=$(q "$LIVE" "SELECT COALESCE(GROUP_CONCAT(vod_id,' '),'') FROM sessions WHERE ended_at_ms IS NULL AND source='hls'")
  listing=$(scripts/list-vods.sh "$channel" --game arcathlon 2>> "$log") || {
    say "could not list the VODs of $channel"
    echo "import-marathons: could not list the VODs of $channel (see $log)" | scripts/notify.sh "grindlog: marathon import failed"
    exit 1; }
  while read -r vid date hours title; do
    [ -n "$vid" ] || continue
    [ "$hours" = "0.0" ] && continue
    case " $open $air " in *" $vid "*) continue;; esac
    # Live with no archive named: the newest VOD listed is the one growing.
    if [ "$air" = unknown ] && [ "$vid" = "$(printf '%s\n' "$listing" | awk 'NF {print $1; exit}')" ]; then continue; fi
    grep -q "^$vid " "$done_list" && continue
    grep -q "^$vid " "$failed_list" && continue
    ids+=("$vid")
    [ ${#ids[@]} -ge "$max" ] && break
  done < <(printf '%s\n' "$listing" | tac)
  [ ${#ids[@]} -gt 0 ] || { say "nothing to import"; exit 0; }
fi

imported=0 failed=0
for id in "${ids[@]}"; do
  fail() { # <reason>: say it, alert once, remember not to replay it nightly
    say "vod $id: NOT imported: $1"
    printf 'marathon VOD %s was not imported: %s\nPass: %s/vod-%s.db, log-%s.txt. Retry: scripts/import-marathons.sh %s\n' \
      "$id" "$1" "$ARCA_OUT" "$id" "$id" "$id" | scripts/notify.sh "grindlog: marathon import failed"
    grep -q "^$id " "$failed_list" || echo "$id $(date -I) $1" >> "$failed_list"
    failed=$((failed + 1))
  }
  if [ "$id" = "$air" ]; then say "vod $id: still on air (Twitch); left for the next run"; continue; fi
  case " $(q "$LIVE" "SELECT COALESCE(GROUP_CONCAT(vod_id,' '),'') FROM sessions WHERE ended_at_ms IS NULL") " in
    *" $id "*) say "vod $id: still on air; left for the next run"; continue;;
  esac
  t0=$(date +%s)
  if $replay; then
    say "vod $id: replaying from second 0 into $ARCA_OUT"
    scripts/replay-arcathlon.sh "$id" >> "$log" 2>&1
  else
    say "vod $id: --no-replay, taking the pass in $ARCA_OUT as it is"
  fi
  src=$ARCA_OUT/vod-$id.db
  [ -f "$src" ] || { fail "the replay left no database (see $ARCA_OUT/log-$id.txt)"; continue; }
  open_s=$(q "$src" "SELECT COUNT(*) FROM sessions WHERE ended_at_ms IS NULL")
  sessions=$(q "$src" "SELECT COUNT(*) FROM sessions")
  rows=$(q "$src" "SELECT COUNT(*) FROM runs WHERE category = 'Arcathlon'")
  dups=$(q "$src" "SELECT COUNT(*) - COUNT(DISTINCT game) FROM runs WHERE category = 'Arcathlon'")
  taken=$(grep -ac 'marathon board: ' "$ARCA_OUT/log-$id.txt" 2>/dev/null || true)
  say "vod $id: replay took $(( ($(date +%s) - t0) / 60 )) min: $rows row(s), $dups twice, $sessions session(s) ($open_s open), board taken up ${taken:-0}x"
  if [ "$sessions" = 0 ] || [ "$open_s" != 0 ]; then
    fail "the replay did not finish (no closed session)"; continue
  fi
  if [ "$rows" = 0 ] && [ "${taken:-0}" = 0 ]; then
    say "vod $id: no marathon board in it; not a marathon"
    grep -q "^$id " "$done_list" || echo "$id $(date -I) no marathon board" >> "$done_list"
    sed -i "/^$id /d" "$failed_list"
    continue
  fi
  if [ "$rows" -lt "$min_rows" ] || [ "$rows" -gt 10 ]; then
    fail "$rows row(s) recorded, outside $min_rows..10: a short event or a replay gone wrong"; continue
  fi
  [ "$dups" = 0 ] || { fail "$dups game(s) recorded twice"; continue; }
  # The board's own answer key for this broadcast.
  sum=$(ARCA_BIN="$bin" scripts/audit-arcathlon.sh 2>> "$log" | grep "^SUM $id " | head -1)
  say "vod $id: audit: ${sum:-no SUM line}"
  case "$sum" in
    *" extra=0 misfiled=0 dup=0 "*) ;;
    *) fail "the board's own key disagrees with the pass (${sum:-no SUM line for it})"; continue;;
  esac
  # A roster game whose row never read and that nothing was recorded on: the
  # score cannot count it (a day that lost its last game printed 9/9), so it
  # is said here. Not a refusal: a game he never reached reads the same.
  case "$sum" in
    *" unread=0 "*) ;;
    *" unread="*) u=${sum#* unread=}
       say "vod $id: ${u%% *} roster game(s) with no time read and nothing recorded: if he played it, the board's last row was lost (docs/marathons.md, *A last row the pane clips*)";;
  esac
  # What the live bot itself recorded while the marathon was on.
  span=$(q "$src" "SELECT (MIN(started_at_ms) + 60000) || ' ' || (MAX(ended_at_ms) - 60000) FROM runs WHERE category = 'Arcathlon'")
  junk=$(q "$LIVE" "SELECT COUNT(*) || ' run(s), e.g. ' || COALESCE(MAX(game || ' / ' || category), '') FROM runs r
           WHERE r.started_at_ms < ${span#* } AND COALESCE(r.ended_at_ms, r.started_at_ms) > ${span% *}
             AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = r.session_id
                              AND s.vod_id = '$id' AND s.source = 'vod' AND r.category = 'Arcathlon')")
  case "$junk" in
    "0 "*) ;;
    *) fail "the live database already holds $junk inside this marathon: what the bot filed of its total before it stood aside. Remove those first, then scripts/import-marathons.sh $id"; continue;;
  esac

  # The rehearsal, on a copy taken through sqlite3's own backup.
  copy=$(mktemp "${TMPDIR:-/tmp}/ngmarathon-XXXXXX.db")
  if ! q "$LIVE" ".backup '$copy'"; then
    rm -f "$copy"; fail "could not copy $LIVE for the rehearsal"; continue
  fi
  why=$(guarded_import "$copy" "$id" "$rows"); rc=$?
  rm -f "$copy" "$copy-wal" "$copy-shm"
  [ "$rc" = 0 ] || { fail "the rehearsal on a copy: $why"; continue; }
  say "vod $id: rehearsed on a copy: $rows row(s) land, nothing else moves"
  if $dry; then say "vod $id: --dry-run, not imported"; continue; fi

  why=$(guarded_import "$LIVE" "$id" "$rows"); rc=$?
  if [ "$rc" != 0 ]; then
    fail "THE IMPORT ITSELF, after a clean rehearsal: $why. Look at $LIVE before anything else runs; last night's backup is in backups/"
    continue
  fi
  tag=$(q "$src" "SELECT COALESCE(tag,'Arcathlon') FROM sessions LIMIT 1")
  say "vod $id: imported $rows game(s) of $tag"
  grep -q "^$id " "$done_list" || echo "$id $(date -I) imported $rows row(s), $tag" >> "$done_list"
  sed -i "/^$id /d" "$failed_list"
  imported=$((imported + 1))
done

# deploy-site.sh builds from ninja-gaiden.db whatever LIVE says, so a run
# against a copy (a rehearsal of this script) must not ask for it.
if $deploy && [ "$LIVE" != ninja-gaiden.db ]; then
  say "--deploy ignored: LIVE is $LIVE, and the site is built from ninja-gaiden.db"
  deploy=false
fi
if $deploy && [ "$imported" -gt 0 ]; then
  say "deploying the site ($imported marathon(s) imported)"
  scripts/deploy-site.sh >> "$log" 2>&1 || {
    say "the deploy failed"
    echo "import-marathons: $imported marathon(s) imported but the site deploy failed (see $log)" | scripts/notify.sh "grindlog: marathon import failed"
    failed=$((failed + 1)); }
fi
say "done: $imported imported, $failed failed"
[ "$failed" = 0 ]
