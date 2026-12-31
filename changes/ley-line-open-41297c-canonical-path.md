Section: Breaking

- **A confinement/v1 path with a `.` or empty component is refused** (bead
  `ley-line-open-41297c`, cloister's ask 4). `confinement.schema.json` and
  LLO's parser refused `..` alone and admitted `/a/./b`, `/a/.` and `/a//b` in
  `fs.allow` and `unixSocket.allow`, though §2 has always said a non-canonical
  prefix is rejected. Both now refuse them, and the parser refuses a newline as
  the schema already did. Every path in canonical form digests as before. One
  trailing `/` stays admitted: the pinned canonical manifest carries
  `/var/lib/bundle-X/`. `test-vectors/manifest-path.json` pins the forms and
  thirteen refusals. **Before upgrading:** a document that carries such a path
  must be written and signed again.
