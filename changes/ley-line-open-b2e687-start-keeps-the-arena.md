Section: Fixed

- **A daemon start no longer cuts a grown arena back to `--arena-size-mib`**
  (found under epic `ley-line-open-b2e687`; no bead of its own yet). A
  snapshot grows the arena when the image outgrows it, and buffer offsets
  derive from the file's length. Every start set the file's length to the
  flag's value (64 MiB by default), so after any growth the next start cut
  or moved the published image while the control block still advertised the
  grown size and root: a reader mapping the advertised size faulted past the
  end of the file, and the arena could no longer restore a lost `live.db`.
  An existing arena now keeps its length; the flag sizes a new arena only. A
  control block whose recorded size disagrees with the file is corrected to
  the file's length, root unchanged.
- **Recovering `live.db` from the arena no longer replays a write-ahead log
  left by the lost file.** SQLite replays any `-wal` it finds beside a
  database, so the recovered store was the published image plus whatever
  pages that log held. The log is now set aside as `<live.db>-wal.orphaned`
  and the recovered store is exactly the published image; the start says so.
- **The refusal of a `live.db` written by another projection version no
  longer reads as "delete the .db" without saying that the file is also the
  store.** It now says what deleting it loses.
