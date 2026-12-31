// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 cloister contributors
//
// Per-caller URL allow-lists: which URLs each caller may name to `/sign`
// (`LEYLINE_SIGN_SIGN_ALLOW`) and to `/resolve` (`LEYLINE_SIGN_RESOLVE_ALLOW`).
//
// Without one, a caller with a token could send
// `{url: "op://attacker-vault/their-key/field", ...}` and have its payload
// signed under the attacker's key (the 2026-05-13 adversarial cycle's
// Cross-cut A), or read every key another caller may read.
//
// The server consults the list after authentication and before
// `keystore::resolve_bytes`. An empty `/resolve` list denies every URL. An
// empty `/sign` list is refused at startup under `--require-sign-allow`, and
// otherwise allows every URL with a warning (for local dev only).
//
// # Grammar
//
// ```text
//   ALLOW_LIST    := CALLER_ENTRY (";" CALLER_ENTRY)*
//   CALLER_ENTRY  := CALLER_NAME "=" PREFIX_LIST
//   PREFIX_LIST   := PREFIX ("," PREFIX)*
//   CALLER_NAME   := <bearer-token caller name, or "*" for wildcard>
//   PREFIX        := <URL prefix; matches via String::starts_with>
// ```
//
// **`;` separates callers. `,` chains prefixes within one caller. The
// two are NOT interchangeable.**
//
// ## Worked examples
//
// Single caller, single prefix:
// ```text
//   LEYLINE_SIGN_SIGN_ALLOW="router=keychain://com.cloister/master-sk"
// ```
// `router` may sign over `keychain://com.cloister/master-sk` and any URL
// starting with that prefix. No other caller is permitted any URL.
//
// Single caller, multiple prefixes (commas):
// ```text
//   LEYLINE_SIGN_SIGN_ALLOW="router=keychain://com.cloister/master-sk,keychain://com.cloister/backup-sk"
// ```
// `router` may sign over either of the two prefixes.
//
// Multiple callers, each with their own prefix (semicolons):
// ```text
//   LEYLINE_SIGN_RESOLVE_ALLOW="vault=keychain://com.cloister/vault-kek-;notme=keyring://com.cloister/notme/kek"
// ```
// Neither caller can resolve the other's URL.
//
// Wildcard caller `*` (use sparingly — preferred only for local-dev
// where there's effectively one caller):
// ```text
//   LEYLINE_SIGN_SIGN_ALLOW="*=file:///tmp/dev-seed"
// ```
// Any authenticated caller may sign over `file:///tmp/dev-seed`.
//
// ## The `/resolve` list without callers
//
// `LEYLINE_SIGN_RESOLVE_ALLOW` was one comma-separated list of prefixes for
// every caller. A list whose first `=` has no caller name before it (there is
// no `=`, or a `:` comes first, as in a URL) still reads so, as the list of
// `*`. A `;` is refused in it: it separates callers, and none is named. So is
// an entry that does not begin with a scheme, `keychain://…`: it may name a
// caller whose name holds a `:`, and reading it here would give every caller
// what the list gives one.
//
// ## Common pitfalls
//
// **Wrong:** `LEYLINE_SIGN_SIGN_ALLOW="router=A,router=B"` — the parser
// treats this as caller=`router`, prefixes=[`A`, `router=B`]. The `,` is
// the *prefix* separator within one caller; you don't repeat the caller.
//
// **Right:** `LEYLINE_SIGN_SIGN_ALLOW="router=A,B"` (commas chain
// prefixes) or `LEYLINE_SIGN_SIGN_ALLOW="router=A;router=B"`
// (semicolons re-open the caller and merge — works but is misleading;
// use the comma form).
//
// **Wrong:** `LEYLINE_SIGN_SIGN_ALLOW="router=A B"` — spaces inside
// prefixes are not interpreted (they remain part of the prefix string).
//
// # Findings closed by this module
//
//   - trust-root-friend F2 (P0): /sign URL is not allow-listed
//   - isolation-friend F-iso-1 (P1): /sign doesn't consult resolve_allow
//   - trust-root-friend NEW-2 (P2, cloister-9bee1f): /resolve allow-list
//     entries that could match a signing-key URL are rejected at startup
//     (see `validate_resolve_allow` below)

use std::collections::HashMap;

