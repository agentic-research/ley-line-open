Section: Fixed

- **A closed store ends its threads at once** (bead `ley-line-open-b2e687`).
  The daemon's pool of readers kept three timer threads for up to 30 s after
  the store closed, so a process that opened about a thousand stores in that
  time ran out of threads on macOS. The timer closed idle readers only to open
  them again, and is gone. The daemon opens one store and is not affected.
