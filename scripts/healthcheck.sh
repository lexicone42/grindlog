#!/usr/bin/env bash
# Dead-man check for the live deployment, for a ten-minute cron (see
# crontab.example). Each pass reads nineteen signals:
#
#   database      ninja-gaiden.db opens and answers a query
#   tracker-churn at most two board-tracker rebuilds in the last hour
#   tracker-stall a marathon in force has recorded a completion within the hour
#   tracker-unvouched no row the board shows finished has been unvouched for
#               over ten minutes without being filed (a lost anchor, a wrong total)
#   tracker-total the marathon total has not been refused as beyond the board
#               on five passes (the timer being misread)
#   tracker-runner a marathon in force has moved the runner's row within 45 min,
#               and once its last game is filed, the race clock is not running
#               on ten minutes later (a new run nothing has taken up)
#   tracker-clock a marathon in force reads its running total, advancing with
#               the wall clock, on at least a third of the last five minutes'
#               frames (a moved pane reads garbage and files nothing)
#   tracker-echo  under two of today's board rows carry the previous run's time
#               to the second (a comparison filed as a finish)
#   site-stale    while a session is open, the public page is under 30 min old,
#               or the session itself is (the first deploy after going live
#               lands minutes in, and the nightly page is hours old till then)
#   recording-idle a session open two hours or more has filed a run, unless
#               neither a running timer is being read (the race clock test
#               over five minutes) nor another game's title has been on the
#               pane in the last hour (five days of Dragon Warrior II and
#               Crystalis in 2026-10 went unrecorded with every signal green).
#               A marathon board nobody tracks (an Arcathlon) suspends
#               recording on purpose: while the session's last "event
#               board" line in logs/live.log has it up the signal is ok
#               and says since when (over six hours up alerts), and once
#               it has gone the two hours count from then
#
#   supervisor  the tmux session "ngtimer" exists on the bot's own tmux server
#               (socket "grindlog") and scripts/run-live.sh is alive in it (the
#               server outlives a closed window)
#   clock       the box is within a minute of the public site's HTTP Date
#               (a reboot without a time daemon; deploys fail to sign)
#   bot         exactly one `ngtwitchtimer --config live.toml run` is alive
#   restarts    run-live.sh started the bot at most 3 times in the last 30
#               minutes ("[wrapper] starting bot" lines in logs/live.log;
#               more is a crash loop)
#   capture     while ninja-gaiden.db has an open hls session, obs-live.jsonl
#               has grown within the last 2 minutes
#   polling     inside [stream] active_hours (read off live.toml) with no
#               session open, logs/live.log shows an offline poll within the
#               last 35 minutes: the bot polls every offline_poll_secs (60)
#               there, and a Twitch API breakage logs capture errors instead
#   disk        more than 5 GB free on the repository's filesystem
#   deploy      the last deploy-site.sh entry in logs/deploy.log (cron's
#               redirect for deploy-if-live.sh and the nightly deploy; each
#               entry starts with a "=== <time> deploy start" line), when it
#               started within the last 20 minutes, reached its "live:" line
#               (else the build or an upload failed) and printed no "!!!"
#               line (build-site.sh's "per-day feed not built"). Older
#               entries are the daily summary's business
#   deploy-failing fewer than two deploys in a row have failed since the last
#               one that reached "live:" (every entry in logs/deploy.log, not
#               only the last 20 minutes': a deploy failing every ten minutes
#               is always in progress or just replaced when "deploy" looks)
#
# A failing signal is reported at most once an hour (logs/health-state/<signal>
# remembers the last alert) and once more, as an all-clear, when it recovers.
# Reports are appended to logs/health.log (one line each, ALERT or CLEAR) and,
# when NG_ALERT_URL or NG_ALERT_MAIL is set, sent through scripts/notify.sh
# in one message per pass. Always exits 0: cron must not mail on its own.
#
#   scripts/healthcheck.sh        # quiet unless something changed
#   scripts/healthcheck.sh -v     # also print every signal's state
#
# Reads the database read-only (NG_DB overrides ninja-gaiden.db) and writes
# nothing outside logs/. The log's timestamps are UTC and the wrapper's local;
# both go through `date -d`.
set -uo pipefail
# Whatever goes wrong inside (an unbound variable, a tool missing from cron's
# PATH), the exit status stays 0; the cron line keeps stderr in health.log.
trap 'exit 0' EXIT
cd "$(dirname "$0")/.." || exit 0
verbose=0
[ "${1:-}" = "-v" ] && verbose=1
DB=${NG_DB:-ninja-gaiden.db}
LOG=logs/live.log
OBS=obs-live.jsonl
STATE=logs/health-state
mkdir -p "$STATE"
# NG_NOW (epoch seconds) is the moment the log and database signals are
# measured against (the active-hours test, the clock check and the process
# signals still read the real box): the tests,
# and a replay of a day's log and database after the fact.
now=${NG_NOW:-$(date +%s)}
alerts=()
clears=()