/// A parsed per-caller URL prefix allow-list.
#[derive(Clone, Debug, Default)]
pub struct CallerAllowList {
    // `caller_name -> Vec<prefix>`. Wildcard caller `*` is stored under
    // its own key and consulted when no exact caller match exists.
    map: HashMap<String, Vec<String>>,
}

impl CallerAllowList {
    pub fn empty() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    /// True iff no caller has any allowed prefix. Used by the binary to
    /// decide whether `--require-sign-allow` or `--require-resolve-allow`
    /// should hard-fail at start.
    pub fn is_empty(&self) -> bool {
        self.map.values().all(|v| v.is_empty())
    }

    /// Count of distinct callers that have at least one prefix configured.
    pub fn caller_count(&self) -> usize {
        self.map.iter().filter(|(_, v)| !v.is_empty()).count()
    }

    /// Construct from `(caller, prefix)` pairs. Test helper.
    pub fn from_pairs<I, A, B>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (A, B)>,
        A: Into<String>,
        B: Into<String>,
    {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (caller, prefix) in pairs {
            map.entry(caller.into()).or_default().push(prefix.into());
        }
        Self { map }
    }

    /// Read `LEYLINE_SIGN_RESOLVE_ALLOW`: the grammar, or the form without
    /// callers that the module preamble describes.
    pub fn parse_resolve(input: &str) -> Result<Self, String> {
        const VARIABLE: &str = "LEYLINE_SIGN_RESOLVE_ALLOW";
        let names_a_caller = input
            .split_once('=')
            .is_some_and(|(caller, _)| !caller.contains(':'));
        if names_a_caller {
            return Self::parse(VARIABLE, input);
        }
        if input.contains(';') {
            return Err(format!(
                "{VARIABLE}: ';' separates callers and none is named (want caller=prefix[,prefix...])"
            ));
        }
        let prefixes: Vec<&str> = input
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if let Some(prefix) = prefixes.iter().find(|p| !begins_with_a_scheme(p)) {
            return Err(format!(
                "{VARIABLE}: {prefix:?} names no caller and does not begin with a scheme, as keychain:// \
                 (a caller this list names has no ':' in its name)"
            ));
        }
        Ok(Self::from_pairs(prefixes.into_iter().map(|p| ("*", p))))
    }

    /// Read `variable`'s value in the grammar of the module preamble. Empty
    /// or whitespace-only input returns an empty allow-list (caller
    /// decides whether to require non-empty).
    pub fn parse(variable: &str, input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(Self::empty());
        }
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for caller_entry in trimmed.split(';') {
            let entry = caller_entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (caller, prefix_list) = entry.split_once('=').ok_or_else(|| {
                format!("{variable}: entry missing '=' (want caller=prefix[,prefix...])")
            })?;
            let caller = caller.trim().to_owned();
            if caller.is_empty() {
                return Err(format!("{variable}: empty caller name"));
            }
            let mut prefixes = Vec::new();
            for prefix in prefix_list.split(',') {
                let p = prefix.trim();
                if p.is_empty() {
                    continue;
                }
                prefixes.push(p.to_owned());
            }
            if prefixes.is_empty() {
                return Err(format!("{variable}: caller has no prefixes"));
            }
            map.entry(caller).or_default().extend(prefixes);
        }
        Ok(Self { map })
    }

    /// Is `caller` permitted to name `url`?
    ///
    /// Match rule:
    ///   1. If `caller` has an exact entry, any of its prefixes match → true.
    ///   2. Else if `*` exists, any of its prefixes match → true.
    ///   3. Else false (deny-by-default).
    ///
    /// Empty allow-list = deny-all.
    pub fn is_allowed(&self, caller: &str, url: &str) -> bool {
        if let Some(prefixes) = self.map.get(caller) {
            if prefixes.iter().any(|p| url.starts_with(p.as_str())) {
                return true;
            }
        }
        if let Some(prefixes) = self.map.get("*") {
            if prefixes.iter().any(|p| url.starts_with(p.as_str())) {
                return true;
            }
        }
        false
    }
}

/// `prefix` begins `<scheme>://` (RFC 3986 §3.1).
fn begins_with_a_scheme(prefix: &str) -> bool {
    prefix.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    })
}

