#!/usr/bin/env bash
# The nightly self-audit: replay yesterday's broadcast on the deployed build
# and say what the live bot missed, misnamed or invented.
#
#   ./scripts/self-audit.sh [<vod_id>] [--import]
#
# Every failure of the first week under follow_title = "any" lived in the
# first minutes of a scene (the wrong layout locked before the pane could be
# read, a header read in pieces until the roster or the vote caught up), and
# every fix was proven by replaying the day. This runs that replay by itself:
# with no id it takes the newest archived VOD that is over and has not been
# audited; `replay-big20.sh` replays it on target/release with live.toml into
# $SELF_AUDIT_OUT (default self-audit/) at nice 19, and every row of that
# pass, the tracked game's included, is compared with what the live database
# holds for the VOD: the live bot's rows in the VOD's span, and the rows of
# its import when it was imported (a session with source 'vod' and its
# vod_id; the imports are additive, so the site shows both).
#
# The report (one block per VOD, appended to logs/self-audit.log, and printed
# too when stdout is a terminal or a pipe, so cron's redirect to a file does
# not log every line a second time):
#   LIVE-ONLY   a live row the replay has no counterpart for (same game and
#               category, and the same attempt number when both rows carry
#               one, else starting within thirty seconds; or the same finish):
#               a run the replay missed, or a live row under a name the
#               replay did not give — the latter flagged UNNAMED when the
#               name is not known (below), which is what a minted spelling
#               looks like ("MONSIer rary").
#   REPLAY-ONLY a replay row live has no counterpart for: a run live missed.
#   MINTED      a replay row under a name nothing knows: the replay's own
#               mistake, and the reason an import is refused.
#   MARATHON    on a day with a marathon, one line: how many rows the
#               marathon import landed for this VOD (import-arcathlon.sh: a
#               'vod' session holding nothing but category 'Arcathlon'). They
#               come from a replay of their own that tracks the board; live
#               records nothing on a marathon board and neither does this
#               replay, so they are set aside rather than held against it
#               (all ten read LIVE-ONLY on 2026-11-30 and 12-02, and hid the
#               nine real ones of the first day among them).
#   self-audit <id>: LIVE-ONLY n (UNNAMED m)  REPLAY-ONLY n  MINTED n  [MARATHON n]  against
#               ...  names to vouch for or fix (k): a, b
#               the block's last line, the flagged names each listed once;
#               when the live-only and replay-only rows plus the distinct
#               flagged names (an UNNAMED row counts through its name, not
#               as a row) reach SELF_AUDIT_ALERT (default 50) it also goes
#               out through scripts/notify.sh with the block.
#
# A name is known when a shipped roster lists it, it is the tracked game or
# a [[games]] entry of live.toml, it is vouched for by hand in
# scripts/self-audit-names.txt (tracked) or $SELF_AUDIT_OUT/known-names.txt
# (this box), or the live database held three rows or more of it before
# the VOD — unless an earlier audit flagged it (MINTED or UNNAMED, kept in
# $SELF_AUDIT_OUT/flagged-names.txt, seeded from the log on first use). The
# live bot mints the same spellings day after day: without that exception
# "te Mano s Za if Dashl" counted as known from its third row, on the
# strength of its own earlier rows, and later audits stopped flagging it. A
# flagged name that is real goes in scripts/self-audit-names.txt.
#
# With no id: a VOD still on air (scripts/list-vods.sh --live, and the
# database's open live session) and a 0.0 h stub are skipped, and when every
# listed VOD is done the line says so with the count. An explicit id that is
# on air is refused.
#
# `--import` lands the pass with import-big20.sh --replace-live --deploy —
# only when the replay minted nothing (exit 3 when it did, 4 when the import
# fails; neither marks the VOD done). Live rows the replay lacks are kept by
# that import (a replay that misses a game must not take live's rows with
# it), and a live row under a minted name is never deleted here: those are
# listed with their ids for a hand DELETE. SELF_AUDIT_PASS=<dir> compares an
# existing pass instead of replaying (for a second look at a day).
#
# A replay that failed, or a pass with no closed session, is a failed audit:
# one line in the log, exit 1, and the VOD is not marked done, so the next
# run takes it again. Only one replay runs at a time ($SELF_AUDIT_OUT/
# .self-audit.lock); a second self-audit that would replay says so and
# exits 0.
#
# Environment: SELF_AUDIT_OUT (default self-audit/), SELF_AUDIT_PASS, LIVE
# (default ninja-gaiden.db), SELF_AUDIT_LOG (default logs/self-audit.log),
# SELF_AUDIT_ALERT, SELF_AUDIT_NICE (default 19), the rest as replay-big20.sh
# and import-big20.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
out=${SELF_AUDIT_OUT:-self-audit}
live=${LIVE:-ninja-gaiden.db}
log=${SELF_AUDIT_LOG:-logs/self-audit.log}
alert_at=${SELF_AUDIT_ALERT:-50}
mkdir -p "$out" "$(dirname "$log")"
import=false; id=""
for a in "$@"; do
  case "$a" in
    --import) import=true;;
    -*) echo "unknown option $a (usage: $0 [<vod_id>] [--import])" >&2; exit 1;;
    *) id=$a;;
  esac
