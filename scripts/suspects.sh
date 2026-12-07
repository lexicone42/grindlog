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
# pb         a finish under the personal best he has posted on speedrun.com
#            for that game and category (bench/personal-bests.tsv, written
#            by scripts/fetch-pbs.sh; no file, no rule): by 1% or more when
#            the posted run was made on or after the day of the finish (he
#            went on to post a slower one), by 10% or more when it is older
#            (he may not have submitted since), and by 15% or more against
#            the fastest category he has posted when the row's own category
#            is not one of them. This is the one rule measured against a
#            time the bot did not read: Monster Party 2026-10-28, "finished
#            16:23.20" the day before he posted 17:58. Names are matched
#            without case, punctuation, "(NES)" and the words the, a, and, n.
#
# posted     the other side of the same file: a best he posted, made while
#            the bot was recording (a session within the two days up to the
#            posted date, which runs a day ahead of the box's), with no
#            finish of that game within two seconds or 0.3% of it on those
#            days. Only for a game the database has a row of. The line names
#            the nearest row when one is within 1%: his Flintstones
#            best of 2026-10-21, 17:37.38, is in the database as a reset at
#            17:37.91. Dated the day before the posted date.
#            A best the leaderboard does not take from his timer (a sum of
#            in-game times) is listed in assets/pb-not-timer.tsv and left
#            out (NG_PB_SKIP names another list).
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

