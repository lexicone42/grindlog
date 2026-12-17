#!/usr/bin/env bash
# Import ONE completed per-VOD backfill database into the live database in
# place: the live db's rows for the broadcast day(s) that VOD covers (live
# capture or an earlier pass) are replaced by the VOD's sessions, runs and
# splits. Runs inside a transaction, so the live bot can keep the db open.
#
#   ./scripts/import-vod.sh <vod_id> [--deploy] [--force]
#
# This is the path the backfill lands through: import-when-done.sh calls it
# per VOD as each chain finishes. merge-backfill.sh is the full chronological
# rebuild into a fresh database; it copies splits verbatim and does not apply
# the final-act normalisation below, so a rebuild from per-VOD databases
# written by an older binary brings back the misread final-act gold this
# script removes.
#
# Before replacing anything it compares the incoming pass with the rows it
# would delete (the runs of those days in the games and categories the pass
# holds; other games' runs that day are left alone and not counted) and
# refuses, exit 3, when the incoming day would have fewer than 90% of those
# runs or of their numbered runs: a pass that died partway, or a binary that
# stopped reading a theme, must not overwrite a fuller day. `--force`
# replaces anyway (a day whose earlier rows were phantom fragments really is
# thinner when read right); both counts and the spans are printed either way.
#
# It never imports into the real live database while a session there is
# still open on (or before) the last day the VOD covers, exit 2: that is the
# bot capturing now, and replacing the day would delete its session row and
# the runs it has filed today. Against a copy (LIVE=...) an open session is
# only the moment the copy was taken, so the import goes ahead; either way
# an open session is never deleted.
#
# Not everything it touches is confined to those days: every finished run's
# final-act split is set to its finish time and last-row splits on runs that
# never finished are dropped; attempt_number is renumbered chronologically
# across the whole database; then fill-run-numbers.sh runs on it. Days are
# the machine's local dates, so a VOD that crosses midnight replaces both.
# The transaction and fill-run-numbers.sh run under the site build's lock
# (.build-site.lock, the one build-site.sh holds; waits up to 120 s), so an
# import cannot commit in the middle of a build that is reading the database
# for the per-day feed. LIVE=<path> targets another database (a copy, for a
# dry run); `--deploy` is then skipped with a line saying so, because
# deploy-site.sh builds from ninja-gaiden.db whatever LIVE says. Exits 1
# when the per-VOD database is missing, 2 while its session or the live
# bot's is still open, 3 when the gate above refuses, 4 when the lock could
# not be taken in time.
set -euo pipefail
cd "$(dirname "$0")/.."
LIVE="${LIVE:-ninja-gaiden.db}"   # override for a dry run on a copy
id="" deploy=false force=false
for a in "$@"; do
  case "$a" in
    --deploy) deploy=true;;
    --force) force=true;;
    -*) echo "unknown option $a (usage: $0 <vod_id> [--deploy] [--force])"; exit 1;;
    *) id="$a";;
  esac
done
[ -n "$id" ] || { echo "usage: $0 <vod_id> [--deploy] [--force]"; exit 1; }
f="backfill-db/vod-$id.db"
[ -f "$f" ] || { echo "no $f"; exit 1; }

open=$(sqlite3 "$f" "SELECT COUNT(*) FROM sessions WHERE ended_at_ms IS NULL")
done_=$(sqlite3 "$f" "SELECT COUNT(*) FROM sessions WHERE ended_at_ms IS NOT NULL")
if [ "$open" != "0" ] || [ "$done_" = "0" ]; then
  echo "vod $id is not complete yet ($done_ closed, $open open session(s))"; exit 2
fi
days=$(sqlite3 "$f" "SELECT GROUP_CONCAT(DISTINCT quote(date(started_at_ms/1000,'unixepoch','localtime'))) FROM sessions")
last_day=$(sqlite3 "$f" "SELECT MAX(date(started_at_ms/1000,'unixepoch','localtime')) FROM sessions")
in_day="date(started_at_ms/1000,'unixepoch','localtime') IN ($days)"
# The import's own scope: the pass's (game, category) pairs, the same as the
# DELETEs in the transaction below. Needs the per-VOD database attached as s.
in_pass="(game, category) IN (SELECT DISTINCT game, category FROM s.runs)"
is_live=false
[ "$(realpath -m -- "$LIVE")" = "$(realpath -m -- ninja-gaiden.db)" ] && is_live=true

