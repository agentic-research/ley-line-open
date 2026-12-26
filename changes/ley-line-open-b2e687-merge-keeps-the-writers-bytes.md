Section: Fixed

- **A save through a mount no longer loses another writer's edit when a
  FLUSH arrives in the middle of it** (found under epic
  `ley-line-open-b2e687`; no bead of its own yet). When a FLUSH merged a
  save with another writer's change, the open handle silently switched to the
  merged bytes. An `fsync`, or a forked child closing its copy of the
  descriptor, sends a FLUSH before the writer sets the file's length, and
  that length then cut the other writer's lines off the merged bytes; both
  saves reported success. A FUSE or guest handle now keeps its writer's own
  bytes, and its next edit merges from them. The next open serves the merged
  file. An edit that then meets the other writer's lines is `ESTALE`, where
  it used to land over them.
- **Renaming a file no longer hides another writer's edit from a handle
  opened before it.** The rename gave every open handle the current blob as
  its base, so a later save made from older bytes landed as a plain replace
  and undid the edit. A handle now keeps the base it read.
- An `O_APPEND` write through a mount goes at the end of the handle's bytes
  when the kernel's size counts lines another writer landed, instead of
  leaving a gap of NULs.
