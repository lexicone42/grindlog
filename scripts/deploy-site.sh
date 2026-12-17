#!/usr/bin/env bash
# Build the records site from the live database and push it to
# https://ng.lexicone.com (S3 + CloudFront, stack: infra/site-stack.yml).
#
#   ./scripts/deploy-site.sh              # fill run numbers + build + upload + invalidate
#   ./scripts/deploy-site.sh --infra      # also update the existing CFN stack
#   ./scripts/deploy-site.sh --prune-only # list the orphaned generated pages (dry run)
#
# Orphaned generated pages (a renamed game's old page) are listed on every
# deploy and deleted only with NG_PRUNE_PAGES=1 in the environment; see
# prune_orphans below.
#
# --infra passes no parameters, so it can only update a stack that already
# exists (CloudFormation reuses the previous values). Create it once by hand
# with your Route53 zone id, which the template does not default:
#   aws cloudformation deploy --region us-east-1 --stack-name grindlog-site \
#     --template-file infra/site-stack.yml --parameter-overrides HostedZoneId=Z...
#
# It writes to the live database first: fill-run-numbers.sh fills in
# ls_attempt numbers inferred from neighbouring runs. Normally cron runs this
# for you: deploy-if-live.sh (every 10 minutes while a live session is open,
# and once after it closes) runs it, and a nightly entry runs it directly; the schedule lives in
# the crontab, not in the repo. import-when-done.sh and import-vod.sh
# --deploy call it too. Run it by hand to publish right away, after an import
# or a hand edit of the database.
set -euo pipefail
cd "$(dirname "$0")/.."
# One deploy at a time, build and upload both. build-site.sh holds its own
# lock only while it builds, and empties the generated directories as it
# starts: a second deploy starting while the first was still uploading
# took the pages out from under it. The marathon import's deploy began at
# 05:48 on 2026-12-12, -15 and -16, the ten-minute cron's at 05:50:00, and
# the first died at 05:50:06 on "site/game/gimmick/index.html does not
# exist" (the second one did publish). The later one waits its turn.
exec 8> .deploy-site.lock
flock 8
# Cron appends this script's output to logs/deploy.log; the marker lets
# healthcheck.sh find the last deploy's entry and its start time.
echo "=== $(date -Is) deploy start"

REGION=us-east-1
STACK=grindlog-site
DOMAIN=ng.lexicone.com

# ---- orphaned generated pages
# The pages under game/, arcathlon/, rando/ and big20/runs/ are rebuilt whole
# on every build (build-site.sh empties their directories first), and the
# upload above only adds and replaces. A page whose game was renamed or is
# no longer listed, or a full run that is no longer one, would stay live
# for ever. So every key under those prefixes shaped like a generated page
# (<prefix>/<one segment>/index.html) that the last complete build did not
# produce is an orphan. Nothing else is ever considered: not api/ (the
# per-day feed keeps its own history), not the index, not big20/index.html
# or big20/runs/index.html (always built), not any other shape of key.
#
# What the build produced is read from site/generated-pages.txt, which
# build-site.sh writes in one rename at the end of a build, under its lock,
# and never from the directories: another deploy's build empties those and
# fills them again while this one runs (the 23:50 cron starts two deploys in
# the same minute, and imports deploy too), and a half-built tree would make
# live pages look like orphans.
#
# A DRY RUN unless NG_PRUNE_PAGES=1: it prints what it would delete, and
# since it deletes nothing it never alarms ("!!!" is what healthcheck.sh
# reports): a guard that would refuse says so on a plain line, and the list
# is printed anyway for review. A live run refuses, with "!!!", when there
# is no page list, when a prefix has no page in it (a build that produced
# nothing there is broken, not a reason to empty the site), when the bucket
# cannot be listed, or when it would delete more than half of a prefix's
# pages and more than 20, unless NG_PRUNE_FORCE=1 says that is intended.
prune_orphans() {
  local prefix re listing built local_keys remote orphans n_remote n_orphans live=0 refused=0 key say
  local pages=site/generated-pages.txt
  if [ "${NG_PRUNE_PAGES:-0}" = 1 ]; then live=1; say='!!! prune:'; else say='prune (dry run):'; fi
  if [ ! -s "$pages" ]; then
    echo "$say no list of generated pages at $pages (build-site.sh writes it); nothing deleted"
    [ "$live" = 1 ] && return 1
    return 0
  fi
  # One read: the list may be replaced by another build while this loop runs.
  built=$(LC_ALL=C sort -u "$pages")
  for prefix in game/ arcathlon/ rando/ big20/runs/; do
    re="^${prefix}[^/]+/index\\.html\$"
    local_keys=$(grep -E "$re" <<<"$built" || true)
    if ! listing=$(aws s3api list-objects-v2 --bucket "$DOMAIN" --prefix "$prefix" --region "$REGION" --output json); then
      echo "$say cannot list s3://${DOMAIN}/${prefix}; nothing deleted there"
      refused=$live; continue
    fi
    [ -n "$listing" ] || listing='{}'
    remote=$(jq -r '.Contents[]?.Key' <<<"$listing" | grep -E "$re" | LC_ALL=C sort -u || true)
    orphans=$(LC_ALL=C comm -23 <(printf '%s\n' "$remote" | sed '/^$/d') <(printf '%s\n' "$local_keys" | sed '/^$/d'))
    n_remote=$(printf '%s\n' "$remote" | sed '/^$/d' | wc -l)
    n_orphans=$(printf '%s\n' "$orphans" | sed '/^$/d' | wc -l)
    [ "$n_orphans" -eq 0 ] && continue
    if [ -z "$local_keys" ]; then
      echo "$say no generated page under $prefix; a live run will not delete its $n_orphans published page(s)"
      refused=$live; [ "$live" = 1 ] && continue
    elif [ "$n_orphans" -gt 20 ] && [ $((n_orphans * 2)) -gt "$n_remote" ] && [ "${NG_PRUNE_FORCE:-0}" != 1 ]; then
      echo "$say $n_orphans of $n_remote pages under $prefix would go; a live run will not delete them without NG_PRUNE_FORCE=1"
      refused=$live; [ "$live" = 1 ] && continue
    fi
    while IFS= read -r key; do
      [ -n "$key" ] || continue
      if [ "$live" = 1 ]; then
        echo "prune: deleting s3://${DOMAIN}/${key}"
        aws s3 rm "s3://${DOMAIN}/${key}" --region "$REGION" --only-show-errors
      else
        echo "prune (dry run): would delete s3://${DOMAIN}/${key}"
      fi
    done <<<"$orphans"
  done
  [ "$live" = 1 ] || echo "prune: dry run; set NG_PRUNE_PAGES=1 to delete"
  return $refused
}

