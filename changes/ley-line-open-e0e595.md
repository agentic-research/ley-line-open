Section: Added

- **A microVM service can keep state across runs** (bead
  `ley-line-open-e0e595`, GitHub #600). confinement/v1 §2 `guestState`
  names one namespace in the signed document; the operator provisions
  `<dir>/<name>` under the execution daemon's new `--persistent-state-root`,
  and the workload sees it read-write at `/data` on every run granted it,
  one VM at a time (a second is refused `resourceConflict`, retryable).
  Without the flag, with an unprovisioned or linked namespace, or with a
  root another user can write, the run is refused by name before its
  rootfs is copied. On a daemon with a state root, every run's §6 socket
  and every broker endpoint beneath the root is refused, before the
  broker binds it. Every virtio-fs share (`/data`, `/work`) is now mounted
  nosuid and nodev (LLO libkrun patch `0018`). The native tier and
  non-macOS hosts refuse the grant. Vectors in
  `confinement/v1/test-vectors/manifest-guest-state.json`.
