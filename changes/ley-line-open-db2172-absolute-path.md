Section: Changed

- **confinement/v1's JSON Schema refuses a path whose first component is
  `..`** (bead `ley-line-open-db2172`). The `AbsolutePath` pattern's
  lookahead missed a leading `..` (`/..`, `/../x`), which every LLO parser
  already refused; its RE2-compatible rewrite, which Go validators can
  compile, refuses it too. `GuestPath` is RE2-compatible as well. A
  document the parser accepted is unaffected; an independent validator
  using the schema now agrees with the parser here. Pinned by the reject
  vector `socket-path-leading-dot-dot` in `manifest-guest-port.json`.
