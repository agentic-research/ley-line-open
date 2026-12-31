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

### Request body bound

A proxy reads a call's body before it checks the lease, because the lease
signs the body's bytes. So a proxy MUST bound the body it reads: 4 MiB
(4,194,304 bytes), unless the deployment sets another bound. The bound is
the proxy's, the same for every service: one that varied by service would
tell a caller with no lease which services are declared.

A `Content-Length` over the bound is refused before a byte of the body is
read. A body with no length is refused once more bytes than the bound have
arrived, and no more of it is read. Either gets the 413 in
[error responses](error-responses.md).

## The upstream request

**One request, no redirect.** A proxy makes one request for a call, to the
stored upstream, and MUST NOT follow a redirect. A followed redirect sends
the request, credential and body included, to an address the upstream chose.
A 3xx returns to the caller as the upstream wrote it, `Location` included.

**The caller's hop ends at the proxy.** Under every strategy, `passthrough`
included, the upstream receives none of these from the caller's request:

- the lease: `Authorization`, and every `X-Signet-*` and `X-Interlace-*`. A
  lease is a bearer of the caller's identity to the proxy, and an upstream
  that received one could present it;
- `Proxy-Authorization`, and the fields of the caller's connection
  (`Connection`, each field it names, `Transfer-Encoding` and the others of
  RFC 9110 §7.6.1);
- `Host` and `Content-Length`. The upstream's URL gives the first, and the body
  as sent, which `bodyField` rewrites, the second;
- what the proxy's own platform adds about the caller's connection, such as
  `X-Forwarded-For`. The names are the platform's, so no vector lists them.

**The caller's own credentials go only with `passthrough`.** Those are
`Cookie`, `DPoP` and `X-Harness-Authorization`, which carries the
`Authorization` a caller means for the upstream while the lease holds that
name. Under `passthrough` the first two pass as sent and the third is sent as
`Authorization`. Under every other strategy the upstream sees the credential
the proxy holds, and none of these.

Every other field passes as sent. A header the proxy injects replaces the
caller's of the same name, however the caller spelled its case.

**Cookies follow the credential.** When the proxy injects the credential it
holds, a cookie the upstream sets is a session for that credential, and a
caller holding it could act as the credential with no proxy in between. So
under every strategy but `passthrough`, a proxy returns no `Set-Cookie` or
`Set-Cookie2` from the upstream, as it forwards no `Cookie` to it: each request
authenticates with the stored credential, and the proxy keeps no session.
Under `passthrough` the credential is the caller's own, and all three pass as
sent.

**A caller that goes away stops it.** When the caller goes away, the proxy
stops its request to the upstream, whether it still waits for the answer or
is relaying the answer's body. [Receipt commitment](receipt-commitment.md)
says what such a call records.

## Response

The proxy streams the upstream response back **unchanged**:

```
<upstream-status-code> <upstream-status-message>
<all upstream response headers, except those named below>
Credential-Isolation-Receipt: <receipt>

<upstream response body, streamed unchanged>
```

**Reserved response headers** (set or withheld by the proxy, never copied
from the upstream):

- `Credential-Isolation-Receipt` — required, the receipt of this call: the
  base64url, without padding, of the canonical bytes `receipt-commitment.md`
  defines. A reader decodes the ten fields from it, and their SHA-256 is the
  commitment the proxy recorded. It is unsigned: it says what the proxy
  recorded, on the word of the connection it came over. It commits to no body,
  so it is complete before a streamed body starts.
- `Interlace-Receipt` — never sent. That name is Interlace's signed receipt,
  whose commitment holds the hash of the response body, which a proxy that
  streams does not have when it sends the headers. An upstream's own is
  withheld, so no caller takes it for the proxy's.
- `Server` — set to `cloister/credential-isolation/v1`.

**All other upstream response headers MUST pass through unchanged**,
including `Content-Type`, `Content-Length`, `Location` and
`WWW-Authenticate`, but for the cookies above and the fields of the
upstream's own connection (`Connection`, each field it names,
`Transfer-Encoding` and the others of RFC 9110 §7.6.1), which end at the
proxy.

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

This list holds for what the proxy itself writes: its error bodies, the
receipt, the headers it sets, and logs emitted in-band. The upstream's own
headers and body pass unchanged, even where they name the upstream's URL, as
a `Location`, a `Link` or an API object that carries its own address does.
A conformant implementation that writes any of the above fails the
conformance suite.