record() { printf '%s %s\n' "$(date -Is)" "$1" >> logs/health.log; }

# check <signal> <0=ok|1=failing> <detail>
# The state file holds "<failing> <announced> <last_alert_epoch>": an alert
# goes out when the signal fails and the last alert for it is an hour or more
# old (a flapping signal is not a fresh alert every ten minutes); the
# all-clear goes out once, and only for a failure that was announced.
check() {
  local sig=$1 bad=$2 detail=$3 f="$STATE/$1" failing=0 announced=0 last=0
  if [ -f "$f" ]; then
    read -r failing announced last < "$f" || true
    case "$failing$announced$last" in *[!0-9]*|'') failing=0 announced=0 last=0 ;; esac
  fi
  if [ "$bad" -eq 0 ]; then
    [ "$verbose" -eq 1 ] && echo "ok    $sig: $detail"
    if [ "$failing" -eq 1 ] && [ "$announced" -eq 1 ]; then
      clears+=("$sig: $detail")
      record "CLEAR $sig: $detail"
    fi
    echo "0 0 $last" > "$f"
  else
    [ "$verbose" -eq 1 ] && echo "FAIL  $sig: $detail"
    if [ $((now - last)) -ge 3600 ]; then
      announced=1 last=$now
      alerts+=("$sig: $detail")
      record "ALERT $sig: $detail"
    fi
    echo "1 $announced $last" > "$f"
  fi
}

# --- supervisor: the tmux session run-live.sh lives in, on the bot's own
# tmux server (socket "grindlog", scripts/start-supervisor.sh), AND the
# wrapper alive inside it. The server outlives its windows: a session whose
# bot window was closed by hand still answers has-session while nothing
# restarts the bot. A session on the DEFAULT server is an older crontab's:
# still supervised, so not a failure, but it is where `tmux attach` lands.
if tmux -L grindlog has-session -t =ngtimer 2>/dev/null; then
  if pgrep -f 'scripts/run-live\.s[h]' >/dev/null; then
    check supervisor 0 "tmux -L grindlog session ngtimer present, run-live.sh alive"
  else
    check supervisor 1 "tmux -L grindlog session ngtimer has no run-live.sh in it (tmux -L grindlog kill-session -t ngtimer; scripts/start-supervisor.sh)"
  fi
elif tmux has-session -t =ngtimer 2>/dev/null && pgrep -f 'scripts/run-live\.s[h]' >/dev/null; then
  check supervisor 0 "session ngtimer on the DEFAULT tmux server; move it between runs: scripts/start-supervisor.sh"
else
  check supervisor 1 "no supervisor session (scripts/start-supervisor.sh)"
fi

# --- bot: the process itself, not `... live.toml report --json` from the site
# cron. Two of them would fight over the database.
pids=$(pgrep -f 'ngtwitchtimer --config live.toml ru[n]' | tr '\n' ' ' || true)
n=$(printf '%s' "$pids" | wc -w)
if [ "$n" -eq 1 ]; then
  check bot 0 "pid ${pids% }"
elif [ "$n" -eq 0 ]; then
  check bot 1 "no 'ngtwitchtimer --config live.toml run' process"
else
  check bot 1 "$n bot processes (pids ${pids% })"
fi

# --- restarts: wrapper start lines in the last 30 minutes.
starts=0
for t in $(grep -a '^\[wrapper\] starting bot ' "$LOG" 2>/dev/null | tail -30 | awk '{print $NF}'); do
  e=$(date -d "$t" +%s 2>/dev/null) || continue
  [ $((now - e)) -le 1800 ] && starts=$((starts + 1))
done
if [ "$starts" -gt 3 ]; then
  check restarts 1 "bot started $starts times in 30 minutes (crash loop; tail logs/live.log)"
else
  check restarts 0 "$starts start(s) in 30 minutes"
fi

# --- database, capture: the open-session count decides whether obs-live.jsonl
# must be moving. A database that cannot be read is a signal of its own.
open=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" \
       "SELECT COUNT(*) FROM sessions WHERE ended_at_ms IS NULL AND source='hls'" 2>&1)
if [ "$open" -eq "$open" ] 2>/dev/null; then
  check database 0 "$DB readable, $open open hls session(s)"
else
  check database 1 "cannot read $DB: ${open:-no output}"
  open=0
fi
if [ "$open" -gt 0 ]; then
  age=$((now - $(stat -c %Y "$OBS" 2>/dev/null || echo 0)))
  if [ "$age" -le 120 ]; then
    check capture 0 "live session open, $OBS written ${age}s ago"
  else
    check capture 1 "live session open but $OBS last grew $((age / 60)) min ago"
  fi
else
  check capture 0 "no live session open"
fi

