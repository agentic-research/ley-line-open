Section: Added

- **`backend.microVm.persistentStateRoot` in execution deployment config**
  (bead `ley-line-open-94af9f`). An `ExecutionDaemonConfig` document can name
  the directory of provisioned guestState namespaces, which until now only
  `--persistent-state-root` could set. It defaults to `null` (no persistent
  state) and is fail-closed. A relative path is refused like every path,
  and the host check refuses a root that is missing, not a directory, or
  writable by anyone but the daemon user: the rule each run's guestState
  admission already applied. Every resolved microVm document now carries the
  key, so its `configDigest` changes; the pinned vectors are updated.
