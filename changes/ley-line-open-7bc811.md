Section: Security

- **Refuse small-order Ed25519 keys** (bead `ley-line-open-7bc811`). A
  small-order key, such as the identity point, accepts a forged signature
  over any message under non-strict verification. `--trust-key` now refuses
  one at daemon start, and envelope and RunGrant verification treat a
  signature under one as invalid.