# --- polling: inside active_hours with nothing open, the offline poll must
# be recent. HH:MM strings compare as text once zero-padded; a window that
# crosses midnight is start..24:00 plus 00:00..end.
window=$(grep -E '^[[:space:]]*active_hours[[:space:]]*=' live.toml 2>/dev/null | grep -oE '[0-9]{1,2}:[0-9]{2}' | head -2 \
         | awk -F: '{printf "%02d:%02d\n", $1, $2}' | tr '\n' ' ')
read -r ah_start ah_end <<< "${window:-}" || true
hm=$(date +%H:%M)
inside=0
if [ -n "${ah_start:-}" ] && [ -n "${ah_end:-}" ]; then
  if [[ "$ah_start" < "$ah_end" ]]; then
    [[ "$hm" > "$ah_start" || "$hm" == "$ah_start" ]] && [[ "$hm" < "$ah_end" ]] && inside=1
  else
    { [[ "$hm" > "$ah_start" || "$hm" == "$ah_start" ]] || [[ "$hm" < "$ah_end" ]]; } && inside=1
  fi
fi
if [ "$inside" -eq 0 ]; then
  check polling 0 "outside active hours (${ah_start:-?}-${ah_end:-?}, now $hm)"
elif [ "$open" -gt 0 ]; then
  check polling 0 "live session open"
else
  stamp=$(grep -a 'is offline; checking again in' "$LOG" 2>/dev/null | tail -1 \
          | sed 's/\x1b\[[0-9;]*m//g' | grep -oE '^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z' || true)
  e=$(date -d "${stamp:-1970-01-01T00:00:00Z}" +%s 2>/dev/null || echo 0)
  age=$((now - e))
  if [ "$age" -le 2100 ]; then
    check polling 0 "offline poll $((age / 60)) min ago"
  elif [ "$e" -eq 0 ]; then
    check polling 1 "inside active hours, no offline poll line in $LOG at all"
  else
    check polling 1 "inside active hours, last offline poll $((age / 60)) min ago ($(date -d "@$e" +%H:%M))"
  fi
fi

# --- disk: the repository's filesystem (database, obs log, backups, VODs).
avail_kb=$(df -Pk . 2>/dev/null | awk 'NR==2 {print $4}')
case $avail_kb in
  ''|*[!0-9]*) check disk 1 "cannot read free space (df said '${avail_kb:-nothing}')" ;;
  *)
    gb=$((avail_kb / 1048576))
    if [ "$avail_kb" -gt $((5 * 1048576)) ]; then
      check disk 0 "${gb} GB free"
    else
      check disk 1 "only ${gb} GB free on $(df -P . 2>/dev/null | awk 'NR==2 {print $6}')"
    fi ;;
esac

# --- deploy: the last deploy's entry in logs/deploy.log, from its start
# marker to the end of the file. Within 20 minutes of its start it must have
# reached "live:" (every failure under set -e stops before that line) and
# printed no "!!!" line (the per-day feed not built; the page still shipped).
# A deploy takes well under a minute, so one started over 5 minutes ago
# without a "live:" line died. No marker at all (a log from before the
# markers) is nothing to alert on.
DEPLOY_LOG=logs/deploy.log
entry=$(awk '/^=== .* deploy start$/ {buf=""} {buf=buf $0 "\n"} END {printf "%s", buf}' "$DEPLOY_LOG" 2>/dev/null)
stamp=$(printf '%s' "$entry" | head -1 | sed -n 's/^=== \(.*\) deploy start$/\1/p')
e=$(date -d "${stamp:-1970-01-01T00:00:00Z}" +%s 2>/dev/null || echo 0)
age=$((now - e))
if [ -z "$stamp" ] || [ "$e" -eq 0 ]; then
  check deploy 0 "no marked deploy entry in $DEPLOY_LOG yet"
elif [ "$age" -gt 1200 ]; then
  check deploy 0 "last deploy $((age / 60)) min ago"
elif printf '%s' "$entry" | grep -q '^!!!'; then
  check deploy 1 "deploy $((age / 60)) min ago: $(printf '%s' "$entry" | grep -m1 '^!!!' | cut -c1-200)"
elif printf '%s' "$entry" | grep -qi 'not building\|^error\|error occurred\|command not found\|No such file'; then
  # A deploy that dies in its first seconds leaves neither "!!!" nor "live:",
  # and "started N min ago did not reach live:" below waits five minutes —
  # which two ten-minute crons can straddle every time. 2026-09-17: the
  # report's JSON had a log line in front of it and every deploy for two and
  # a half hours failed at "report JSON is not valid; not building" with no
  # alert. The failure text is the signal.
  check deploy 1 "deploy $((age / 60)) min ago failed: $(printf '%s' "$entry" | grep -mi1 'not building\|^error\|error occurred\|command not found\|No such file' | cut -c1-160)"
