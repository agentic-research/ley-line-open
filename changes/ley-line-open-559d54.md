Section: Fixed

- **`task clippy` lints test, bench and example code** (bead
  `ley-line-open-559d54`). It runs `cargo clippy --workspace --all-targets`,
  so `task ci` lints every target on macOS locally and on Linux in `ci.yml`,
  where Linux-only test code compiles. The lints already present in tests,
  benches and examples on both platforms are fixed.
