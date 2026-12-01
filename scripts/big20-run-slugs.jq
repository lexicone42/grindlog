# The full-run pages build-site.sh renders, one per run-through of the Big 20
# report block: [{slug, started_at_ms}], oldest first. The slug is the run's
# day, with "-2", "-3" for a second and third run that day; the pages' own
# links (runSlug in site/big20.html, big20-runs.html, big20-run.html) follow
# the same rule, and a game page links a run only when its slug is in this
# list (a run cut from the report after the race has no page).
[(.big20.run_throughs // [])[] | {day, started_at_ms}]
| sort_by(.started_at_ms)
| group_by(.day)
| map(to_entries[]
      | {slug: (.value.day + (if .key > 0 then "-" + ((.key + 1) | tostring) else "" end)),
         started_at_ms: .value.started_at_ms})
| sort_by(.started_at_ms)