elif printf '%s' "$entry" | grep -q '^live: '; then
  check deploy 0 "deploy $((age / 60)) min ago finished"
elif [ "$age" -gt 300 ]; then
  check deploy 1 "deploy started $((age / 60)) min ago did not reach 'live:' (tail $DEPLOY_LOG)"
else
  check deploy 0 "deploy in progress, started ${age}s ago"
fi

# --- deploy-failing: deploys that keep failing. The check above looks only
# at an entry started within 20 minutes, and a failing deploy every ten
# minutes is always either in progress or just replaced by the next one when
# it looks: from 2026-11-19 to 11-25 every deploy died on "An error occurred
# (SignatureDoesNotMatch) ... Signature expired" (the clock was 412 s slow),
# 906 such lines, the site frozen for a week, and the deploy signal fired
# once. Here every entry counts: the run of entries since the last one that
# reached "live:", leaving out the newest while it may still be running
# (under five minutes old). Two or more in a row is the alarm, naming the
# first error line of the newest failure.
deploys=$(awk '
  function flush() { if (have) printf "%s\t%d\t%s\n", start, ok, err }
  /^=== .* deploy start$/ { flush(); have = 1; ok = 0; err = ""; start = $2; next }
  /^live: / { ok = 1 }
  err == "" && (/[Ee]rror occurred|^[Ee]rror|not building|command not found|No such file|^!!!/) { err = $0; gsub(/\r|\t/, " ", err) }
  END { flush() }' "$DEPLOY_LOG" 2>/dev/null)
failed=0 first_fail="" last_err=""
newest=1
while IFS=$'\t' read -r dstart dok derr; do
  [ -n "$dstart" ] || continue
  if [ "$newest" = 1 ]; then
    newest=0
    de=$(date -d "$dstart" +%s 2>/dev/null || echo 0)
    [ "$dok" = 0 ] && [ $((now - de)) -lt 300 ] && continue
  fi
  [ "$dok" = 1 ] && break
  failed=$((failed + 1)); first_fail=$dstart
  [ -n "$last_err" ] || last_err=${derr:-no error line, no live: line}
done < <(printf '%s\n' "$deploys" | tac)
if [ "$failed" -ge 2 ]; then
  check deploy-failing 1 "the last $failed deploys failed (since $first_fail; the site is not being updated): $(printf '%s' "$last_err" | cut -c1-160)"
else
  check deploy-failing 0 "$failed failed deploy(s) since the last good one"
fi

# --- board tracker: churn and stall on a marathon board (the race board, an
# Arcathlon). "board replaced" is the tracker rebuilt under the same event;
# once or twice a day is a board really replaced, three in an hour is one
# bad pane read in five rebuilding it and nothing ever recorded (2026-09-17,
# the first live run). A marathon in force whose last completion is over an
# hour old while a session is open is stuck — his longest game is under an
# hour — or he walked away from the run, which is worth a look either way.
# The log carries colour codes; they are stripped before the timestamps are
# compared.
plain() { sed 's/\x1b\[[0-9;]*m//g' logs/live.log 2>/dev/null; }
# The race clock over the last five minutes of an observation log: "few"
# (under 50 frames), "zero" (only zeros: not started), "held" (one value:
# the run has ended), else "<frames> <parsed> <advancing>", advancing being
# the most frames whose reading keeps one offset from the clock field to two
# seconds. The field is unix_ms live (the broadcast's wall clock) and t_ms
# for a replay, whose unix_ms is the time of the analysis.
five_min_ago_ms=$(( (now - 300) * 1000 ))
race_clock() {
  tail -n 2000 "$1" 2>/dev/null \
    | jq -r --arg f "$2" --argjson since "$3" 'select(.[$f] >= $since) | "\(.[$f]) \(.parsed_ms // "-")"' 2>/dev/null \
    | awk '{ n++; if ($2 == "-") next; p++; off[p] = $2 - $1; if ($2 >= 1000) big++
             if (p == 1 || $2 < lo) lo = $2; if (p == 1 || $2 > hi) hi = $2 }
           END { if (n < 50) { print "few"; exit }
                 if (p > 0 && big == 0) { print "zero"; exit }
                 if (p > 0 && hi - lo <= 1000) { print "held"; exit }
                 m = 0
                 for (i = 1; i <= p; i++) { c = 0; for (j = 1; j <= p; j++) if (off[j] - off[i] <= 2000 && off[i] - off[j] <= 2000) c++; if (c > m) m = c }
                 printf "%d %d %d\n", n, p, m }'
}

replaced=$(plain | awk -v since="$(date -u -d "@$((now - 3600))" +%Y-%m-%dT%H:%M:%S)" '$1 >= since && /board replaced/' | wc -l)
if [ "$replaced" -ge 3 ]; then
  check tracker-churn 1 "the board tracker was rebuilt $replaced times in the last hour (logs/live.log 'board replaced')"
