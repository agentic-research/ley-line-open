Section: Fixed

- **`broker_control` tests no longer fail with ETXTBSY on Linux** (bead
  `ley-line-open-fb9dc6`). Every test in the binary now holds
  `common::serial()`, as every other runtime test binary that writes an
  executable fixture does: a stand-in broker script written on one test
  thread could be inherited, open for writing, by another thread's fork, and
  its exec then failed with "Text file busy". Test-only.
