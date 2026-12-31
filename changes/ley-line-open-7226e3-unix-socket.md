Section: Added

- **`leyline-sign-helper` listens on a unix socket and checks its peer's user**
  (bead `ley-line-open-7226e3`, cloister's ask 22). `--bind unix:<path>` binds
  a socket of mode 0600 and refuses a path that a user other than its own or
  root could lead elsewhere, by a directory or a symlink. `--peer-uid <uid>`,
  required with it, names whose processes may connect; the helper closes any
  other connection before it reads a request. The bearer token is still
  required. TCP on loopback is unchanged.