else
  check tracker-churn 0 "$replaced rebuild(s) in the last hour"
fi
if [ "$open" -gt 0 ] && command -v jq >/dev/null; then
  events=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" "select coalesce(events,'[]') from sessions where source='hls' and ended_at_ms is null order by started_at_ms desc limit 1" 2>/dev/null)
  # The event in force, when it began, and what it has filed since: all of
  # it from this session's own events, never from the log, whose last
  # "marathon row" line may be yesterday's (the race board up before the
  # start read as "last completion 1440 min ago", naming the previous
  # day's Moon Crystal).
  read -r state_t state <<<"$(jq -r '[.[] | select(.k == "marathon") | select(.d | test(" (started|resumed|board replaced|ended)$"))] | last | "\(.t // 0) \(.d // "")"' <<<"$events" 2>/dev/null)"
  last_done_t=$(jq -r --argjson since "${state_t:-0}" '[.[] | select(.k == "marathon" and .t >= $since) | select(.d | test(" (started|resumed|board replaced|ended)$") | not) | .t] | max // 0' <<<"$events" 2>/dev/null)
  case "$state" in
    *" started"|*" resumed"|*" board replaced")
      lr=$(( (last_done_t > state_t ? last_done_t : state_t) / 1000 ))
      since_row=$((now - lr))
      if [ "$since_row" -gt 3600 ]; then
        check tracker-stall 1 "a marathon is in force ($state) and nothing has been filed for $((since_row / 60)) min"
      else
        check tracker-stall 0 "marathon in force, last filed or started $((since_row / 60)) min ago"
      fi
      # The runner's row: the tracker says "runner on row N (game)" as it
      # moves down an ordered board, and nothing under that row is filed.
      # A row that has not moved in 45 minutes while the run is in force —
      # his longest game is under that — is a cursor stuck behind a refused
      # row, and every game after it is being held back.
      # Only this event's lines, and not once the runner's own game is
      # filed: that is the last game done, and the runner stays there.
      clock=$(race_clock "$OBS" unix_ms "$five_min_ago_ms")
      state_iso=$(date -u -d "@$((state_t / 1000))" +%Y-%m-%dT%H:%M:%S)
      runner=$(plain | awk -v since="$state_iso" '$1 >= since && /marathon: runner on row/ {t=$1; l=$0} END {if (l) {sub(/.*runner on row /, "", l); sub(/\): .*/, ")", l); print t " " l}}')
      runner_game=$(sed -n 's/.*(\(.*\))$/\1/p' <<<"$runner")
      runner_done=$(jq -r --argjson since "${state_t:-0}" --arg g "$runner_game" '[.[] | select(.k == "marathon" and .t >= $since and $g != "" and (.d | startswith($g + " ")))] | length' <<<"$events" 2>/dev/null)
      # Done, but the clock is running: a new run of the event the tracker
      # has not taken up. 2026-10-06's second run went eleven minutes like
      # this, reported as done, until a restart. The tracker now takes a new
      # run up within a few passes (Marathon::new_run_under), so this waits
      # ten minutes with nothing started or filed before it speaks.
      running=0
      case "$clock" in
        few|zero|held|"") ;;
        *) read -r cn _ cm <<<"$clock"; [ $((cm * 3)) -ge "$cn" ] && running=1;;
      esac
      if [ -n "$runner" ] && [ "${runner_done:-0}" -gt 0 ] && [ "$running" = 1 ] && [ "$since_row" -gt 600 ]; then
        check tracker-runner 1 "the runner's game ($runner_game) is filed, yet the race clock is running: a new run the tracker has not taken up? (a plain kill restarts it)"
      elif [ -n "$runner" ] && [ "${runner_done:-0}" -gt 0 ]; then
        check tracker-runner 0 "the runner's game ($runner_game) is filed: the run is done"
      elif [ -n "$runner" ]; then
        rt=$(date -d "${runner%% *}" +%s 2>/dev/null || echo 0)
        since_runner=$((now - rt))
        if [ "$since_runner" -gt 2700 ]; then
          check tracker-runner 1 "the runner's row has not moved in $((since_runner / 60)) min: row ${runner#* } (logs/live.log 'runner on row')"
        else
          check tracker-runner 0 "runner on row ${runner#* }, $((since_runner / 60)) min ago"
        fi
      else
        check tracker-runner 0 "no runner's row logged since the event began"
      fi
      # The running total, read under the board lock. A pane the race scene
      # moved a few pixels still locks as the board, while the total's crop
      # reads garbage ("0.1", "4 0.1") or nothing, and with no total the
      # tracker files nothing all race; the garbage is below anything the
      # board shows, so tracker-total stays quiet. Frames whose reading
      # advances with the wall clock (to two seconds) are the clock being
      # read; zeros before the start and a total standing at the run's end
      # are not faults.
      case "$clock" in
        few|"") check tracker-clock 0 "too few frames in the last five minutes to judge";;
        zero) check tracker-clock 0 "the total reads zero: not started";;
        held) check tracker-clock 0 "the total stands still: the run has ended";;
        *) read -r cn cp cm <<<"$clock"
           if [ $((cm * 3)) -lt "$cn" ]; then
             check tracker-clock 1 "the race clock advanced on $cm of $cn frames in five minutes ($cp parsed): a moved pane? ngtwitchtimer locate, against live.toml's board layout"
           else
             check tracker-clock 0 "the race clock advanced on $cm of $cn frames in five minutes"
           fi;;
      esac;;
    *) check tracker-stall 0 "no marathon in force"; check tracker-runner 0 "no marathon in force"; check tracker-clock 0 "no marathon in force";;
  esac
