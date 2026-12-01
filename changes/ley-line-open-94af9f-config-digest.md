Section: Breaking

- **Every resolved microVm `ExecutionDaemonConfig` has a new `configDigest`,
  and `BackendDeployment::MicroVm` has a new field** (bead
  `ley-line-open-94af9f`).
  - The resolved document now always carries
    `backend.microVm.persistentStateRoot` (`null` when unset), so the
    canonical bytes and `configDigest` of every `backend.microVm` document
    change, even one that does not set the field. A launcher that pins a
    digest (`--expect-config-digest`, or a stored `configDigest`) re-pins it
    from this release's `--print-config`. Native documents are unchanged.
  - The deployment-config/v1 vectors `microvm-every-field` and
    `cloister-host-runtime-shape` (`execution-daemon-config-cases.json`) and
    `cloister-host-runtime-shape` (`toml-equivalence.json`) are re-pinned,
    with `VECTORS.sha256`; `cloister-host-runtime-shape` moves to
    `blake3-256:33909242…`.
  - Rust API: `leyline_runtime::deployment::BackendDeployment::MicroVm`
    gains `persistent_state_root: Option<PathBuf>`, and
    `leyline_schema_spec::deployment_config::BackendSettings::MicroVm` gains
    `persistent_state_root: Option<String>`. An embedder that destructures
    either variant without `..` adds the field. The new reason
    `state-root-overlaps` is a new `Reason` variant.
