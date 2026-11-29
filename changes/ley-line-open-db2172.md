Section: Added

- **A declared channel can reach a guest workload as a UNIX socket**
  (bead `ley-line-open-db2172`, GitHub #601). A confinement/v1 §6
  `connect` or `bind` grant may carry `guestPath` in place of `guestPort`:
  the guest init binds the dial socket at that path (mode 0600) before the
  workload starts, or joins a host peer to the workload's listener there,
  never through a symbolic link. A grant carries one guest address; the
  path is absolute, at most 107 bytes, in POSIX portable filename
  characters. A broker connection's endpoint may be presented either way
  (ADR-0046 cross-document rule, otherwise unchanged). LLO libkrun patch
  `0017`; the init now reads the channel list from a file the worker
  writes, so long paths do not overflow the guest kernel command line.
  Refused by name on the native tier, under `/work` or `/data`, and off
  macOS.