fi

# --- board tracker: a row filed with the previous run's time to the second.
# The board prints the previous run's times on the rows not yet reached, and
# a comparison filed as a finish is exactly that; the tracker warns as it
# files one ("is the previous run's time to the second"), and this counts
# today's rows under every board [[games]] name against the run before: the
# game's most recent earlier finish in the category, as db::previous_time
# (not any earlier one: with a dozen practice runs per game, a time shared
# to the second with one of them is chance, and 2026-10-02 alerted all
# afternoon on two such). One is a repeat that happens; two is a day to
# replay (docs/big20.md).
boards=$(awk '/^\[\[/{if(m&&n)print n; n="";m=0} /^name = /{n=$0} /^mode = "board"/{m=1} END{if(m&&n)print n}' live.toml 2>/dev/null \
         | sed 's/^name = "\([^"]*\)"$/\1/' | sed "s/'/''/g; s/.*/'&'/" | paste -sd, -)
if [ -n "$boards" ]; then
  day_ms=$(($(date -d 'today 00:00' +%s) * 1000))
  echoes=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" "select count(*) from runs r where r.category in ($boards) and r.started_at_ms >= $day_ms and r.outcome = 'finished' and r.final_time_ms is not null and r.final_time_ms = (select p.final_time_ms from runs p where p.game = r.game and p.category = r.category and p.outcome = 'finished' and p.final_time_ms is not null and p.started_at_ms < r.started_at_ms - 3600000 order by p.started_at_ms desc, p.id desc limit 1)" 2>/dev/null || echo 0)
  if [ "${echoes:-0}" -ge 2 ]; then
    check tracker-echo 1 "$echoes of today's board rows carry the previous run's time to the second: comparisons filed as finishes? replay the day (docs/big20.md)"
  else
    check tracker-echo 0 "${echoes:-0} row(s) today with the previous run's exact time"
  fi
fi