done
channel=$(grep -E '^channel = ' live.toml | head -1 | sed 's/.*= *"\(.*\)".*/\1/')
tracked=$(grep -E '^name = ' live.toml | head -1 | sed 's/.*= *"\(.*\)".*/\1/')
q() { sqlite3 -separator '|' "$1" "$2"; }
sqlq() { printf %s "$1" | sed "s/'/''/g"; }
# Append to the log; echo as well to a terminal or a pipe, not to a file
# (cron sends stdout to logs/self-audit-cron.log, which then held every
# block twice, byte for byte).
if [ -t 1 ] || [ -p /dev/stdout ]; then echo_too=true; else echo_too=false; fi
say() { printf '%s\n' "$@" >> "$log"; if $echo_too; then printf '%s\n' "$@"; fi; }

# The broadcast on air: Twitch's word, and the live bot's open session.
on_air=$(scripts/list-vods.sh "$channel" --live 2>/dev/null || true)
open=$(q "$live" "SELECT COALESCE(MAX(vod_id),'') FROM sessions WHERE ended_at_ms IS NULL AND source='hls'")
if [ -n "$id" ] && [ -z "${SELF_AUDIT_PASS:-}" ] && { [ "$id" = "$on_air" ] || [ "$id" = "$open" ]; }; then
  echo "self-audit $id: still on air; audit it once the broadcast is over" >&2; exit 1
fi

if [ -z "$id" ]; then
  touch "$out/done.txt"
  listed=0; skipped=""
  while read -r vid date hours title; do
    [ -n "$vid" ] || continue
    listed=$((listed+1))
    if [ "$vid" = "$on_air" ] || [ "$vid" = "$open" ]; then skipped="$skipped, $vid on air"; continue; fi
    grep -qx "$vid" "$out/done.txt" && continue
    if [ "$hours" = "0.0" ]; then skipped="$skipped, $vid empty (0.0 h)"; continue; fi
    id=$vid; break
  done < <(scripts/list-vods.sh "$channel" 2>/dev/null)
  if [ -z "$id" ]; then
    if [ "$listed" = 0 ]; then
      say "self-audit ($(date -Is)): Twitch listed no VODs for $channel (list-vods.sh failed?)"
    else
      say "self-audit ($(date -Is)): nothing new to audit: all $listed listed VODs are done${skipped:+ or skipped (${skipped#, })}"
    fi
    exit 0
  fi
fi

