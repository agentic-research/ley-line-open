Section: Added

- **`leyline-sign-helper` reads its `/resolve` list per caller** (bead
  `ley-line-open-7226e3`, cloister's ask 21).
  `LEYLINE_SIGN_RESOLVE_ALLOW=<caller>=<prefix>[,<prefix>...][;...]` is the
  grammar `LEYLINE_SIGN_SIGN_ALLOW` has, so a caller resolves the keys its own
  entry names and none of another's. A list that names no caller still reads as
  every caller's, except that a `;` in it is now refused at startup. An entry
  that could name a signing key is refused in either form, and
  `--require-resolve-allow` refuses to start with an empty list. In the crate,
  `SignAllowList` is `CallerAllowList`, which both lists are.