# --- board tracker: a row the board shows finished that nothing confirms.
# The tracker says "nothing vouches for it" once a settled, coherent
# cumulative has gone five passes with neither the marathon total nor the
# row above to vouch for it, and "filed after N unvouched passes" when such
# a row is filed after all. A row said more than ten minutes ago and not
# filed since is a lost anchor or a wrong total: a game the site will be
# missing until the day is replayed (docs/big20.md).
lost=$(plain | awk -v since="$(date -u -d "@$((now - 3600))" +%Y-%m-%dT%H:%M:%S)" -v aged="$(date -u -d "@$((now - 600))" +%Y-%m-%dT%H:%M:%S)" '
  $1 >= since && /nothing vouches for it/ && match($0, /marathon row [0-9]+: /) {
    k = substr($0, RSTART + 13, RLENGTH - 15); if ($1 <= aged) said[k] = $0; else delete said[k] }
  $1 >= since && /filed after [0-9]+ unvouched passes/ && match($0, /marathon row [0-9]+: /) {
    delete said[substr($0, RSTART + 13, RLENGTH - 15)] }
  END { for (k in said) { s = said[k]; sub(/.*marathon row [0-9]+: /, "", s); sub(/ on [0-9]+ passes.*/, "", s); printf "%s%s", sep, s; sep = ", " } }')
if [ -n "$lost" ]; then
  check tracker-unvouched 1 "rows the board shows finished, unvouched for over ten minutes: $lost (logs/live.log 'nothing vouches')"
else
  check tracker-unvouched 0 "no row unvouched for over ten minutes"
fi

# --- board tracker: the marathon total refused as beyond anything the board
# shows. The tracker says so at the first refused pass, the fifth and every
# thirtieth; five is the timer being misread (a stray digit, a shifted crop),
# which leaves the board alone to vouch for every row.
refused=$(plain | awk -v since="$(date -u -d "@$((now - 3600))" +%Y-%m-%dT%H:%M:%S)" \
  '$1 >= since && /marathon total .* ignored, [0-9]+ pass/ { n = $0; sub(/.*ignored, /, "", n); sub(/ pass.*/, "", n); if (n + 0 > max) max = n + 0 } END { print max + 0 }')
if [ "$refused" -ge 5 ]; then
  check tracker-total 1 "the marathon total has been refused on $refused passes: the timer is being misread (logs/live.log 'beyond anything the board shows')"
else
  check tracker-total 0 "$refused refused total pass(es)"
fi

# --- site: while a session is open the ten-minute deploy keeps the public
# page fresh; a page over 30 minutes old with the stream up is a deploy that
# has been failing (see deploy above) or a cron that is not running. The
# page's address is the last "live:" line a deploy wrote, so nothing here
# names the site.
site=$(grep -a '^live: ' "$DEPLOY_LOG" 2>/dev/null | tail -1 | awk '{print $2}')

# --- clock: the box against the public site's HTTP Date. A reboot without a
# time daemon came up five minutes behind; the deploy's uploads went through
# and its CloudFront request was refused as expired ("Signature expired"),
# with nothing naming the cause. AWS allows five minutes; a minute is already
# wrong.
if [ -n "$site" ] && command -v curl >/dev/null; then
  remote=$(curl -sI --max-time 10 "${site%/}/" 2>/dev/null | awk 'tolower($1)=="date:" {sub(/^[^ ]+ /, ""); print}' | tr -d '\r')
  remote_s=$(date -u -d "$remote" +%s 2>/dev/null || echo 0)
  if [ "$remote_s" -gt 0 ]; then
    skew=$(( $(date +%s) - remote_s ))
    if [ "${skew#-}" -gt 60 ]; then
      check clock 1 "the clock is ${skew#-} s $([ "$skew" -lt 0 ] && echo behind || echo ahead) of the site's server (deploys will fail to sign; start chronyd)"
    else
      check clock 0 "within ${skew#-} s of the site's server"
    fi
  fi
fi
# --- recording-idle: the stream has been up for hours, a timer is running
# or the pane names another game, and nothing has been filed. Whatever the
# cause (a game on no roster, a pane no layout fits, a board lock holding
# the timer back), it is the one failure every other signal here misses.
#
# One silence is meant: a marathon board nobody tracks by its rows (an
# Arcathlon) suspends the timer until the board goes, and the bot says so in
# logs/live.log when it takes the board up and when it lets it go. This
# alerted on each of the daily Arcathlons of 2026-12-01..03, and an alert
# that fires every day is one nobody reads. So the session's own last
# "event board" line decides: a board still up is the explanation, and
# one that has gone starts the two hours again from when it went (the
# 2026-12-02 alert came 49 seconds after the board went, with the day's
# first Ninja Gaiden run two minutes old). Only lines since the
# session opened count, so yesterday's board explains nothing today, and a
# bot restarted mid-marathon opens a new session and sights the board again
# within the minute (39 seconds on 2026-12-01). A board up for over six
# hours is no marathon of his (the longest so far stood 4 h 52 min): a
# sighting that never lets go suspends recording for good, and that must
# not read as ok.
if [ "$open" -gt 0 ] && command -v jq >/dev/null; then
  read -r sid sstart <<<"$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" -separator ' ' "SELECT id, started_at_ms FROM sessions WHERE ended_at_ms IS NULL AND source='hls' ORDER BY id DESC LIMIT 1" 2>/dev/null)"
  sstart_s=$(( ${sstart:-$((now * 1000))} / 1000 ))
  open_for=$(( now - sstart_s ))
  filed=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" "SELECT COUNT(*) FROM runs WHERE session_id = ${sid:-0}" 2>/dev/null || echo 0)
  board=$(plain | awk -v since="$(date -u -d "@$sstart_s" +%Y-%m-%dT%H:%M:%S)" \
    '$1 !~ /^20[0-9][0-9]-/ || $1 < since { next }
     / event board .*: a marathon nothing here tracks by its rows/ { last = "up " $1 }
     / event board gone; the timer records again$/ { last = "gone " $1 }
     END { print last }')
  board_s=0
  [ -n "$board" ] && board_s=$(date -d "${board#* }" +%s 2>/dev/null || echo 0)
  if [ "$board_s" -le 0 ] || [ "$board_s" -gt "$now" ]; then board="" board_s=0; fi
  board_at=$(date -d "@$board_s" +%H:%M)
  # Idle is counted from when the timer could last record: the session's
  # start, or the moment a marathon board went.
  idle_for=$open_for
  [ "${board%% *}" = gone ] && idle_for=$(( now - board_s ))
  if [ "$open_for" -ge 7200 ] && [ "${filed:-0}" -eq 0 ] && [ "${board%% *}" = up ]; then
    if [ $((now - board_s)) -ge 21600 ]; then
      check recording-idle 1 "a marathon board has suspended recording for $(( (now - board_s) / 3600 )) h of session #$sid, since $board_at, and nothing filed (a sighting that never let go? logs/live.log 'event board')"
    else
      check recording-idle 0 "a marathon board has suspended recording since $board_at ($(( (now - board_s) / 60 )) min of session #$sid); nothing is filed until it goes"
    fi
  elif [ "$idle_for" -ge 7200 ] && [ "${filed:-0}" -eq 0 ]; then
    since=""
    [ "${board%% *}" = gone ] && since=" (the marathon board went at $board_at, $((idle_for / 3600)) h ago)"
    running=0
    case "$(race_clock "$OBS" unix_ms "$five_min_ago_ms")" in
      few|zero|held|"") ;;
      *) read -r cn _ cm <<<"$(race_clock "$OBS" unix_ms "$five_min_ago_ms")"; [ $((cm * 3)) -ge "$cn" ] && running=1;;
    esac
    other=$(plain | awk -v since="$(date -u -d "@$((now - 3600))" +%Y-%m-%dT%H:%M:%S)" '$1 >= since && /NOT the tracked game/' | wc -l)
    if [ "$running" = 1 ]; then
      check recording-idle 1 "a timer has been running and nothing filed in $((open_for / 3600)) h of session #$sid$since (follow_title? a pane no layout fits? scripts/identity-report.sh)"
    elif [ "$other" -gt 0 ] && [ "$idle_for" -ge 10800 ]; then
      check recording-idle 1 "another game's pane for $((idle_for / 3600)) h of session #$sid and nothing filed$since ($other title reads in the last hour; follow_title?)"
    else
      check recording-idle 0 "nothing filed in $((open_for / 3600)) h, but no timer running and no other game's pane"
    fi
  elif [ "${filed:-0}" -eq 0 ] && [ "${board%% *}" = gone ] && [ "$open_for" -ge 7200 ]; then
    check recording-idle 0 "nothing filed in session #$sid, $((idle_for / 60)) min after its marathon board went at $board_at"
  else
    check recording-idle 0 "${filed:-0} run(s) filed in session #${sid:-?} ($((open_for / 60)) min)"
  fi
