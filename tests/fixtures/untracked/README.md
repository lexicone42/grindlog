Two whole marathon broadcasts as the deployed build read them under the
live layouts, for `marathon::event_boards::an_untracked_board_stands_for_the_whole_marathon`.

- `<day>-boards-<vod>.json`: the nightly self-audit's board log
  (`self-audit/boards-<vod>.jsonl`), one pane pass a line, cut down to what
  `marathon::sighting` reads: `jq -c '{t_ms,at_ms,title,subtitle,rows:[.rows[]|{name,cells}]}'`.
- `<day>-finishes-<vod>.tsv`: every `Finished` event that build's state
  machine made of the timer, from `self-audit/obs-<vod>.jsonl`: second of
  the video, final time in ms. The ones of an hour or more are the
  marathon's running total.

2026-11-13 (Arcathlon #5) and 2026-11-16 (#6) are the two of November's
eleven marathons on which an untracked board was let go while the marathon
was still on.
