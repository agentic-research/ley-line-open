Section: Added

- **`leyline-sign-helper` reads its `/resolve` list per caller** (bead
  `ley-line-open-7226e3`, cloister's ask 21).
  `LEYLINE_SIGN_RESOLVE_ALLOW=<caller>=<prefix>[,<prefix>...][;...]` is the
  grammar `LEYLINE_SIGN_SIGN_ALLOW` has, so a caller resolves only keys whose
  URLs begin with a prefix its own entry gives. A list that names no caller
  still reads as every caller's, except that a `;` in it, or an entry that does
  not begin with a scheme, is now refused at startup. An entry that could name
  a signing key is refused in either form, now also when it covers a prefix of
  `LEYLINE_SIGN_SIGN_ALLOW`, and `--require-resolve-allow` refuses to start
  with an empty list. In the crate, `SignAllowList` is `CallerAllowList`, which
  both lists are, and `validate_resolve_allow` takes both.
