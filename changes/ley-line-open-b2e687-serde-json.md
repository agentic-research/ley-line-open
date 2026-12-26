Section: Security

- **`serde_json` 1.0.157, for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and
  RUSTSEC-2026-0659** (no bead of its own yet). RUSTSEC-2026-0650 lets a
  crafted JSON document get past the parser's nesting limit and overflow the
  stack. RUSTSEC-2026-0649 lets a `RawValue` read from a map hold text that is
  not one JSON value. RUSTSEC-2026-0659 is undefined behavior when a map with
  `bool` keys is read from untrusted JSON; no LLO type has such a key.
  `Cargo.lock` only.
