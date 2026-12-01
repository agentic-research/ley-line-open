Section: Added

- **`backend.microVm.persistentStateRoot` in execution deployment config**
  (bead `ley-line-open-94af9f`). An `ExecutionDaemonConfig` document can name
  the directory of provisioned guestState namespaces, which until now only
  `--persistent-state-root` could set. It defaults to `null` (no persistent
  state) and is fail-closed. A relative path is refused like every path. A
  root that shares a directory with the CAS root, the run root or the source
  tree, or contains the state directory, is refused (`state-root-overlaps`),
  on the spelling and again on the host. The host check also refuses a root
  that is missing, not a directory, or writable by anyone but the daemon
  user: the rule each run's guestState admission already applied. The
  resolved microVm document always carries the key, which changes its
  `configDigest` (see Breaking).
