Section: Fixed

- **`execution-author grant` checks a grant's connections before signing**
  (bead `ley-line-open-bdb202`). A grant's `connectionsDigest`,
  `connectionsDocument` and `credentialBrokerRefs` marker
  `cloister/connections/v1` must follow ADR-0046 S3, as the daemon checks
  after the signature. `grant` now refuses a grant that breaks the rule by
  name, before it emits signing bytes. `leyline_runtime::authorization::check_grant_connections`
  exposes the daemon's own check over unsigned grant bytes.