# The on-air guard (2026-12-16 review). import-arcathlon.sh and
# import-big20.sh had one and this did not: the day-wipe below took every
# session of the VOD's dates with no run left, open or not, so a finished
# morning VOD imported while he was live again that afternoon would delete
# the bot's open hls session (runs.session_id has no foreign key, so the bot
# would carry on filing runs against a dangling id, and healthcheck.sh and
# deploy-if-live.sh would lose the open row they look for) along with the
# runs it had filed that day. Not seen happen: the path has been quiet since
# 2026-09-04, and the live database has one day with hls sessions of two
# VODs. A session opened on or before the last day the VOD
# covers can hold runs of those days, even across midnight. Exit 2, so
# import-when-done.sh retries it every two minutes until the broadcast ends;
# a session a crashed bot left open is closed at the bot's next start.
if $is_live; then
  onair=$(sqlite3 -cmd '.timeout 10000' "$LIVE" \
    "SELECT COUNT(*) FROM sessions WHERE ended_at_ms IS NULL
       AND date(started_at_ms/1000,'unixepoch','localtime') <= '$last_day'")
  if [ "$onair" != "0" ]; then
    echo "!!! $LIVE has $onair open session(s) from on or before $last_day: the bot is capturing a day this import would replace;" \
         "import vod $id once the broadcast has ended"
    exit 2
  fi
fi

# The gate: the incoming pass against the rows of the live database the
# import would delete, and so restore: the same days AND the same (game,
# category) pairs. It counted the whole day until 2026-12-16, so on any of
# the 101 days that also hold another game (practice, a marathon) a correct
# Ninja Gaiden pass was measured against Ninja Gaiden plus everything else,
# refused, and the printed remedy was --force. Spans are first session start
# to last session end over the whole day (sessions are not per game; an open
# live session counts to now); hours are printed to a tenth.
hours() { printf '%d.%d h' $(($1 / 3600000)) $(($1 % 3600000 * 10 / 3600000)); }
pct() { if [ "$2" -gt 0 ]; then echo "$(($1 * 100 / $2))%"; else echo "n/a"; fi; }
read -r new_runs new_fin new_num new_span < <(sqlite3 -separator ' ' "$f" \
  "SELECT (SELECT COUNT(*) FROM runs), (SELECT IFNULL(SUM(outcome='finished'),0) FROM runs), (SELECT COUNT(ls_attempt) FROM runs),
          (SELECT IFNULL(MAX(ended_at_ms) - MIN(started_at_ms), 0) FROM sessions)")
read -r old_runs old_fin old_num old_span old_other < <(sqlite3 -separator ' ' "$LIVE" \
  "ATTACH '$f' AS s;
   SELECT (SELECT COUNT(*) FROM runs WHERE $in_day AND $in_pass),
          (SELECT IFNULL(SUM(outcome='finished'),0) FROM runs WHERE $in_day AND $in_pass),
          (SELECT COUNT(ls_attempt) FROM runs WHERE $in_day AND $in_pass),
          (SELECT IFNULL(MAX(COALESCE(ended_at_ms, strftime('%s','now')*1000)) - MIN(started_at_ms), 0) FROM main.sessions WHERE $in_day),
          (SELECT COUNT(*) FROM runs WHERE $in_day AND NOT $in_pass)")
echo "vod $id covers $days: $new_runs runs, $new_fin finished, $new_num numbered, sessions span $(hours "$new_span")"
echo "replacing in $LIVE: $old_runs runs, $old_fin finished, $old_num numbered, sessions span $(hours "$old_span")" \
     "(incoming: $(pct "$new_runs" "$old_runs") of the runs, $(pct "$new_num" "$old_num") of the numbered, $(pct "$new_span" "$old_span") of the span);" \
     "$old_other run(s) of other games or categories those days are left alone"
if [ $((new_runs * 10)) -lt $((old_runs * 9)) ] || [ $((new_num * 10)) -lt $((old_num * 9)) ]; then
  if $force; then
    echo "gate: the incoming day is thinner than the one in $LIVE; --force given, replacing anyway"
  else
    echo "!!! refusing to replace a fuller day with a thinner pass (under 90% of the runs or numbered runs);" \
         "re-run the VOD, or \`$0 $id --force\` to replace anyway"
    exit 3
  fi
fi

# Capture-health and VOD columns exist only in databases written by newer
# binaries. A VOD session's id and broadcast start are recoverable either
# way: the label is "vod <id>" and the session starts at the broadcast start.
have=$(sqlite3 "$f" "SELECT GROUP_CONCAT(name) FROM pragma_table_info('sessions')")
hc=""
for c in frames parsed probing relocks counter_reads events vod_id vod_created_at_ms; do
  case ",$have," in
    *",$c,"*) hc+="$c, ";;
    *) case $c in
         vod_id) hc+="CASE WHEN source = 'vod' THEN substr(label, 5) END AS vod_id, ";;
         vod_created_at_ms) hc+="CASE WHEN source = 'vod' THEN started_at_ms END AS vod_created_at_ms, ";;
         *) hc+="NULL AS $c, ";;
       esac;;
  esac
