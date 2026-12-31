# leyline-sign

Signing for the Σ substrate: the at-rest `Head` root signer/verifier, plus CMS
primitives and a gpgsm-compatible binary for jj commit signing.

## Signed Σ `Head` (workstreams S1 / S2 / S3)

- **`Ed25519RootSigner`** (`root_signer`, feature `root-signer`) — the one
  concrete `RootSigner` over Σ roots. Signs the canonical v3 head digest from
  `leyline_core::head_digest`, which binds the whole `HeadClaim`
  `(generation, rootHash, parentHash, parentDigest, storeRoot, parserId)` — never `rootHash`
  alone, so a signature cannot be replayed at another generation, grafted onto
  a forked chain, or cited for a store it did not attest (bead `b68fa6`; v3 since
  ADR-0047 M1). **S1.**
- **`verify_head`** — verify-on-load. Takes the head's `HeadClaim` (`None` when
  the head stamps no `storeRoot`/`parserId`) and returns a three-way verdict
  (`Valid` / `Invalid` / `Unsigned`): a present-but-invalid signature is refused
  under every policy, and so is a signature on a head with no claim or one made
  under the removed v1 or v2 digest; an absent one is left to caller policy so
  existing unsigned arenas keep working. **S2.**
- **`kid`** (`canonical_kid`, `is_canonical_kid_shape`; not feature-gated, so a
  wasm verifier can use it) — the substrate-canonical key identifier
  `lowercasehex(SHA-256(canonical SPKI)[:16])` ratified in signet ADR-012,
  gated against a pinned cross-language vector. `kid` selects a key; it never
  confers authority (`verify_head` still checks the signature against every
  trusted key — parity, not lookup). **S3.**

The signing/verification wiring in the CLI is opt-in via `LEYLINE_HEAD_SIGNING_KEY`
(sign) and `LEYLINE_HEAD_TRUSTED_KEYS` (verify), off by default.

## Ephemeral certificate verification (`cert_chain`)

- **`verify_cert_chain` / `verify_cert_path`** (wasm exports
  `leyline_verify_cert_chain`, `leyline_verify_cert_path`) — verify an
  Ed25519 end-entity certificate, directly under a trust-anchor public key
  or through Issuing CA intermediates, and return its claims as `CertClaims`
  (JSON over the FFI). Paths enforce issuer/subject name chaining,
  BasicConstraints, KeyUsage, pathLenConstraint and one epoch across the
  path.
- **Two profiles on `1.3.6.1.4.1.99999.1.*`.** cloister's Interlace profile
  and the notme / signet profile give `.1.5` and `.1.6` different meanings.
  A certificate carrying any of `.1.1`, `.1.2`, `.1.3`, `.1.8`, `.1.9` is
  read as the Signet profile (`profile = Signet`, JSON `"pr":"signet"`),
  and its `.1.5` / `.1.6` are never reported as `peer_fp` / `scope`.
  Everything else is the Interlace profile, whose claims are unchanged. See
  the `cert_chain` module documentation (bead `ley-line-open-9ac66d`).
- **Binding an anchor to its profile.** The profile is read from bytes the
  issuer signed. A caller that knows which profile an anchor issues passes
  it (`verify_cert_path_expecting`, or `expected_profile` on
  `leyline_verify_cert_path`: `0` either, `1` Interlace, `2` Signet), so a
  trusted issuer cannot present the other profile's claims.

## Ephemeral certificate writing (`cert_write`)

- **`tbs_certificate` / `certificate`** (wasm exports
  `leyline_write_tbs_certificate`, `leyline_write_certificate`) — the two
  halves of an Interlace certificate, for a caller whose signing key stays
  elsewhere, such as a Web Crypto key that cannot be exported. The first gives
  the bytes to sign for a subject key, serial, validity window and the claims
  there are. The second puts the Ed25519 signature on exactly those bytes.
  Neither sees a key, and `verify_cert_chain` reads back what they write.

## The key helper (`leyline-sign-helper`, feature `host`)

Signs with, or resolves, a key its host's keystore holds, over HTTP: `POST
/sign`, `GET /resolve`, `GET /healthz` (cloister ADR-0019).

- **Who may ask.** `LEYLINE_SIGN_CALLER_TOKENS=<caller>=<token>[,…]` names
  callers by bearer token. `--require-auth` refuses to start without it.
- **For which keys.** `LEYLINE_SIGN_SIGN_ALLOW` and
  `LEYLINE_SIGN_RESOLVE_ALLOW` list the URL prefixes each caller may name, as
  `<caller>=<prefix>[,<prefix>…][;…]`; the caller `*` is every caller.
  `--require-sign-allow` and `--require-resolve-allow` refuse to start with an
  empty list. An empty resolve list denies every URL; an empty sign list allows
  every one. A caller resolves every key whose URL begins with a prefix it is
  given, so two callers with prefixes that overlap share those keys. A resolve
  entry that covers a prefix of the sign list, or whose own text suggests a
  signing key (`master`, `-sk`), is refused at start. A resolve list that names
  no caller, `<prefix>[,<prefix>…]`, is `*`'s, and each of its prefixes begins
  with a scheme.
- **Where.** `--bind 127.0.0.1:8786` by default, and no address but a loopback
  one. `--bind unix:<absolute path>` binds a unix socket of mode 0600 instead.
  - Only the helper's user may be able to write the socket's directory, and
    only that user or root to change where the path leads: each directory on
    it, and each that holds a symlink on the way. The mode bits say so; ACLs
    are not read. A file `<socket name>.lock` stays beside the socket.
  - `--peer-uid <uid>`, once per user and at least once, names whose processes
    may connect. The helper asks the kernel for a connection's user and closes
    one it does not name before reading its request. The socket's mode admits
    the helper's own user and root, so those are the ones worth naming.
  - The token is required over the socket as over TCP. The user says who may
    speak to the helper; callers of one user share a uid, so the token says
    which of them is speaking.
  - A socket a dead helper left is replaced. One that answers is in use, and
    the helper exits with status 3, as for a port in use.

## CMS + jj commit signing

- **Certificate** — Ed25519 self-signed X.509 certificate generation.
- **Signature** — CMS (RFC 5652) `SignedData` creation and verification.
- **`leyline-sign` binary** — drop-in replacement for gpgsm. Accepts `--sign`/`--verify` on stdin/stdout, compatible with jj's signing interface.

## Usage with jj

```bash
jj config set --user signing.backend "gpg"
jj config set --user signing.backends.gpg.program "leyline-sign"
jj config set --user signing.sign-all true
```
