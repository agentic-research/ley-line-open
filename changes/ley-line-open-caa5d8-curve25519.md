Section: Security

- **curve25519-dalek 5.1.0** (RUSTSEC-2026-0620, bead `ley-line-open-caa5d8`).
  The lockfile moves curve25519-dalek, which ed25519-dalek 3.0.0 pulls in,
  from 5.0.0 to 5.1.0, fixing a scalar multiplication arithmetic bug in the
  AVX-512 backend. No source change.
