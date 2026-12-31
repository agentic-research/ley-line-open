"""Proxy envelope canonical request bytes.

Per wire/proxy-envelope.md §"Request canonicalization":

    canonical = METHOD + "\n" + URL + "\n" + TS_MS + "\n" + NONCE_B64URL + "\n" + BODY

Interlace 0.1.0 §3.2 defines this format. The URL is the full incoming
request URL, including its scheme, authority, path and query. The proxy
constructs the upstream URL after signature verification.

Stdlib-only on purpose. Anyone auditing a digest can read every byte that
contributes to it.
"""

from __future__ import annotations

import base64
import hashlib
import urllib.parse


def canonical_request_bytes(
    method: str,
    url: str,
    ts_ms: int,
    nonce_b64url_no_pad: str,
    body: str | bytes,
) -> bytes:
    """Build the bytes that get Ed25519-signed for a proxy request.

    Separator is exactly one LF (0x0A) between the four header fields.
    NO CRLF. NO trailing newline before body. The body MAY contain LF
    since it is the final field.

    `body` accepts bytes (passed through verbatim) or str (UTF-8 encoded).
    GET-style proxy calls pass body="" — the trailing LF before the empty
    body is REQUIRED (the empty string is a field, not a missing field).
    """
    parsed = urllib.parse.urlsplit(url)
    if not parsed.scheme or not parsed.netloc:
        raise ValueError(
            f"Interlace 0.1.0 §3.2 signs the full request URL; {url!r} has no scheme or authority"
        )
    body_bytes = body.encode("utf-8") if isinstance(body, str) else body
    prefix = f"{method}\n{url}\n{ts_ms}\n{nonce_b64url_no_pad}\n".encode("utf-8")
    return prefix + body_bytes


def canonical_request_sha256_hex(
    method: str,
    url: str,
    ts_ms: int,
    nonce_b64url_no_pad: str,
    body: str | bytes,
) -> str:
    """Lowercase hex sha256 of the canonical request bytes."""
    return hashlib.sha256(
        canonical_request_bytes(method, url, ts_ms, nonce_b64url_no_pad, body)
    ).hexdigest()


# ── base64url no-padding (RFC 4648 §5) ──────────────────────────────────


def b64url_encode(raw: bytes) -> str:
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode("ascii")


def b64url_decode(s: str) -> bytes:
    pad = (-len(s)) % 4
    return base64.urlsafe_b64decode(s + ("=" * pad))


# ── reserved response headers (wire/proxy-envelope.md §"Response") ──────

RECEIPT_HEADER = "Credential-Isolation-Receipt"

RESERVED_RESPONSE_HEADERS: frozenset[str] = frozenset({
    RECEIPT_HEADER.lower(),  # set by the proxy
    "interlace-receipt",     # never sent; Interlace's signed receipt
    "server",                # set to "cloister/credential-isolation/v1"
})
"""Headers the proxy never copies from the upstream (case-insensitive)."""
