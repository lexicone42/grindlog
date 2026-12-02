#!/usr/bin/env bash
# Keep a local copy of every broadcast before Twitch deletes it.
#
#   scripts/archive-vods.sh [--dry-run] [--max N] [<vod_id>...]
#
# Twitch keeps a channel's past broadcasts for about 60 days (2026-09-29 had
# dropped off the list on 11-30 while 10-01 was still on it), and a VOD that
# is gone can never be replayed again: not by a fix to the reader, not by the
# self-audit, not to settle what a day really held. The Big 20 race of
# 2026-10-10 was recorded only by the live bot and was days from expiring
# before anyone noticed nothing after 10-16 had been kept.
#
# For every VOD of the channel in live.toml (scripts/list-vods.sh), oldest
# first because those expire first, this downloads the one rendition the
# bot streams (`-f 480p`, live.toml's quality = "480p30"; about 0.6 GB an
# hour) to vods/archive/<date>-<id>.mp4 with yt-dlp, the way the archive was
# filled by hand until now, and appends `<date> <id> <size> <title>` to
# vods/archive/index.tsv. It skips:
#   - a VOD already archived (any vods/archive/*-<id>.mp4),
#   - a VOD the index lists whose file is no longer here: it was archived
#     and then moved off the box (the archive went to the NAS on 2026-12-01
#     and the local copies were deleted), and fetching it again would undo
#     the move. To fetch one again on purpose, delete its line from
#     index.tsv,
#   - a 0.0 h listing (an empty stub),
#   - the broadcast still on air (list-vods.sh --live): its VOD is still
#     growing, and the copy would end where the broadcast was when it ran,
#   - a VOD another process is downloading right now (a .part file written
#     in the last ten minutes),
#   - a listing without a date (list-vods' yt-dlp fallback), which cannot be
#     named.
# Before each download it checks the free space of the archive's filesystem
# and stops when what is left after the download (estimated from its length)
# would fall under ARCHIVE_FLOOR_GB (default 100). Two runs never overlap: a
# second one exits at once while the first holds the lock
# (vods/archive/.archive-vods.lock, flock). An interrupted download leaves
# yt-dlp's .part file and resumes on the next run.
#
# --dry-run lists what would be fetched, with the estimated sizes and the
# free space, and downloads nothing (it takes no lock, so it can look while a
# run is going). --max N stops after N downloads. Explicit ids restrict the
# run to those VODs (they must still be listed). Exit status: 0 when every
# wanted VOD is archived or skipped, 1 when one failed or the floor stopped
# the run, 2 for bad arguments.
#
# Environment: ARCHIVE_DIR (default vods/archive), ARCHIVE_FLOOR_GB,
# ARCHIVE_FORMAT (default 480p), ARCHIVE_CHANNEL (default live.toml's).
set -euo pipefail
cd "$(dirname "$0")/.."
dir=${ARCHIVE_DIR:-vods/archive}
floor=${ARCHIVE_FLOOR_GB:-100}
fmt=${ARCHIVE_FORMAT:-480p}
dry=false; max=0; want=()
while [ $# -gt 0 ]; do
  case $1 in
    --dry-run) dry=true ;;
    --max) max=${2:?--max needs a number}; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option $1" >&2; exit 2 ;;
    *) want+=("$1") ;;
  esac
  shift
done
case $max in ''|*[!0-9]*) echo "--max takes a number" >&2; exit 2 ;; esac
channel=${ARCHIVE_CHANNEL:-$(grep -E '^channel = ' live.toml | head -1 | sed 's/.*= *"\(.*\)".*/\1/')}
[ -n "$channel" ] || { echo "no channel in live.toml" >&2; exit 2; }
$dry || mkdir -p "$dir"
$dry || command -v yt-dlp >/dev/null || { echo "yt-dlp is not installed" >&2; exit 1; }

if ! $dry; then
  exec 9> "$dir/.archive-vods.lock"
  flock -n 9 || { echo "$(date -Is) another archive-vods.sh run holds $dir/.archive-vods.lock; leaving it to that one"; exit 0; }
fi

