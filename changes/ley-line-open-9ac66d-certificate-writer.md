Section: Added

- **`leyline_sign.wasm` writes a lease certificate** (bead
  `ley-line-open-9ac66d`, cloister's ask 6). `leyline_write_tbs_certificate`
  gives the TBSCertificate for a subject key, a serial, a validity window
  (UTCTime through 2049, GeneralizedTime from 2050) and the Interlace claims
  there are, and `leyline_write_certificate` puts an Ed25519 signature on it,
  so the caller signs with a key the wasm never holds. They write the golden
  certificate byte for byte. The test minter now writes through them, and no
  longer panics on a time from 2050.