# The posted personal bests, as rows for the query: one per (game, category)
# of the database's timed finishes that the file has a name for, in the
# database's own spellings. The file's category when the two match, else the
# game's fastest posted category (exact = 0).
PB=${NG_PB_FILE:-bench/personal-bests.tsv}
pb_rows="SELECT NULL, NULL, NULL, NULL, NULL, NULL, NULL WHERE 0"
if [ -r "$PB" ]; then
  matched=$(sqlite3 -readonly -cmd '.timeout 5000' -separator $'\t' "$DB" "
      SELECT DISTINCT game, category FROM runs
      WHERE outcome = 'finished' AND category NOT IN ('Arcathlon', 'Traditional') AND category NOT LIKE 'Big 20%'" 2>/dev/null \
    | awk -F'\t' -v q="'" '
        function norm(s) {
          s = tolower(s); gsub(/\((nes|famicom|fc|fds)\)/, " ", s); gsub(/[^a-z0-9]+/, " ", s)
          s = " " s " "; gsub(/ (the|a|and|n) /, " ", s); gsub(/ (the|a|and|n) /, " ", s)
          gsub(/ +/, " ", s); sub(/^ /, "", s); sub(/ $/, "", s); return s
        }
        function clock(sec,   h, m) {
          h = int(sec / 3600); m = int(sec % 3600 / 60)
          return (h ? h ":" sprintf("%02d", m) : m) ":" sprintf("%02d", int(sec % 60))
        }
        function lit(s) { gsub(q, q q, s); return q s q }
        NR == FNR {
          if ($0 ~ /^#/ || $3 + 0 <= 0) next
          g = norm($1); k = g SUBSEP norm($2)
          if (!(k in secs) || $3 + 0 < secs[k]) { secs[k] = $3 + 0; day[k] = $4; cat[k] = $2 }
          if (!(g in best) || $3 + 0 < secs[best[g]]) best[g] = k
          next
        }
        {
          g = norm($1); k = g SUBSEP norm($2); exact = 1
          if (!(k in secs)) { if (!(g in best)) next; k = best[g]; exact = 0 }
          printf "%sSELECT %s, %s, %d, %s, %s, %s, %d", (n++ ? " UNION ALL " : ""), lit($1), lit($2),
                 secs[k] * 1000, lit(day[k]), lit(cat[k]), lit(clock(secs[k])), exact
        }' "$PB" -)
  [ -n "$matched" ] && pb_rows=$matched
fi

# The same file the other way round, for rule `posted`: every posted best,
# of a game the database has a row of, under its spelling.
SKIP=${NG_PB_SKIP:-assets/pb-not-timer.tsv}
[ -r "$SKIP" ] || SKIP=
posted_rows="SELECT NULL, NULL, NULL, NULL, NULL WHERE 0"
if [ -r "$PB" ]; then
  listed=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" "SELECT DISTINCT game FROM runs" 2>/dev/null \
    | awk -F'\t' -v q="'" -v skipfile="$SKIP" '
        function norm(s) {
          s = tolower(s); gsub(/\((nes|famicom|fc|fds)\)/, " ", s); gsub(/[^a-z0-9]+/, " ", s)
          s = " " s " "; gsub(/ (the|a|and|n) /, " ", s); gsub(/ (the|a|and|n) /, " ", s)
          gsub(/ +/, " ", s); sub(/^ /, "", s); sub(/ $/, "", s); return s
        }
        function clock(sec,   h, m) {
          h = int(sec / 3600); m = int(sec % 3600 / 60)
          return (h ? h ":" sprintf("%02d", m) : m) ":" sprintf("%02d", int(sec % 60))
        }
        function lit(s) { gsub(q, q q, s); return q s q }
        BEGIN {
          while (skipfile != "" && (getline line < skipfile) > 0) {
            if (line ~ /^#/ || split(line, f, "\t") < 2) continue
            skip[norm(f[1]) SUBSEP norm(f[2])] = 1
          }
        }
        NR == FNR { name[norm($0)] = $0; next }
        /^#/ || $3 + 0 <= 0 || $4 !~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/ { next }
        {
          g = norm($1)
          if (!(g in name) || (g SUBSEP norm($2)) in skip) next
          printf "%sSELECT %s, %d, %s, %s, %s", (n++ ? " UNION ALL " : ""), lit(name[g]),
                 $3 * 1000, lit($4), lit($2), lit(clock($3))
        }' - "$PB")
  [ -n "$listed" ] && posted_rows=$listed
fi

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
pb(game, category, ms, day, cat, clock, exact) AS ($pb_rows),
posted(game, ms, day, cat, clock) AS ($posted_rows),
posted_seen(game, ms, day) AS (
  SELECT DISTINCT p.game, p.ms, p.day
  FROM posted p JOIN sessions s
    ON date(s.started_at_ms / 1000, 'unixepoch', 'localtime') BETWEEN date(p.day, '-2 day') AND p.day
),
posted_matched(game, ms, day) AS (
  SELECT DISTINCT p.game, p.ms, p.day
  FROM posted p JOIN runs r
    ON r.game = p.game AND r.outcome = 'finished'
   AND date(r.started_at_ms / 1000, 'unixepoch', 'localtime') BETWEEN date(p.day, '-2 day') AND p.day
   AND abs(r.final_time_ms - p.ms) <= max(2000, p.ms * 3 / 1000)
),
posted_near(game, ms, day, what, k) AS (
  SELECT p.game, p.ms, p.day, 'run ' || r.id || ' is a ' || r.outcome || ' at ' || f.clock,
         row_number() OVER (PARTITION BY p.game, p.ms, p.day
                            ORDER BY abs(coalesce(r.final_time_ms, r.last_timer_ms) - p.ms), r.id)
  FROM posted p JOIN runs r
    ON r.game = p.game
   AND date(r.started_at_ms / 1000, 'unixepoch', 'localtime') BETWEEN date(p.day, '-2 day') AND p.day
   AND abs(coalesce(r.final_time_ms, r.last_timer_ms) - p.ms) * 100 <= p.ms
  JOIN fmt f ON f.id = r.id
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
  SELECT r.started_at_ms, 'pb', r.game, r.category,
         'run ' || r.id || ' finished ' || f.clock || ', '
         || max(1, CAST(round(100 - 100.0 * r.final_time_ms / p.ms) AS INTEGER)) || '% under the ' || p.clock
         || ' he posted on speedrun.com (' || p.cat || ', run ' || p.day || ')'
  FROM timed r JOIN pb p ON p.game = r.game AND p.category = r.category JOIN fmt f ON f.id = r.id
  WHERE r.outcome = 'finished' AND r.final_time_ms IS NOT NULL
    AND ((p.exact = 1 AND p.day >= date(r.started_at_ms / 1000, 'unixepoch', 'localtime')
          AND r.final_time_ms * 100 <= p.ms * 99)
         OR (p.exact = 1 AND r.final_time_ms * 10 <= p.ms * 9)
         OR (p.exact = 0 AND r.final_time_ms * 100 <= p.ms * 85))
  UNION ALL
  SELECT CAST(strftime('%s', p.day || ' 12:00:00', '-1 day', 'utc') AS INTEGER) * 1000, 'posted', p.game, p.cat,
         'he posted ' || p.clock || ' (run ' || p.day || ') and no finish recorded then matches it; '
         || coalesce(n.what, 'no row of those days is near it')
  FROM posted p
  JOIN posted_seen s ON s.game = p.game AND s.ms = p.ms AND s.day = p.day
  LEFT JOIN posted_matched m ON m.game = p.game AND m.ms = p.ms AND m.day = p.day
  LEFT JOIN posted_near n ON n.game = p.game AND n.ms = p.ms AND n.day = p.day AND n.k = 1
  WHERE m.game IS NULL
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