pass=${SELF_AUDIT_PASS:-$out}
if [ -z "${SELF_AUDIT_PASS:-}" ]; then
  # One replay at a time. They run 8 to 14.5 hours (2953964521 took from
  # 04:30 to 18:56 on 2026-12-10), so for most of an audited day one is in
  # flight, and a second self-audit started by hand in that window picks the
  # same VOD (done.txt is written only at the end) and replay-big20.sh
  # deletes the database the first bot is still writing. Taken here, not at
  # the top: a SELF_AUDIT_PASS comparison replays nothing and need not wait
  # all day. The bot inherits the descriptor, so a self-audit killed while
  # its bot carries on still holds the lock, which is right: the pass is
  # still being written.
  exec 9> "$out/.self-audit.lock"
  flock -n 9 || { say "self-audit ${id} ($(date -Is)): another self-audit's replay (or a bot one left running) holds $out/.self-audit.lock; nothing done"; exit 0; }
  # The replay runs for hours and the next broadcast starts at 10:00 on the
  # same six cores: at nice 19 it takes only what the live bot leaves.
  BIG20_OUT="$out" BIG20_NICE="${SELF_AUDIT_NICE:-19}" scripts/replay-big20.sh "$id" > "$out/replay-$id.txt" 2>&1 || {
    say "self-audit $id: replay failed; not compared, not marked done (the next run tries it again); see $out/replay-$id.txt and $out/log-$id.txt"; exit 1; }
fi
db="$pass/vod-$id.db"
[ -f "$db" ] || { say "self-audit $id: no pass at $db"; exit 1; }
# A pass with no closed session did not finish, whatever its replay said,
# and is not a day to compare: the bot opens the database before anything
# else, so a lookup that failed at 04:30 leaves no session and a capture
# that died leaves one open. Compared, the first gave an empty span, the
# queries on it failed quietly and the block read LIVE-ONLY 0 REPLAY-ONLY 0
# before marking the VOD done, never to be audited again; the second died
# on sqlite's error with nothing in this log. import-marathons.sh and
# import-big20.sh refuse such a pass the same way (2026-12-16).
# A file sqlite cannot read (cut short, or with no schema in it) counts as
# no session: left to set -e, the failed query ended the script here with
# its error on stderr and, again, nothing in the log.
nsess=$(q "$db" "SELECT COUNT(*) FROM sessions" 2>/dev/null) || nsess=0
nopen=$(q "$db" "SELECT COUNT(*) FROM sessions WHERE ended_at_ms IS NULL" 2>/dev/null) || nopen="?"
if [ "$nsess" = 0 ] || [ "$nopen" != 0 ]; then
  say "self-audit $id: the replay did not finish ($nsess session(s), $nopen open in $db); not compared, not marked done"
  exit 1
fi

lo=$(q "$db" "SELECT MIN(started_at_ms) FROM sessions")
hi=$(q "$db" "SELECT MAX(ended_at_ms) FROM sessions")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
known=$work/known

# Names an earlier audit flagged; seeded once from the log's own lines.
flagged=$out/flagged-names.txt
if [ ! -f "$flagged" ]; then
  { grep -asE '^MINTED ' "$log" | sed -nE 's/^MINTED +(.*) \[[^]]*\] [^ ]+ [0-9:]+$/\1/p' || true
    grep -asE '^LIVE-ONLY .* UNNAMED$' "$log" | sed -nE 's/^LIVE-ONLY +id [0-9]+ (.*) \[[^]]*\] [^ ]+ -?[0-9]+s [0-9:]+ UNNAMED$/\1/p' || true
  } | sort -u > "$flagged"
