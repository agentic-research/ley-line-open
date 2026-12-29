Section: Fixed

- **A directory removed from the source directory leaves nothing behind** (bead
  `ley-line-open-b2e687`). When a write through a mount was the first to notice
  that the directory it went into was gone, the store dropped the directory's
  other files and kept their syntax rows, so queries answered from files that
  no longer existed until the next whole pass. Such a file that the store had
  changed since was dropped too, with no conflict reported. Each is now judged
  as it would be on its own: gone with its rows, or kept and reported.
- **A checkout's first proposal cannot be undone by the directory's older
  bytes** (bead `ley-line-open-b2e687`). A library caller that proposed to a
  checkout it had never reconciled had the write replaced by the file on disk.
  The daemon reconciles at its start and was not affected.
