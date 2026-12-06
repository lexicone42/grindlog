#!/usr/bin/env bash
# Rows of the database that have the shape of a known recording defect, found
# from the rows alone: no video, no replay.
#
#   scripts/suspects.sh [--day YYYY-MM-DD | --days N | --all]   # default: --days 2
#
# The nightly self-audit replays a broadcast on the deployed build, so a
# defect in the build passes its own audit: the hour rollover filed a long
# run as a reset and a short finish for five weeks, and every row it broke
# was found by a person reading the site. Each of those rows had a shape a
# query can see. This prints one line per suspect:
#
#   SUSPECT <rule> <day> <game> [<category>]: <ids and what they hold>
#
# rollover   a reset whose last reading is within ten seconds under a whole
#            ten minutes (an hour is one), with a run of the same game
#            starting within fifteen seconds of it. A pane that drops its
#            leading digit reads 0:00.21 after 59:59.77 (or 0:03 after 9:59
#            where the crop clips the "1"), and the tracker files a reset and
#            a new run. Gargoyle's Quest II 2026-11-05: reset at 59:59.77,
#            then "finished 18:02.69" for a run of 1:18:02.69.
# period     a run that starts a whole ten minutes or hour (to two seconds)
#            after a reset of the same game began, that reset's last reading
#            being within thirty seconds of the same period: the same defect
#            where the tracker resynchronised instead of zeroing.
# short      a finish under 60% of the median of the game's finishes
#            (four or more of them). An abandoned run filed as a finish:
#            Gargoyle's Quest II 2026-11-06, "finished 20:30.87" in split 3
#            of 7, his others being over an hour.
# overlap    a row that starts more than two seconds inside another row of
#            the same session, or two rows of one session starting within
#            two seconds of each other: a phantom or a double filing (New
#            Ghostbusters II 2026-10-28, an 8-second reset inside a run).
#
# A suspect is a row to look at, not a wrong row: a real reset at 9:55
# followed by a quick restart is a "rollover" by this rule. Board-tracked
# rows (categories Arcathlon, Traditional and Big 20 ...) are left out of
# rollover, period and overlap: their times come from a board's rows, not
# from a timer, and a race's practice rows overlap the run they belong to.
#
# The window is by the box's local day, like the site's. --day is one day,
# --days N the last N days including today, --all everything. The last line
# is always `suspects: N in <window>`. Reads the database read-only (NG_DB
# overrides ninja-gaiden.db). Exit status: 0 whatever it finds, 2 for bad
# arguments, 1 when the database cannot be read.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
DB=${NG_DB:-ninja-gaiden.db}
mode=days n=2 day=
while [ $# -gt 0 ]; do
  case $1 in
    --day) day=$(date -d "${2:-}" +%F 2>/dev/null) || { echo "--day takes a date" >&2; exit 2; }; mode=day; shift ;;
    --days) n=${2:-}; case $n in ''|*[!0-9]*) echo "--days takes a number" >&2; exit 2 ;; esac; mode=days; shift ;;
    --all) mode=all ;;
    -h|--help) sed -n '2,/^set -uo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done
case $mode in
  day) from=$(date -d "$day 00:00" +%s); to=$(date -d "$(date -d "$day + 1 day" +%F) 00:00" +%s); window=$day ;;
  days) [ "$n" -ge 1 ] || { echo "--days takes a number from 1" >&2; exit 2; }
        from=$(date -d "$(date -d "today - $((n - 1)) day" +%F) 00:00" +%s); to=$(date -d "tomorrow 00:00" +%s)
        window="the last $n day(s)" ;;
  all) from=0; to=$(date -d "tomorrow 00:00" +%s); window="the whole database" ;;
esac
[ -r "$DB" ] || { echo "suspects: cannot read $DB" >&2; exit 1; }

