Section: Fixed

- **A registry that lists another sign-in scheme before `Bearer` is pulled
  from** (bead `ley-line-open-97b636`, cloister's ask 16). The registry client
  read `WWW-Authenticate` up to its first space, so `Basic realm="r", Bearer
  realm="…"` was refused as `Basic`, and only the field's first line was read.
  It now reads the field as RFC 9110 §11.6.1 writes it, quoted pairs included,
  and takes the one `Bearer` challenge wherever it stands. A field with two, a
  parameter written twice in one challenge, and text the grammar does not write
  are refused with the reason, where they were skipped or the first value won.