if [ "${1:-}" = "--prune-only" ]; then
  # Only the orphan check, against the pages already built in site/ (no
  # build, no upload): a dry run unless NG_PRUNE_PAGES=1.
  prune_orphans
  exit $?
fi

if [ "${1:-}" = "--infra" ]; then
  echo "--- deploying CloudFormation stack ${STACK} ---"
  aws cloudformation deploy \
    --region "$REGION" \
    --stack-name "$STACK" \
    --template-file infra/site-stack.yml \
    --no-fail-on-empty-changeset
fi

# Fill in run numbers that can be inferred from their neighbors first.
./scripts/fill-run-numbers.sh ninja-gaiden.db | tail -1
./scripts/build-site.sh

echo "--- uploading ---"
aws s3 cp site/index.html "s3://${DOMAIN}/index.html" \
  --region "$REGION" \
  --content-type "text/html; charset=utf-8" \
  --cache-control "public, max-age=60"
# A page per Arcathlon, at /arcathlon/<n>/ and /rando/<day>/. Uploaded to the
# directory key with no trailing filename so the URL a reader shares has no
# ".html" in it; the bucket serves index documents. Named explicitly rather
# than synced, like everything else here, so a stale local file cannot be
# published by accident — but that also means a NEW kind of page has to be
# added here or it silently never ships.
event_pages=0
for page in site/arcathlon/*/index.html site/rando/*/index.html site/game/*/index.html \
            site/big20/index.html site/big20/runs/index.html site/big20/runs/*/index.html; do
  [ -e "$page" ] || continue
  key=${page#site/}
  aws s3 cp "$page" "s3://${DOMAIN}/${key}" --region "$REGION" --only-show-errors \
    --content-type "text/html; charset=utf-8" --cache-control "public, max-age=300"
  event_pages=$((event_pages + 1))
done
echo "uploaded $event_pages event page(s)"
prune_orphans || echo "!!! prune: orphaned pages left in place (see above)"
# The machine-readable data (build-site.sh writes site/api/v1/) and the static
# documents that describe it. They are not invalidated: their max-age is what
# governs freshness at the edge, and a minute is the promise made in the docs.
# (The one exception, a changed closed day of the per-day feed, is below.)
for f in latest summary report index; do
  aws s3 cp "site/api/v1/$f.json" "s3://${DOMAIN}/api/v1/$f.json" --region "$REGION" --only-show-errors \
    --content-type "application/json; charset=utf-8" --cache-control "public, max-age=60"
done
# The per-day feed (`report --api-dir`, src/api.rs), driven by its manifest so
# a stale local file is never uploaded; absent until build-site.sh has built
# it once (it keeps the previous one when a build fails). A closed day is
# cached a year at the edge (s-maxage) but only a minute in a browser
# (max-age): its bytes change only when its database rows do — a VOD import
# replaces the whole day and renumbers attempt_number across the database,
# run numbers get filled in later — and the manifest's sha256 says when. A
# closed day already published as closed with these very bytes is not
# re-uploaded; one published closed with other bytes gets the days/ prefix
# invalidated (one wildcard path, whatever the count) before the new manifest
# goes up, so a failed invalidation leaves the old manifest in place and the
# next deploy sees the change again.
manifest=site/api/v1/manifest.json
days_changed=0
if [ -f "$manifest" ]; then
  # The manifest published last time. No object yet means the first deploy
  # of the feed; any other failure to read it is not a reason to skip the
  # invalidation, so it stops the deploy.
  prev_err=$(mktemp)
  if prev=$(aws s3 cp "s3://${DOMAIN}/api/v1/manifest.json" - --region "$REGION" --only-show-errors 2>"$prev_err"); then
    jq -e .days <<<"$prev" >/dev/null 2>&1 \
      || { echo "the published manifest is not the expected JSON; not deploying" >&2; rm -f "$prev_err"; exit 1; }
  elif grep -qE 'NoSuchKey|\(404\)|does not exist|Not Found' "$prev_err"; then
    echo "no manifest published yet: first deploy of the per-day feed"
    prev='{"days":[]}'
  else
    echo "cannot read the published manifest: $(cat "$prev_err"); not deploying" >&2
    rm -f "$prev_err"; exit 1
  fi
  rm -f "$prev_err"
  while IFS=$'\t' read -r day path closed sha; do
    # The sha256 this day was last published with, if it was published closed.
    old=$(jq -r --arg d "$day" '[.days[] | select(.day == $d and .closed == true) | .sha256] | first // empty' <<<"$prev")
    if [ "$closed" = true ]; then
      [ "$old" = "$sha" ] && continue
      cc="public, max-age=60, s-maxage=31536000"
    else
      cc="public, max-age=60"
    fi
    if [ -n "$old" ]; then echo "closed day $day changed since it was published"; days_changed=1; fi
    aws s3 cp "site/api/v1/$path" "s3://${DOMAIN}/api/v1/$path" --region "$REGION" --only-show-errors \
      --content-type "application/json; charset=utf-8" --cache-control "$cc"
  done < <(jq -r '.days[] | [.day, .path, .closed, .sha256] | @tsv' "$manifest")
  aws s3 cp site/api/v1/history.json "s3://${DOMAIN}/api/v1/history.json" --region "$REGION" --only-show-errors \
    --content-type "application/json; charset=utf-8" --cache-control "public, max-age=60"
  aws s3 cp site/api/v1/schema.json "s3://${DOMAIN}/api/v1/schema.json" --region "$REGION" --only-show-errors \
    --content-type "application/json; charset=utf-8" --cache-control "public, max-age=3600"
fi

DIST_ID=$(aws cloudformation describe-stacks --region "$REGION" --stack-name "$STACK" \
  --query "Stacks[0].Outputs[?OutputKey=='DistributionId'].OutputValue" --output text)
# The feed's other files are never invalidated (their max-age is the promise
# made in the docs); the long-cached day files are, and only when one changed.
paths=("/index.html" "/")
# The event pages are regenerated on every build from whatever the database
# now holds, so a re-import or a roster correction changes them; at
# max-age=300 an uninvalidated edge would serve the old table for five
# minutes after a deploy that exists to fix it.
[ "$event_pages" -gt 0 ] && paths+=("/arcathlon/*" "/rando/*" "/game/*" "/big20/*")
[ "$days_changed" = 1 ] && paths+=("/api/v1/days/*")
aws cloudfront create-invalidation --distribution-id "$DIST_ID" --paths "${paths[@]}" \
  --query 'Invalidation.Id' --output text

# The manifest goes last, once everything it points at is in place and the
# invalidation is in.
if [ -f "$manifest" ]; then
  aws s3 cp "$manifest" "s3://${DOMAIN}/api/v1/manifest.json" --region "$REGION" --only-show-errors \
    --content-type "application/json; charset=utf-8" --cache-control "public, max-age=60"
fi
aws s3 cp site/static/api/v1/README.md "s3://${DOMAIN}/api/v1/README.md" --region "$REGION" --only-show-errors \
  --content-type "text/markdown; charset=utf-8" --cache-control "public, max-age=3600"
aws s3 cp site/static/api/index.json "s3://${DOMAIN}/api/index.json" --region "$REGION" --only-show-errors \
  --content-type "application/json; charset=utf-8" --cache-control "public, max-age=3600"
aws s3 cp site/static/llms.txt "s3://${DOMAIN}/llms.txt" --region "$REGION" --only-show-errors \
  --content-type "text/plain; charset=utf-8" --cache-control "public, max-age=3600"
aws s3 cp site/static/404.html "s3://${DOMAIN}/404.html" --region "$REGION" --only-show-errors \
  --content-type "text/html; charset=utf-8" --cache-control "public, max-age=3600"

echo "live: https://${DOMAIN}/"
