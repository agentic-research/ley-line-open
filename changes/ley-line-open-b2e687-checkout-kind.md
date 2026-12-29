Section: Fixed

- **An accepted write the source directory refuses stays accepted** (bead
  `ley-line-open-b2e687`). When the source directory could not take an entry
  (a read-only directory, a full disk), the next pass over the whole
  directory, as at a daemon's start, read the directory's older version and
  put it back in the store: the accepted write was gone, and nothing said so.
  The store now keeps its side, reports the path, and writes it once the
  directory takes it.
- **A path that changes kind is replaced in the source directory.** When a
  proposal deleted a file and created a directory of its name, or the
  reverse, the store took it and the source directory kept the old entry,
  with an error at every reconcile. When the deleted entry was a symlink to a
  directory, the new files could be written through it into its target, over
  files of the same name, and were recorded at the target's path, which
  refused every later write to them. The old entry is now removed first. A
  directory that holds something the store does not is kept and reported, and
  what is in it is not taken into the store over the accepted file.
- **A directory replaced by a link or a file takes its paths with it, in a
  scoped pass as in a whole one.** A pass over named paths read a path beneath
  a link as if it were an entry of its own, and skipped one beneath a file, so
  the store kept entries the directory no longer had until a whole pass.
  Nothing is read, written or removed through a link beneath the source
  directory now.