else
  check recording-idle 0 "no session open"
fi
if [ "$open" -gt 0 ] && [ -n "$site" ] && command -v jq >/dev/null; then
  gen=$(curl -s --max-time 10 "${site%/}/index.html?hc=$now" -H 'Cache-Control: no-cache' \
    | sed -n '/<script id="data"/,/<\/script>/p' | sed '1d;$d' | jq -r '.generated_at_ms // 0' 2>/dev/null)
  gen=${gen:-0}; gen=${gen%.*}
  if [ "$gen" -gt 0 ] 2>/dev/null; then
    page_age=$(( now - gen / 1000 ))
    # Stale counts from the later of the build and the session's start: the
    # page is the nightly build until the first deploy after going live, and
    # that deploy lands some minutes in, so the check at 10:00 or 10:10 of
    # every broadcast day read a ten-hour-old page "with the stream up" and
    # alerted, then cleared ten minutes later (43 times from 2026-09-18 to
    # 11-30). A page still not rebuilt half an hour after going live alerts.
    ssec=$(sqlite3 -readonly -cmd '.timeout 5000' "$DB" "SELECT MAX(started_at_ms) / 1000 FROM sessions WHERE ended_at_ms IS NULL AND source='hls'" 2>/dev/null)
    case $ssec in ''|*[!0-9]*) ssec=0 ;; esac
    stale=$page_age
    [ "$ssec" -gt $(( gen / 1000 )) ] && stale=$(( now - ssec ))
    if [ "$stale" -gt 1800 ]; then
      if [ "$ssec" -gt $(( gen / 1000 )) ]; then
        check site-stale 1 "the public page has not been rebuilt in the $((stale / 60)) min since the stream went live (built $((page_age / 60)) min ago)"
      else
        check site-stale 1 "the public page was built $((page_age / 60)) min ago with the stream up"
      fi
    else
      check site-stale 0 "public page $((page_age / 60)) min old"
    fi
  fi
fi

if [ ${#alerts[@]} -gt 0 ] || [ ${#clears[@]} -gt 0 ]; then
  body=""
  for a in ${alerts[@]+"${alerts[@]}"}; do body+="ALERT $a"$'\n'; done
  for c in ${clears[@]+"${clears[@]}"}; do body+="all clear: $c"$'\n'; done
  if [ ${#alerts[@]} -gt 0 ]; then
    subject="grindlog: ${#alerts[@]} alert(s) on $(hostname)"
  else
    subject="grindlog: all clear on $(hostname)"
  fi
  [ "$verbose" -eq 1 ] && printf '%s\n%s' "$subject" "$body"
  if [ -n "${NG_ALERT_URL:-}${NG_ALERT_MAIL:-}" ]; then
    printf '%s' "$body" | ./scripts/notify.sh "$subject"
  fi
fi
exit 0