fi
touch "$out/known-names.txt"
{ grep -v -e '^#' -e '^[[:space:]]*$' scripts/self-audit-names.txt || true
  awk '/^\[\[games\]\]/{g=1; next} /^\[/{g=0} g && /^name = /{sub(/^name = "/, ""); sub(/".*/, ""); print}' live.toml
  grep -hoE '^\s*"[^"]+",?\s*$' assets/*roster*.toml | sed 's/^[[:space:]]*"//; s/",\{0,1\}[[:space:]]*$//'
  q "$live" "SELECT game FROM runs WHERE started_at_ms < $lo GROUP BY game HAVING COUNT(*) >= 3" | grep -vxFf "$flagged" || true
  grep -v -e '^#' -e '^[[:space:]]*$' "$out/known-names.txt" || true
  echo "$tracked"; } | sort -u > "$known"
unknown() { grep -qxF -- "$1" "$known" && echo "" || echo " UNNAMED"; }

# What the replay is held against: the live bot's rows in the VOD's span,
# plus the rows of an import of this VOD when there is one. The imports are
# additive: import-big20.sh lands only the rows live lacked (with
# --replace-live it replaces live's practice rows, but never a row of the
# tracked game) and import-arcathlon.sh only the marathon, so on an imported
# day the site shows the union, and the import alone made every row live
# already had read as missed (37 and 33 REPLAY-ONLY on 2026-10-06 and 10-07,
# against 4 and 1 with the union).
rows="ss.source='hls' AND r.started_at_ms < $hi AND r.ended_at_ms > $lo"; against="live"
# The marathon import's sessions are told apart the way import-arcathlon.sh
# tells its own: a 'vod' session of this VOD whose every run is category
# 'Arcathlon'. Their rows stay among those a replay row may pair with, as
# they were, but are not walked below: this replay runs live.toml, which
# records nothing on a marathon board, so each of them could only ever read
# LIVE-ONLY. They are counted on a line of their own instead.
vod_sessions="FROM sessions s WHERE s.source='vod' AND s.vod_id='$(sqlq "$id")'"
is_marathon="EXISTS (SELECT 1 FROM runs x WHERE x.session_id=s.id)
  AND NOT EXISTS (SELECT 1 FROM runs x WHERE x.session_id=s.id AND x.category <> 'Arcathlon')"
imported=$(q "$live" "SELECT COALESCE(group_concat(s.id),'') $vod_sessions")
marathon=$(q "$live" "SELECT COALESCE(group_concat(s.id),'') $vod_sessions AND $is_marathon")
other=$(q "$live" "SELECT COALESCE(group_concat(s.id),'') $vod_sessions AND NOT ($is_marathon)")
walked=$rows
if [ -n "$imported" ]; then
  rows="(ss.id IN ($imported) OR ($walked))"
fi
if [ -n "$other" ]; then
  walked="(ss.id IN ($other) OR ($walked))"; against="live and the import (session $other)"
fi
nmarathon=$(q "$live" "SELECT COUNT(*) FROM runs WHERE session_id IN (${marathon:-NULL})")
# Two rows are counterparts when they are of the same game and category and,
# when both carry the timer's attempt number, have the same one, else start
# within thirty seconds; or they end on the same finish (to the millisecond:
# that outranks a counter misread on one side, Tiny Toon Adventures on
# 2026-11-16 finished 1828.54 s as attempt 4 live and 9 in the replay). Start times
# alone were too loose for the tracked game: two in three of its rows have
# another within thirty seconds, so a missed reset beside a captured one
# passed as matched.
match() { # <game> <category> <ls_attempt or empty> <final ms> <start ms>
  local near="ABS(started_at_ms - $5) < 30000"
  local fin="(outcome='finished' AND final_time_ms=$4 AND ABS(started_at_ms-$5) < 3600000)"
  local t="($near OR $fin)"
  if [ -n "$3" ]; then t="(ls_attempt = $3 OR (ls_attempt IS NULL AND $near) OR $fin)"; fi
  printf "game='%s' AND category='%s' AND %s" "$(sqlq "$1")" "$(sqlq "$2")" "$t"
}

rep=$work/rep
{
  echo "=== self-audit $id ($(date -Is)): $(q "$db" "SELECT COUNT(*) FROM runs") replay row(s), $(q "$live" "SELECT COUNT(*) FROM runs r JOIN sessions ss ON r.session_id=ss.id WHERE $walked") row(s) from $against"
  [ -n "$marathon" ] && echo "MARATHON    $nmarathon row(s) of the marathon import (session $marathon) set aside: this replay does not track a marathon board"
  # Replay rows: counterpart in live, or REPLAY-ONLY; a minted name is MINTED.
  while IFS='|' read -r rid game cat outcome fin s e att; do
    u=$(unknown "$game")
    [ -n "$u" ] && echo "MINTED      $game [$cat] $outcome $(date -u -d @$((s/1000)) +%H:%M:%S)"
    n=$(q "$live" "SELECT COUNT(*) FROM (SELECT r.* FROM runs r JOIN sessions ss ON r.session_id=ss.id WHERE $rows) WHERE $(match "$game" "$cat" "$att" "$fin" "$s")")
    [ "$n" = 0 ] && [ -z "$u" ] && echo "REPLAY-ONLY $game [$cat] $outcome $((fin/1000))s $(date -u -d @$((s/1000)) +%H:%M:%S)  (live missed it)"
  done < <(q "$db" "SELECT id, game, category, outcome, COALESCE(final_time_ms,0), started_at_ms, ended_at_ms, COALESCE(ls_attempt,'') FROM runs ORDER BY started_at_ms")
  # Live rows: counterpart in the replay, or LIVE-ONLY (UNNAMED when minted).
  while IFS='|' read -r lid game cat outcome fin s e att; do
    n=$(q "$db" "SELECT COUNT(*) FROM runs WHERE $(match "$game" "$cat" "$att" "$fin" "$s")")
    [ "$n" = 0 ] && echo "LIVE-ONLY   id $lid $game [$cat] $outcome $((fin/1000))s $(date -u -d @$((s/1000)) +%H:%M:%S)$(unknown "$game")"
  done < <(q "$live" "SELECT r.id, r.game, r.category, r.outcome, COALESCE(r.final_time_ms,0), r.started_at_ms, r.ended_at_ms, COALESCE(r.ls_attempt,'') FROM runs r JOIN sessions ss ON r.session_id=ss.id WHERE $walked ORDER BY r.started_at_ms")
  true # a loop ends on a failed test when its last row matched; not an error
} > "$rep"
lonly=$(grep -c '^LIVE-ONLY ' "$rep" || true)
unnamed=$(grep -c '^LIVE-ONLY .* UNNAMED$' "$rep" || true)
ronly=$(grep -c '^REPLAY-ONLY ' "$rep" || true)
minted=$(grep -c '^MINTED ' "$rep" || true)
# The names this audit flagged, distinct: a game on no roster yet is MINTED
# on every row of every day until someone vouches for it, so the summary
# names them once, and the alert counts each as one discrepancy rather than
# one per row (thirty rows of one new game are one thing to look at).
{ sed -nE 's/^MINTED +(.*) \[[^]]*\] [^ ]+ [0-9:]+$/\1/p' "$rep"
  sed -nE 's/^LIVE-ONLY +id [0-9]+ (.*) \[[^]]*\] [^ ]+ -?[0-9]+s [0-9:]+ UNNAMED$/\1/p' "$rep"
} | sort -u > "$work/names"
nnames=$(wc -l < "$work/names")
names=$(awk 'NR>1{printf ", "} {printf "%s", $0}' "$work/names")
score=$((lonly - unnamed + ronly + nnames))
summary="self-audit $id: LIVE-ONLY $lonly (UNNAMED $unnamed)  REPLAY-ONLY $ronly  MINTED $minted${marathon:+  MARATHON $nmarathon}  against $against${names:+  names to vouch for or fix ($nnames): $names}"
echo "$summary" >> "$rep"
mapfile -t lines < "$rep"
say "${lines[@]}"
# Remember what this audit flagged, so the name cannot vouch for itself later.
sort -u "$flagged" "$work/names" > "$work/flagged" && cat "$work/flagged" > "$flagged"
if [ "$score" -ge "$alert_at" ]; then
  { echo "$summary"; echo; head -40 "$rep"; [ "$(wc -l < "$rep")" -le 40 ] || echo "... (the whole block is in $log)"; } \
    | scripts/notify.sh "grindlog self-audit: $score discrepancies on VOD $id"
fi
if $import; then
  if [ "$minted" != 0 ]; then
    say "self-audit $id: the replay minted $minted name(s); not importing"; exit 3
  fi
  # The import's own last lines go in the log; a refused or failed import
  # stops here, before the VOD is marked done, so the next run tries again.
  st=0; imp=$(BIG20_OUT="$pass" scripts/import-big20.sh "$id" --replace-live --deploy 2>&1) || st=$?
  mapfile -t lines < <(printf '%s\n' "$imp" | tail -3)
  say "${lines[@]}"
  if [ "$st" != 0 ]; then say "self-audit $id: import-big20.sh failed (exit $st); not marked done"; exit 4; fi
fi
[ -z "${SELF_AUDIT_PASS:-}" ] && echo "$id" >> "$out/done.txt"
exit 0
