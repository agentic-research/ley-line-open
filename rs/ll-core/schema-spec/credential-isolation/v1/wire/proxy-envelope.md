# Wire — proxy envelope

The `POST /vault/proxy/<service>/<upstream-path>` request and response
shape for `cloister/credential-isolation/v1`.

## Request

```
POST /vault/proxy/<service>/<upstream-path>[?<query>]
Host: <cloister-host>
Authorization: Signet <der-base64url-no-pad>
X-Signet-Sig: <ed25519-sig-base64url-no-pad>
X-Signet-Nonce: <base64url-no-pad of at least 16 bytes>
X-Signet-Ts: <unix-ms-decimal>
Content-Type: <inferred-from-skill>
[other client headers]

<request body bytes>
```

The four lease headers and their verification follow
`interlace-spec/0.1.0` §3.1–3.4. The `Signet` authorization scheme is
case-sensitive.

**`<service>`** is the logical service name declared in the
substrate's manifest (e.g. `openai`, `anthropic`, `github`). It does
NOT include slashes; the path component after `<service>/` is
forwarded to the upstream verbatim (URL-encoded segments preserved).

**`<upstream-path>`** is everything after the `<service>/` boundary,
including the leading slash if any. Example:

```
POST /vault/proxy/openai/v1/chat/completions
                  └─────┘ └─────────────────┘
                  service   upstream-path
```

Forwarded upstream as `POST https://api.openai.com/v1/chat/completions`
(upstream base URL from manifest).

The proxy preserves the incoming query in the upstream URL. The
`queryParam` injection strategy appends its credential pair after
percent-encoding the value. See [injection strategies](injection-strategies.md).

## Request canonicalization (for signing)

`X-Signet-Sig` signs the canonical bytes defined by Interlace 0.1.0 §3.2.
The URL field is the full incoming request URL as seen by the recipient,
including scheme, authority, path, and query. The proxy constructs its
upstream URL and injects credentials after verifying the signature.

## Response

The proxy streams the upstream response back **unchanged**:

```
<upstream-status-code> <upstream-status-message>
<all upstream response headers, except those reserved below>
Interlace-Receipt: <receipt>

<upstream response body, streamed unchanged>
```

**Reserved response headers** (set/overwritten by the proxy, not
copied from upstream):

- `Interlace-Receipt` — required, the audit receipt for this call. Its
  ten committed fields and their SHA-256 commitment are defined in
  `receipt-commitment.md`; the header's encoding and any signature over
  it are unspecified in v1.
- `Server` — set to `cloister/credential-isolation/v1`.

**All other upstream response headers MUST pass through unchanged**,
including `Content-Type`, `Content-Length`, `Transfer-Encoding`,
`Set-Cookie`, etc. The proxy is wire-transparent.

## Error responses

The proxy uses the status and body combinations defined in
[error responses](error-responses.md). Invalid leases return the Shape R
body with HTTP 401. Undeclared services, missing credentials, and
`allowedSubs` mismatches return that same body with HTTP 404.

## What MUST NOT appear in the response

- The credential value (in any form: raw, hashed, partial,
  URL-encoded, base64'd, in a header, in a body, in an error message).
- The credential's `allowedSubs` list (caller-visible enumeration of
  who else can use this credential is a separate enumeration oracle).
- The upstream base URL (caller already knows the service name; the
  upstream URL is the substrate's choice and changing it must not
  break callers).
- The KEK source URL (where the credential is encrypted; reveals
  substrate-internal infrastructure).

A conformant implementation that leaks any of the above in any wire
path (success, error, header, body, log emitted in-band) fails the
conformance suite.