// ── /resolve allow-list startup validation (cloister-9bee1f) ─────────────
//
// `LEYLINE_SIGN_RESOLVE_ALLOW` entries are matched via String::starts_with
// (see `host::server::get_resolve`). An operator who sets a too-broad
// prefix — say `keychain://com.cloister/vault-kek-` — silently authorizes
// `/resolve` to emit the bytes of any item starting with that prefix.
// If a signing-key URL happens to share the prefix (`vault-kek-master-sk`
// is a plausible-but-wrong name), the helper exfils the signing key
// without ever consulting `SignAllowList`.
//
// The 2026-05-12 trust-root-friend cycle filed NEW-2 against this. The
// initial mitigation was supervisor-template doc warnings; this
// validator is the code-side enforcement (deferred follow-up).
//
// Match rule: a prefix is rejected if any of `DANGEROUS_SUBSTRINGS`
// appears in it (case-insensitive ASCII). The list deliberately errs
// toward false-positive rejection — an operator who legitimately needs
// a prefix like `keychain://com.cloister/rocketmaster` can rename the
// keystore item; the cost of a too-permissive false-negative is
// signing-key exfil.
//
// A name says only what an operator called a key. The `/sign` list says which
// keys are signed with, so a prefix that covers one of its entries is rejected
// too, whatever the names are.

/// Substrings that signal "this prefix could match a signing-key URL".
/// Matched case-insensitively against each `LEYLINE_SIGN_RESOLVE_ALLOW`
/// entry. Order is preserved so error messages cite the first hit
/// deterministically.
const DANGEROUS_SUBSTRINGS: &[&str] = &[
    "master-sk",
    "master_sk",
    "signing-key",
    "signing_key",
    "-sk",
    "_sk",
    "signing",
    "master",
];

/// One offending prefix and why it is refused. Returned in a `Vec` so the
/// helper can log every problem at once rather than making the operator fix
/// one, restart, fix the next, restart, etc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveAllowViolation {
    /// It contains `matched`, one of `DANGEROUS_SUBSTRINGS`.
    Named {
        prefix: String,
        matched: &'static str,
    },
    /// It covers `sign`, a prefix of `LEYLINE_SIGN_SIGN_ALLOW`.
    Signs { prefix: String, sign: String },
}

impl ResolveAllowViolation {
    /// The refused prefix.
    pub fn prefix(&self) -> &str {
        match self {
            Self::Named { prefix, .. } | Self::Signs { prefix, .. } => prefix,
        }
    }
}

impl std::fmt::Display for ResolveAllowViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LEYLINE_SIGN_RESOLVE_ALLOW entry {:?} ", self.prefix())?;
        match self {
            Self::Named { matched, .. } => {
                write!(f, "contains signing-key substring {matched:?}")?;
            }
            Self::Signs { sign, .. } => {
                write!(
                    f,
                    "covers {sign:?}, a key LEYLINE_SIGN_SIGN_ALLOW signs with"
                )?;
            }
        }
        f.write_str(
            " — /resolve must not be authorized to emit signing-key bytes (cloister-9bee1f). \
             Rename the keystore item OR scope the prefix more narrowly.",
        )
    }
}

