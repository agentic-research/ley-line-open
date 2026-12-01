Section: Breaking

- **Every resolved microVm `ExecutionDaemonConfig` has a new `configDigest`**
  (bead `ley-line-open-94af9f`). The resolved document now always carries
  `backend.microVm.persistentStateRoot` (`null` when unset), so the canonical
  bytes and `configDigest` of every `backend.microVm` document change, even
  one that does not set the field. A launcher that pins a digest
  (`--expect-config-digest`, or a stored `configDigest`) re-pins it from this
  release's `--print-config`. The deployment-config/v1 vectors
  `microvm-every-field` and `cloister-host-runtime-shape`
  (`execution-daemon-config-cases.json`) and `cloister-host-runtime-shape`
  (`toml-equivalence.json`) are re-pinned, with `VECTORS.sha256`. Native
  documents are unchanged.
