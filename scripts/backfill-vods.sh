#!/usr/bin/env bash
# Analyze Twitch VODs one after another, each into its own database
# (backfill-db/vod-<id>.db) so several chains can run in parallel. Streams
# each VOD directly from Twitch — no downloads.
#
#   ./scripts/backfill-vods.sh <vod_id> [vod_id...]
#
# Afterwards: import-when-done.sh (detached; imports each VOD as its chain
# finishes and redeploys the site) or import-vod.sh (one VOD) land each day
# in the live database. merge-backfill.sh still rebuilds everything
# chronologically, but it does not apply import-vod.sh's final-act split
# normalisation, so only feed it per-VOD databases written by a current
# binary, and its --swap drops every marathon and Big 20 import (it refuses
# without NG_MERGE_SWAP_LOSSY=1; see its header). Broadcast start times are fetched from Twitch automatically, so
# runs land on the original timeline. Workers run under `nice` so the live
# bot keeps priority. The timer is read as live reads it (the learned reader,
# then the glyph reader, measured at ~2 ms a frame when it alone read the
# timer here); tesseract still reads the frames both decline, the splits and
# counter crops, and the pane's title and reference rows at each lock and
# every 60 s.
#
# Assumes the release binary at target/release/ngtwitchtimer
# (scripts/build-release.sh), the AppImage tessdata under
# ~/.local/opt/tesseract-appimage, the weights in assets/timer_ocr.json, the
# templates in assets/glyphs.json, and live.toml beside it (the two Ninja
# Gaiden layouts are copied from it; see below); edit the generated config
# below for a different install. Per VOD it writes
# backfill-db/vod-<id>.db and backfill-logs/obs-<id>.jsonl, replacing an
# earlier pass over the same VOD. A VOD whose analysis fails is reported and
# the chain moves on; its session is left open, so import-vod.sh and
# import-when-done.sh skip it until it is re-run.
set -uo pipefail
cd "$(dirname "$0")/.."
mkdir -p backfill-logs backfill-db
# One OpenMP thread per worker: tesseract's threads only spin-wait on crops
# this small, and several workers on one box otherwise starve each other.
export OMP_THREAD_LIMIT=1 OMP_NUM_THREADS=1

# The generated config below is NOT derived from live.toml, on purpose: under
# live's follow_title = "any" a pass would hold every game of the day, and
# import-vod.sh replaces every (game, category) pair a pass holds, so a
# derived config would let a Ninja Gaiden backfill delete the Big 20 and
# marathon rows import-big20.sh and import-arcathlon.sh landed. What it must
# still follow is how live READS Ninja Gaiden, because its passes replace
# live's rows of that game. By 2026-12-16 it had drifted three ways (review
# that day): the glyph reader where live runs the learned one, the default
# illegible_reset_count (180 frames, 90 s at 2 fps, shorter than a mid-roll)
# where live sets 360, and no arcathlon-ng layout, the marathon scene's Ninja
# Gaiden pane that lost every run but one on three days until live had it.
# Those three are ported; the two Ninja Gaiden layouts are copied from
# live.toml at run time, by name, so a recalibration there reaches here.
# Anything else changed in live.toml's [timer], [detection] or [splits] must
# be ported by hand.
layouts=$(awk -v want=' ng-theme arcathlon-ng ' '
  function flush() { if (keep) printf "%s\n", blk; blk = ""; keep = 0 }
  /^\[/ { flush(); inl = ($0 == "[[layouts]]") }
  inl && /^name = "/ { n = $0; sub(/^name = "/, "", n); sub(/".*/, "", n); if (index(want, " " n " ")) keep = 1 }
  inl && !/^[[:space:]]*(#|$)/ { blk = blk $0 "\n" }
  END { flush() }' live.toml)
for name in ng-theme arcathlon-ng; do
  grep -qx "name = \"$name\"" <<<"$layouts" || { echo "!!! live.toml has no [[layouts]] named $name; not starting a backfill without it" >&2; exit 1; }
done

for id in "$@"; do
  cfg=$(mktemp /tmp/ngbackfill-XXXXXX.toml)
  cat > "$cfg" <<EOF
[stream]
channel = "arcus"
source = "vod"
vod_id = "$id"
# 480p30: timer, splits AND the attempt counter all read cleanly (verified
# against 1080p on the same footage) at ~10x less decode work than 1080p60.
quality = "480p30"
# Two reads a second: catches attempts that die within three seconds and the
# run number on far more short ones; halves backfill speed. A chain still runs
# at roughly 5-10x realtime with the glyph reader (about 15x while locked on
# the timer; slower over stretches with no timer on screen, or with other
# chains and the live bot sharing the box).
fps = 2

[ocr]
engine = "auto"
tessdata_path = "$HOME/.local/opt/tesseract-appimage/usr/share/tesseract-ocr/5/tessdata"

[timer]
crop_x = 285
crop_y = 800
crop_w = 390
crop_h = 100
threshold = 60
retry_thresholds = [75, 45]
# As live.toml: the learned reader first, the purpose-built glyph reader for
# what it declines, tesseract for what both decline.
reader = "cnn"
cnn_weights = "$PWD/assets/timer_ocr.json"
glyph_templates = "$PWD/assets/glyphs.json"

[splits]
enabled = true
crop_x = 535
crop_y = 498
crop_w = 135
crop_h = 288

[detection]
# Nobody finishes NG Any% under 11:00 (WR 11:32): a "finish" below that is a
# frozen timer (stream stall, pause), not a run.
min_final_ms = 660000
# As live.toml: frames, and this analyses 2 fps, so the default 180 would
# write a run off as "disappeared" after 90 s, shorter than a mid-roll ad.
illegible_reset_count = 360

[game]
name = "Ninja Gaiden (NES)"
category = "Any%"
acts = [
  { name = "Act 1", end_ms = 58000 },
  { name = "Act 2", end_ms = 175000 },
  { name = "Act 3", end_ms = 262000 },
  { name = "Act 4", end_ms = 425000 },
  { name = "Act 5", end_ms = 585000 },
  { name = "Act 6" },
]

[attempts_counter]
enabled = true
crop_x = 552
crop_y = 462
crop_w = 120
crop_h = 34

# The ng-theme and arcathlon-ng layouts, as live.toml has them (see above).
$layouts

[database]
# One db per VOD so several chains can run in parallel; merge chronologically
# afterwards (attempt numbers are assigned per db, so the merge renumbers).
path = "backfill-db/vod-$id.db"

[debug]
obs_log = "backfill-logs/obs-$id.jsonl"
EOF
  echo "=== VOD $id — $(date -Is) ==="
  # A rerun must replace, not append to, an earlier pass over the same VOD.
  rm -f "backfill-db/vod-$id.db" "backfill-db/vod-$id.db-wal" "backfill-db/vod-$id.db-shm" \
        "backfill-logs/obs-$id.jsonl"
  if ! nice -n 15 ./target/release/ngtwitchtimer --config "$cfg" run; then
    echo "!!! VOD $id failed; continuing with the next one"
  fi
  rm -f "$cfg"
done
echo "=== backfill complete $(date -Is) ==="
