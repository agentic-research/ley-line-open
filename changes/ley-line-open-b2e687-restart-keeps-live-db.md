Section: Fixed

- **A daemon restart no longer deletes the store when the control block
  reads as never published** (found under epic `ley-line-open-b2e687`; no
  bead of its own yet). `live.db` holds `_tree`, `source_blobs` and every
  accepted proposal, and the control block is published from it. At start
  the daemon unlinked `live.db`, `-wal` and `-shm` as "stale" whenever the
  control block had no published root, which is also what a control file
  that was removed, a publisher killed inside the seqlock, or a daemon
  killed before its first publish looks like. Without `--source` that was
  the only copy of the accepted writes. An existing `live.db` is now always
  reopened and the first publish repairs the control block; only
  `--reset-arena` discards it. A file at that path that will not open is
  refused by name and left as it is, and the refusal suggests
  `--reset-arena` only when SQLite reports that it is not a database.
  Deleting `<arena>.ctrl` therefore no longer resets a daemon: use
  `--reset-arena`.
