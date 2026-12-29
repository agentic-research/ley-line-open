Section: Fixed

- **One file the parser cannot take no longer stops the others** (bead
  `ley-line-open-18bfdd`). A file that made the parser panic, or that had more
  syntax nodes than one file can number, failed the whole parse, and with it
  the daemon's start or the proposal it was in. One nested thousands of levels
  deep (a file of `[`) overflowed the stack and ended the daemon. Each is now
  stored with a diagnostic and left out of the projection, as a binary or
  oversized file is; the nesting limit is 4,096 levels.