/// Validate every caller's `LEYLINE_SIGN_RESOLVE_ALLOW` prefixes against the
/// signing-key substring blocklist and against `sign`, the `/sign` list.
/// Returns Ok if every prefix is safe, or a non-empty `Vec` of violations, in
/// prefix order, otherwise.
///
/// An empty list is Ok (deny-all is already safe).
pub fn validate_resolve_allow(
    resolve: &CallerAllowList,
    sign: &CallerAllowList,
) -> Result<(), Vec<ResolveAllowViolation>> {
    let sorted = |list: &CallerAllowList| {
        let mut entries: Vec<String> = list.map.values().flatten().cloned().collect();
        entries.sort();
        entries
    };
    let signed = sorted(sign);
    let mut violations = Vec::new();
    // One violation per entry; the first hit wins.
    for prefix in sorted(resolve) {
        let lower = prefix.to_ascii_lowercase();
        if let Some(matched) = DANGEROUS_SUBSTRINGS.iter().find(|n| lower.contains(**n)) {
            violations.push(ResolveAllowViolation::Named { prefix, matched });
        } else if let Some(sign) = signed.iter().find(|s| s.starts_with(&prefix)) {
            let sign = sign.clone();
            violations.push(ResolveAllowViolation::Signs { prefix, sign });
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<CallerAllowList, String> {
        CallerAllowList::parse("LEYLINE_SIGN_SIGN_ALLOW", input)
    }

    #[test]
    fn empty_denies_everything() {
        let a = CallerAllowList::empty();
        assert!(!a.is_allowed("router", "keychain://anything"));
        assert!(!a.is_allowed("*", "keychain://anything"));
        assert!(a.is_empty());
    }

    #[test]
    fn exact_caller_match() {
        let a = CallerAllowList::from_pairs([("router", "keychain://com.cloister/master-sk")]);
        assert!(a.is_allowed("router", "keychain://com.cloister/master-sk"));
        assert!(!a.is_allowed("notme", "keychain://com.cloister/master-sk"));
        assert!(!a.is_allowed("router", "keychain://other"));
    }

    #[test]
    fn wildcard_caller() {
        let a = CallerAllowList::from_pairs([("*", "file:///etc/seed")]);
        assert!(a.is_allowed("anybody", "file:///etc/seed"));
        assert!(a.is_allowed("nobody", "file:///etc/seed"));
        assert!(!a.is_allowed("anybody", "keychain://x"));
    }

    #[test]
    fn caller_specific_overrides_not_wildcard_fallthrough() {
        // router has its own prefix; * has a different prefix. router
        // should still benefit from * when router's list doesn't match.
        let a = CallerAllowList::from_pairs([
            ("router", "keychain://com.cloister/master-sk"),
            ("*", "file:///allowed/for/all"),
        ]);
        assert!(a.is_allowed("router", "keychain://com.cloister/master-sk"));
        assert!(a.is_allowed("router", "file:///allowed/for/all"));
        assert!(a.is_allowed("other-caller", "file:///allowed/for/all"));
        assert!(!a.is_allowed("router", "keychain://other"));
    }

    #[test]
    fn parse_single_pair() {
        let a = parse("router=keychain://master-sk").unwrap();
        assert_eq!(a.caller_count(), 1);
        assert!(a.is_allowed("router", "keychain://master-sk"));
    }

    #[test]
    fn parse_multiple_callers() {
        let a = parse("router=keychain://master-sk;notme=keyring://notme/cloister").unwrap();
        assert_eq!(a.caller_count(), 2);
        assert!(a.is_allowed("router", "keychain://master-sk"));
        assert!(a.is_allowed("notme", "keyring://notme/cloister"));
        assert!(!a.is_allowed("router", "keyring://notme/cloister"));
    }

    #[test]
    fn parse_multiple_prefixes_per_caller() {
        let a = parse("router=keychain://a,keychain://b").unwrap();
        assert!(a.is_allowed("router", "keychain://a-something"));
        assert!(a.is_allowed("router", "keychain://b-other"));
        assert!(!a.is_allowed("router", "keychain://c"));
    }

    #[test]
    fn parse_wildcard() {
        let a = parse("*=file:///seed").unwrap();
        assert!(a.is_allowed("any", "file:///seed-1"));
    }

    #[test]
    fn parse_empty_input_is_empty_allowlist() {
        assert!(parse("").unwrap().is_empty());
        assert!(parse("   ").unwrap().is_empty());
    }

    #[test]
    fn parse_rejects_malformed() {
        assert!(parse("noequals").is_err());
        assert!(parse("=novalue").is_err());
        assert!(parse("nokey=").is_err());
        assert!(parse("router=a;noequals").is_err());
    }

    #[test]
    fn parse_skips_empty_segments() {
        // Operator might leave a trailing semicolon. Tolerate it.
        let a = parse("router=a;;").unwrap();
        assert!(a.is_allowed("router", "a-prefix"));
    }

    #[test]
    fn a_refusal_names_the_variable() {
        for input in ["noequals", "=novalue", "nokey="] {
            let e = CallerAllowList::parse("THE_VARIABLE", input).unwrap_err();
            assert!(e.starts_with("THE_VARIABLE: "), "{e}");
        }
    }

    // ── LEYLINE_SIGN_RESOLVE_ALLOW ───────────────────────────────────────

    /// (value, caller, URL, allowed)
    const RESOLVE_VECTORS: &[(&str, &str, &str, bool)] = &[
        (
            "vault=keychain://v;notme=keyring://n",
            "vault",
            "keychain://v-1",
            true,
        ),
        (
            "vault=keychain://v;notme=keyring://n",
            "notme",
            "keyring://n",
            true,
        ),
        (
            "vault=keychain://v;notme=keyring://n",
            "vault",
            "keyring://n",
            false,
        ),
        (
            "vault=keychain://v;notme=keyring://n",
            "notme",
            "keychain://v-1",
            false,
        ),
        (
            "vault=keychain://v;notme=keyring://n",
            "other",
            "keychain://v-1",
            false,
        ),
        ("vault=keychain://v,file:///k", "vault", "file:///k", true),
        ("vault=keychain://v;*=file:///k", "other", "file:///k", true),
        (" vault = keychain://v ", "vault", "keychain://v", true),
        // Without a caller, every caller's.
        ("keychain://v", "vault", "keychain://v-1", true),
        ("keychain://v, file:///k", "anonymous", "file:///k", true),
        ("keychain://v", "vault", "keyring://n", false),
        (
            "keychain://v?a=b,file:///k",
            "vault",
            "keychain://v?a=b",
            true,
        ),
        ("keychain://v?a=b,file:///k", "vault", "file:///k", true),
        ("keychain://v?a=b", "keychain://v?a", "b", false),
        ("", "vault", "keychain://v", false),
        (" , ", "vault", "keychain://v", false),
    ];

    #[test]
    fn a_caller_resolves_its_own_prefixes_and_no_others() {
        for (value, caller, url, allowed) in RESOLVE_VECTORS {
            let a = CallerAllowList::parse_resolve(value).unwrap();
            assert_eq!(
                a.is_allowed(caller, url),
                *allowed,
                "{value:?} {caller} {url}"
            );
        }
    }

    #[test]
    fn a_resolve_list_without_a_caller_refuses_a_caller_separator() {
        for value in [
            "keychain://a;keychain://b",
            "keychain://a;vault=keychain://b",
            ";",
        ] {
            let e = CallerAllowList::parse_resolve(value).unwrap_err();
            assert!(e.starts_with("LEYLINE_SIGN_RESOLVE_ALLOW: "), "{e}");
        }
        let e = CallerAllowList::parse_resolve("vault=keychain://a;keychain://b").unwrap_err();
        assert!(e.starts_with("LEYLINE_SIGN_RESOLVE_ALLOW: "), "{e}");
    }

    #[test]
    fn a_resolve_entry_that_names_a_signing_key_is_refused_in_either_form() {
        for value in [
            "keychain://com.cloister/kek,keychain://com.cloister/master-sk",
            "vault=keychain://com.cloister/kek;notme=keychain://com.cloister/master-sk",
        ] {
            let a = CallerAllowList::parse_resolve(value).unwrap();
            let e = resolve_only(&a).unwrap_err();
            assert_eq!(e.len(), 1, "{value}");
            assert_eq!(e[0].prefix(), "keychain://com.cloister/master-sk");
        }
    }

    /// Every caller would get what the entry gives one.
    #[test]
    fn a_caller_whose_name_holds_a_colon_is_not_read_as_no_caller() {
        for input in [
            "team:vault=keychain://v1,keychain://v2",
            "keychain://v1,team:vault=keychain://v2",
            "keychain:v1",
            "://v1",
            "v1",
        ] {
            let e = CallerAllowList::parse_resolve(input).unwrap_err();
            assert!(e.contains("names no caller"), "{input}: {e}");
        }
        let list = CallerAllowList::parse_resolve("op+x-1.0://a=b, file:///k").unwrap();
        assert!(list.is_allowed("notme", "op+x-1.0://a=b"));
        assert!(list.is_allowed("notme", "file:///k"));
    }

    /// Whatever the keys are called, one that is signed with is not resolved.
    #[test]
    fn a_resolve_entry_that_covers_a_sign_entry_is_refused() {
        let sign = CallerAllowList::from_pairs([
            ("router", "keychain://com.cloister/root"),
            ("nobody", "none:"),
        ]);
        for prefix in ["keychain://com.cloister/root", "keychain://", "key"] {
            let e = validate_resolve_allow(&v(&["file:///k", prefix]), &sign).unwrap_err();
            let signs = ResolveAllowViolation::Signs {
                prefix: prefix.to_owned(),
                sign: "keychain://com.cloister/root".to_owned(),
            };
            assert_eq!(e, [signs]);
            let said = e[0].to_string();
            assert!(
                said.contains("LEYLINE_SIGN_SIGN_ALLOW signs with"),
                "{said}"
            );
            assert!(said.contains(&format!("{prefix:?}")), "{said}");
        }
        let beside = v(&["keychain://com.cloister/vault-kek-", "file:///k"]);
        assert_eq!(validate_resolve_allow(&beside, &sign), Ok(()));
    }

    // ── validate_resolve_allow (cloister-9bee1f) ─────────────────────────

    fn resolve_only(resolve: &CallerAllowList) -> Result<(), Vec<ResolveAllowViolation>> {
        validate_resolve_allow(resolve, &CallerAllowList::empty())
    }

    fn named(violation: &ResolveAllowViolation) -> &'static str {
        match violation {
            ResolveAllowViolation::Named { matched, .. } => matched,
            ResolveAllowViolation::Signs { .. } => panic!("{violation}"),
        }
    }

    fn v(prefixes: &[&str]) -> CallerAllowList {
        CallerAllowList::from_pairs(prefixes.iter().map(|p| ("vault", *p)))
    }

    #[test]
    fn resolve_allow_empty_input_is_safe() {
        assert!(resolve_only(&v(&[])).is_ok());
    }

    #[test]
    fn resolve_allow_safe_vault_kek_prefix_passes() {
        // The textbook deploy: vault-KEK family with no signing-key tokens.
        assert!(
            resolve_only(&v(&[
                "keychain://com.cloister/vault-kek-",
                "file:///etc/cloister/vault-kek",
            ]))
            .is_ok()
        );
    }

    #[test]
    fn resolve_allow_rejects_master_sk_compound() {
        let err = resolve_only(&v(&["keychain://com.cloister/vault-kek-master-sk"])).unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(named(&err[0]), "master-sk");
    }

    #[test]
    fn resolve_allow_rejects_bare_master() {
        let err = resolve_only(&v(&["keychain://com.cloister/master-"])).unwrap_err();
        assert_eq!(named(&err[0]), "master");
    }

    #[test]
    fn resolve_allow_rejects_signing_token() {
        let err = resolve_only(&v(&["keychain://com.cloister/signing-"])).unwrap_err();
        // "signing-key" doesn't match the bare "signing-" but "signing" does.
        assert_eq!(named(&err[0]), "signing");
    }

    #[test]
    fn resolve_allow_rejects_dash_sk_suffix() {
        let err = resolve_only(&v(&["keychain://com.cloister/router-sk"])).unwrap_err();
        assert_eq!(named(&err[0]), "-sk");
    }

    #[test]
    fn resolve_allow_rejects_underscore_sk_suffix() {
        let err = resolve_only(&v(&["keychain://com.cloister/router_sk"])).unwrap_err();
        assert_eq!(named(&err[0]), "_sk");
    }

    #[test]
    fn resolve_allow_is_case_insensitive() {
        let err = resolve_only(&v(&["KEYCHAIN://COM.CLOISTER/MASTER-SK"])).unwrap_err();
        assert_eq!(named(&err[0]), "master-sk");
    }

    #[test]
    fn resolve_allow_collects_all_violations_not_just_first() {
        // Operator gets one clean error report, not one-fix-restart-repeat.
        let err = resolve_only(&v(&[
            "keychain://com.cloister/vault-kek-",         // safe
            "keychain://com.cloister/master-sk",          // rejected
            "keychain://com.cloister/backup-signing-key", // rejected
            "keychain://com.cloister/ok-bundle-kek",      // safe
        ]))
        .unwrap_err();
        assert_eq!(err.len(), 2);
        assert!(err.iter().any(|v| v.prefix().contains("master-sk")));
        assert!(err.iter().any(|v| v.prefix().contains("signing-key")));
    }

    #[test]
    fn resolve_allow_violation_display_names_the_substring_and_the_prefix() {
        let err = resolve_only(&v(&["keychain://com.cloister/vault-kek-master-sk"])).unwrap_err();
        let s = format!("{}", err[0]);
        assert!(s.contains("master-sk"));
        assert!(s.contains("vault-kek-master-sk"));
        assert!(s.contains("cloister-9bee1f"));
    }

    #[test]
    fn resolve_allow_first_substring_wins_per_entry() {
        // "master-sk" is listed before "-sk" in DANGEROUS_SUBSTRINGS, so
        // an entry containing both reports "master-sk" — a more specific
        // diagnosis is more useful to the operator than the generic
        // "-sk" alone.
        let err = resolve_only(&v(&["keychain://com.cloister/master-sk-mirror"])).unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(named(&err[0]), "master-sk");
    }
}
