#!/usr/bin/env bash
# The runner's own posted personal bests, kept beside the database as a
# benchmark the bot did not measure.
#
#   scripts/fetch-pbs.sh [--max-age DAYS]
#
# Everything else that checks a recorded time checks it against other
# recorded times, so a mismeasure that is repeated, or the only finish of
# its game, passes. speedrun.com holds a time for every game he has
# submitted that no part of this bot produced. This asks its public API for
# the account whose Twitch channel is live.toml's (`users?twitch=<channel>`;
# NG_SRC_USER names a speedrun.com user or id instead) and writes each
# full-game personal best (no individual levels) to bench/personal-bests.tsv
# (NG_PB_FILE overrides; ignored by git):
#
#   <game>\t<category>\t<seconds>\t<date run>\t<place>\t<link>
#
# under a first line `# fetched <time> user <id>`. scripts/suspects.sh
# reads the file (rule `pb`); it never fetches. The file is replaced only
# by a complete answer: a failed request or an empty list leaves the last
# one, and exits 1. --max-age DAYS does nothing, exit 0, while the file is
# younger than that, which is how the daily summary keeps it fresh without
# asking every night.
#
# The date is the day the run was made, not submitted. A best he has not
# submitted is not here, so a recorded finish under one of these is a row
# to look at, not a wrong row.
set -euo pipefail
cd "$(dirname "$0")/.."
out=${NG_PB_FILE:-bench/personal-bests.tsv}
api=https://www.speedrun.com/api/v1
max_age=
while [ $# -gt 0 ]; do
  case $1 in
    --max-age) max_age=${2:-}; case $max_age in ''|*[!0-9]*) echo "--max-age takes a number of days" >&2; exit 2 ;; esac; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done
if [ -n "$max_age" ] && [ -s "$out" ] && [ -z "$(find "$out" -mtime "+$((max_age - 1))" 2>/dev/null)" ]; then
  exit 0
fi
for t in curl jq; do command -v "$t" >/dev/null || { echo "fetch-pbs: $t is not installed" >&2; exit 1; }; done
get() { curl -sS -f -m 60 -A "personal-bests-fetch/1" "$1"; }

user=${NG_SRC_USER:-}
if [ -z "$user" ]; then
  channel=$(grep -E '^channel = ' live.toml | head -1 | sed 's/.*= *"\(.*\)".*/\1/')
  [ -n "$channel" ] || { echo "fetch-pbs: no channel in live.toml and no NG_SRC_USER" >&2; exit 1; }
  # The filter is a search: take only the account whose Twitch link is the channel.
  user=$(get "$api/users?twitch=$channel&max=20" \
    | jq -r --arg c "$channel" '[.data[] | select((.twitch.uri // "") | ascii_downcase | endswith("/" + ($c | ascii_downcase)))][0].id // empty') \
    || { echo "fetch-pbs: speedrun.com did not answer the user lookup" >&2; exit 1; }
  [ -n "$user" ] || { echo "fetch-pbs: no speedrun.com account links the Twitch channel $channel" >&2; exit 1; }
fi

mkdir -p "$(dirname "$out")"
tmp=$(mktemp "$out.XXXXXX")
trap 'rm -f "$tmp"' EXIT
get "$api/users/$user/personal-bests?embed=game,category&max=200" > "$tmp.json" \
  || { rm -f "$tmp.json"; echo "fetch-pbs: speedrun.com did not answer for user $user" >&2; exit 1; }
{
  echo "# fetched $(date -Is) user $user"
  jq -r '.data[]
         | select(.run.level == null and .category.data.type == "per-game" and (.run.times.primary_t // 0) > 0)
         | [.game.data.names.international, .category.data.name, .run.times.primary_t,
            (.run.date // ""), (.place // ""), (.run.weblink // "")]
         | map(tostring | gsub("[\t\n]"; " ")) | @tsv' "$tmp.json" | LC_ALL=C sort
} > "$tmp" || { rm -f "$tmp.json"; echo "fetch-pbs: the answer for user $user is not what the API documents" >&2; exit 1; }
rm -f "$tmp.json"
n=$(grep -vc '^#' "$tmp" || true)
[ "$n" -gt 0 ] || { echo "fetch-pbs: user $user has no full-game personal bests; keeping the last file" >&2; exit 1; }
chmod 644 "$tmp"
mv "$tmp" "$out"
trap - EXIT
echo "$(date -Is) fetch-pbs: $n personal best(s) of user $user to $out"