done
hc="${hc%, }"

# The site build's lock, for the transaction and the run-number fill: a build
# in progress reads the database in several queries and the per-day feed's
# files must all come from one state of it. Released before any deploy below,
# which takes the same lock in build-site.sh.
exec 9> .build-site.lock
flock -w 120 9 || { echo "!!! could not take .build-site.lock within 120 s (a site build stuck?); not importing"; exit 4; }

# SQL on stdin, so -bail is required: WITHOUT it the CLI reports an error on
# stdin and carries on with the next statement, reaching the COMMIT and
# making the day-wipe DELETEs permanent (it does exit 1 at the end). With
# -bail it stops at the error, the transaction rolls back when the
# connection closes, and the exit is non-zero. SQL given as one argument
# stops at its first error without -bail. This comment said the opposite
# until 2026-12-16; checked then with sqlite3 3.54.1 on a scratch table
# (BEGIN; DELETE; a failing INSERT; COMMIT): stdin without -bail emptied the
# table, stdin with -bail and the argument form both left it whole.
sqlite3 -bail "$LIVE" <<SQL
  PRAGMA busy_timeout = 20000;
  BEGIN IMMEDIATE;
  ATTACH '$f' AS s;
  -- Replace this pass of the day, not the whole day.
  --
  -- These three deletes were keyed on the local date alone, and the pass
  -- that follows only restores the games THIS per-VOD database holds. Since
  -- marathon runs were imported that is no longer everything: 30 days carry
  -- both a Ninja Gaiden grind and a ten-game Arcathlon FROM THE SAME
  -- BROADCAST, so replacing a day here deletes ten games that no Ninja
  -- Gaiden pass can put back. The mirror case is documented — it is why
  -- import-arcathlon.sh exists and says "this is NOT import-vod.sh" — but
  -- nobody wrote down that the ordinary direction is destructive too, and
  -- the thinner-pass gate does not catch it: on 2026-08-24 the marathon
  -- rows pad the day enough that the gate PASSES and ten games go.
  --
  -- So: only the (game, category) pairs this VOD's pass actually restores.
  DELETE FROM splits WHERE run_id IN (
    SELECT id FROM runs WHERE date(started_at_ms/1000,'unixepoch','localtime') IN ($days)
      AND (game, category) IN (SELECT DISTINCT game, category FROM s.runs));
  DELETE FROM runs WHERE date(started_at_ms/1000,'unixepoch','localtime') IN ($days)
    AND (game, category) IN (SELECT DISTINCT game, category FROM s.runs);
  -- A session only goes if nothing of it survived the delete above; a
  -- marathon session shares the day and must keep its rows. And never an
  -- open one: that is a bot capturing (the guard above refuses the real
  -- database then; in a copy it is the moment the copy was taken).
  DELETE FROM sessions WHERE date(started_at_ms/1000,'unixepoch','localtime') IN ($days)
    AND ended_at_ms IS NOT NULL
    AND id NOT IN (SELECT session_id FROM runs WHERE session_id IS NOT NULL);
  INSERT INTO sessions (started_at_ms, ended_at_ms, source, label, tag, frames, parsed, probing, relocks, counter_reads, events, vod_id, vod_created_at_ms)
    SELECT started_at_ms, ended_at_ms, source, label, tag, $hc FROM s.sessions ORDER BY id;
  -- Sessions/runs are matched back by start time (unique within one VOD).
  INSERT INTO runs (game, category, attempt_number, started_at_ms, ended_at_ms, outcome, reset_reason,
                    final_time_ms, last_timer_ms, ls_attempt, session_id)
    SELECT r.game, r.category, 0, r.started_at_ms, r.ended_at_ms, r.outcome, r.reset_reason,
           r.final_time_ms, r.last_timer_ms, r.ls_attempt,
           (SELECT m.id FROM main.sessions m JOIN s.sessions ss ON ss.id = r.session_id
             WHERE m.started_at_ms = ss.started_at_ms AND m.source = ss.source)
    FROM s.runs r ORDER BY r.started_at_ms, r.id;
  INSERT INTO splits (run_id, act_index, act_name, cumulative_ms, segment_ms)
    SELECT (SELECT m.id FROM main.runs m
             WHERE m.started_at_ms = sr.started_at_ms
               AND m.session_id = (SELECT m2.id FROM main.sessions m2 JOIN s.sessions ss ON ss.id = sr.session_id
                                    WHERE m2.started_at_ms = ss.started_at_ms AND m2.source = ss.source)),
           sp.act_index, sp.act_name, sp.cumulative_ms, sp.segment_ms
    FROM s.splits sp JOIN s.runs sr ON sr.id = sp.run_id;
  -- The final act's split IS the finish. Older per-VOD databases carry the
  -- column's reading for that row (a misread comparison value), which made
  -- an impossible gold; normalise every finished run's last row to its
  -- finish time, and drop last-row splits on runs that never finished.
  -- Scoped three ways, and it was scoped none of them:
  --   * MAX(act_index) PER RUN, not over the whole splits table. A run that
  --     recorded fewer acts had a middle row treated as its last.
  --   * only runs of the DAYS being replaced. Without that this rewrote
  --     every finished run in the database, including live-captured rows
  --     from months later: six runs still carry a final segment equal to
  --     the whole run because a July import reached a September row.
  --   * segment_ms stays NULL when the previous act is unknown. The
  --     producer (db::insert_splits) writes NULL there ON PURPOSE so an
  --     unknown segment is absent rather than wrong; COALESCE(...,0) turned
  --     that deliberate NULL into "the segment is the entire run".
  UPDATE splits SET
    cumulative_ms = (SELECT r.final_time_ms FROM runs r WHERE r.id = splits.run_id),
    segment_ms = CASE
      WHEN (SELECT p.cumulative_ms FROM splits p WHERE p.run_id = splits.run_id
             AND p.act_index = (SELECT MAX(x.act_index) FROM splits x WHERE x.run_id = splits.run_id) - 1) IS NULL
      THEN NULL
      ELSE (SELECT r.final_time_ms FROM runs r WHERE r.id = splits.run_id)
         - (SELECT p.cumulative_ms FROM splits p WHERE p.run_id = splits.run_id
             AND p.act_index = (SELECT MAX(x.act_index) FROM splits x WHERE x.run_id = splits.run_id) - 1)
    END
  WHERE act_index = (SELECT MAX(x.act_index) FROM splits x WHERE x.run_id = splits.run_id)
    AND run_id IN (SELECT id FROM runs WHERE outcome = 'finished' AND final_time_ms IS NOT NULL
                     AND date(started_at_ms/1000,'unixepoch','localtime') IN ($days));
  DELETE FROM splits WHERE id IN (
    SELECT s.id FROM splits s JOIN runs r ON r.id = s.run_id
    WHERE s.act_index = (SELECT MAX(x.act_index) FROM splits x WHERE x.run_id = s.run_id)
      AND r.outcome != 'finished'
      AND date(r.started_at_ms/1000,'unixepoch','localtime') IN ($days));
  -- chronological attempt numbers across the whole db
  UPDATE runs SET attempt_number = (
    SELECT COUNT(*) FROM runs r2 WHERE r2.game = runs.game AND r2.category = runs.category
      AND (r2.started_at_ms < runs.started_at_ms OR (r2.started_at_ms = runs.started_at_ms AND r2.id <= runs.id)));
  COMMIT;
  DETACH s;
SQL

./scripts/fill-run-numbers.sh "$LIVE"
exec 9>&-
echo "now in $LIVE for $days: $(sqlite3 "$LIVE" "SELECT COUNT(*)||' runs, '||SUM(outcome='finished')||' finished, '||COUNT(ls_attempt)||' numbered, best '||IFNULL(printf('%d:%05.2f', MIN(final_time_ms)/60000, (MIN(final_time_ms)%60000)/1000.0), '-') FROM runs WHERE date(started_at_ms/1000,'unixepoch','localtime') IN ($days)")"

# deploy-site.sh builds from ninja-gaiden.db whatever LIVE says, so a
# rehearsal on a copy must not publish: the site would show none of what was
# just rehearsed. import-marathons.sh has skipped it the same way since it
# was written.
if $deploy && ! $is_live; then
  echo "--deploy ignored: LIVE is $LIVE, and the site is built from ninja-gaiden.db"
  deploy=false
fi
if $deploy; then
  ./scripts/deploy-site.sh
fi