listing=$(scripts/list-vods.sh "$channel") || { echo "$(date -Is) list-vods.sh failed for $channel" >&2; exit 1; }
# Twitch's word on the broadcast on air; when it does not answer, the newest
# VOD whose length is still growing cannot be told apart from a finished
# one, so the newest is held back for safety.
if on_air=$(scripts/list-vods.sh "$channel" --live 2>/dev/null); then
  :
else
  on_air=$(printf '%s\n' "$listing" | head -1 | awk '{print $1}')
  echo "$(date -Is) Twitch did not say what is on air; holding back the newest VOD ($on_air)"
fi

free_gb() { df --output=avail -BG "$([ -d "$dir" ] && echo "$dir" || echo .)" | tail -1 | tr -dc 0-9; }
est_gb() { awk -v h="$1" 'BEGIN { printf "%d", h * 0.6 + 0.999 }'; }   # whole GB, rounded up

fetched=0 failed=0 todo=0 todo_gb=0 stopped=""
while read -r id date hours title; do
  [ -n "$id" ] || continue
  if [ ${#want[@]} -gt 0 ]; then
    printf '%s\n' "${want[@]}" | grep -qx -- "$id" || continue
  fi
  have=$(compgen -G "$dir/*-$id.mp4" | head -1 || true)
  if [ -n "$have" ]; then $dry && echo "have   $date $id ($have)"; continue; fi
  if [ -f "$dir/index.tsv" ] && awk -F'\t' -v id="$id" '$2 == id { f = 1 } END { exit !f }' "$dir/index.tsv"; then
    $dry && echo "moved  $date $id (in index.tsv, file kept elsewhere)"; continue
  fi
  if [ "$hours" = "0.0" ]; then echo "skip   $date $id: 0.0 h, an empty listing"; continue; fi
  if [ "$id" = "$on_air" ]; then echo "skip   $date $id: still on air"; continue; fi
  if [ "$date" = "?" ]; then echo "skip   $id: no date in the listing (list-vods fell back to yt-dlp)"; continue; fi
  part=$(find "$dir" -maxdepth 1 -name "*-$id.mp4*.part" -mmin -10 2>/dev/null | head -1 || true)
  if [ -n "$part" ]; then echo "skip   $date $id: being downloaded elsewhere ($part)"; continue; fi
  need=$(est_gb "$hours")
  if $dry; then
    todo=$((todo + 1)); todo_gb=$((todo_gb + need))
    echo "fetch  $date $id  ${hours} h  ~${need} GB  $title"
    continue
  fi
  if [ "$max" -gt 0 ] && [ "$fetched" -ge "$max" ]; then stopped="--max $max reached"; break; fi
  avail=$(free_gb)
  if [ $((avail - need)) -lt "$floor" ]; then
    stopped="${avail} GB free, ~${need} GB needed for $id, floor ${floor} GB"; break
  fi
  out="$dir/$date-$id.mp4"
  echo "$(date -Is) fetch  $date $id  ${hours} h  ~${need} GB  $title"
  if nice -n 10 yt-dlp -q --no-progress -f "$fmt" -o "$out" "https://www.twitch.tv/videos/$id" && [ -s "$out" ]; then
    size=$(du -h "$out" | cut -f1)
    printf '%s\t%s\t%s\t%s\n' "$date" "$id" "$size" "$title" >> "$dir/index.tsv"
    echo "$(date -Is) saved  $date $id $size"
    fetched=$((fetched + 1))
  else
    echo "$(date -Is) FAILED $date $id (yt-dlp exit or empty file; a .part file resumes next run)"
    failed=$((failed + 1))
  fi
done < <(printf '%s\n' "$listing" | tac)

if $dry; then
  echo "would fetch $todo VOD(s), ~${todo_gb} GB; $(free_gb) GB free on the archive's filesystem, floor ${floor} GB"
  exit 0
fi
echo "$(date -Is) archive-vods: $fetched saved, $failed failed${stopped:+; stopped: $stopped}"
[ "$failed" -eq 0 ] || exit 1
case $stopped in ""|--max*) exit 0 ;; *) exit 1 ;; esac