out=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" "
WITH w AS (SELECT $from * 1000 AS f, $to * 1000 AS t),
timed AS (
  SELECT * FROM runs
  WHERE category NOT IN ('Arcathlon', 'Traditional') AND category NOT LIKE 'Big 20%'
),
fmt(id, clock) AS (
  SELECT id, CASE WHEN ms IS NULL THEN '?' ELSE
           CASE WHEN ms >= 3600000 THEN (ms / 3600000) || ':' || printf('%02d', ms % 3600000 / 60000)
                ELSE (ms / 60000) || '' END
           || ':' || printf('%02d.%02d', ms % 60000 / 1000, ms % 1000 / 10) END
  FROM (SELECT id, coalesce(final_time_ms, last_timer_ms) AS ms FROM runs)
),
found(at_ms, rule, game, category, what) AS (
  SELECT a.started_at_ms, 'rollover', a.game, a.category,
         'run ' || a.id || ' reset at ' || fa.clock || ', run ' || b.id || ' starts '
         || printf('%.1f', (b.started_at_ms - a.ended_at_ms) / 1000.0) || ' s later ('
         || b.outcome || ' ' || fb.clock || ')'
  FROM timed a JOIN timed b ON b.game = a.game AND b.category = a.category AND b.id <> a.id
       AND b.started_at_ms BETWEEN a.ended_at_ms - 5000 AND a.ended_at_ms + 15000
       AND b.started_at_ms > a.started_at_ms
  JOIN fmt fa ON fa.id = a.id JOIN fmt fb ON fb.id = b.id
  WHERE a.outcome = 'reset' AND a.last_timer_ms >= 590000 AND a.last_timer_ms % 600000 >= 590000
  UNION ALL
  SELECT a.started_at_ms, 'period', a.game, a.category,
         'run ' || a.id || ' reset at ' || fa.clock || ', run ' || b.id || ' starts '
         || ((b.started_at_ms - a.started_at_ms + 1000) / 600000 * 10) || ' min after it began ('
         || b.outcome || ' ' || fb.clock || ')'
  FROM timed a JOIN timed b ON b.game = a.game AND b.category = a.category AND b.id <> a.id
       AND b.started_at_ms > a.started_at_ms AND b.started_at_ms <= a.started_at_ms + 36000000
       AND (b.started_at_ms - a.started_at_ms + 2000) % 600000 <= 4000
       AND (b.started_at_ms - a.started_at_ms + 2000) / 600000 >= 1
       AND abs(a.last_timer_ms - (b.started_at_ms - a.started_at_ms + 2000) / 600000 * 600000) <= 30000
  JOIN fmt fa ON fa.id = a.id JOIN fmt fb ON fb.id = b.id
  WHERE a.outcome = 'reset'
    AND NOT (a.last_timer_ms % 600000 >= 590000
             AND b.started_at_ms BETWEEN a.ended_at_ms - 5000 AND a.ended_at_ms + 15000)
  UNION ALL
  SELECT r.started_at_ms, 'short', r.game, r.category,
         'run ' || r.id || ' finished ' || f.clock || ', the median of its ' || (m.n - 1) || ' other finishes is '
         || (m.med / 60000) || ' min'
  FROM runs r JOIN fmt f ON f.id = r.id
  JOIN (
    SELECT game, category, max(n) AS n, max(CASE WHEN k = (n + 1) / 2 THEN final_time_ms END) AS med
    FROM (SELECT game, category, final_time_ms,
                 row_number() OVER (PARTITION BY game, category ORDER BY final_time_ms DESC) AS k,
                 count(*) OVER (PARTITION BY game, category) AS n
          FROM runs WHERE outcome = 'finished' AND final_time_ms IS NOT NULL)
    GROUP BY game, category
  ) m ON m.game = r.game AND m.category = r.category
  WHERE r.outcome = 'finished' AND m.n >= 4 AND r.final_time_ms * 10 < m.med * 6
  UNION ALL
  SELECT b.started_at_ms, 'overlap', b.game, b.category,
         'run ' || b.id || ' (' || b.outcome || ' ' || fb.clock || ') starts '
         || printf('%.1f', (b.started_at_ms - a.started_at_ms) / 1000.0) || ' s into run ' || a.id
         || ' (' || a.game || ', ' || a.outcome || ' ' || fa.clock || ')'
  FROM timed a JOIN timed b ON b.session_id = a.session_id AND b.id <> a.id
       AND ((b.started_at_ms > a.started_at_ms + 2000 AND b.started_at_ms < a.ended_at_ms - 2000)
            OR (abs(b.started_at_ms - a.started_at_ms) <= 2000 AND b.id > a.id))
  JOIN fmt fa ON fa.id = a.id JOIN fmt fb ON fb.id = b.id
)
SELECT 'SUSPECT ' || rule || ' ' || date(at_ms / 1000, 'unixepoch', 'localtime') || ' ' || game
       || ' [' || category || ']: ' || what
FROM found, w
WHERE at_ms >= w.f AND at_ms < w.t
ORDER BY at_ms, rule;
" 2>&1) || { echo "suspects: the query failed: $out" >&2; exit 1; }
[ -n "$out" ] && printf '%s\n' "$out"
echo "suspects: $(grep -c '^SUSPECT ' <<< "$out") in $window"
exit 0
