Section: Fixed

- **Two programs writing one new file through a mount lose neither edit** (bead
  `ley-line-open-18bfdd`). When a second program opened a file that the first
  had created and not yet saved, its own save was answered as done and dropped.
  It is now merged with the first, or answered `ESTALE`, as two edits of any
  other file are. A handle on a new file that was removed before its first save
  could also overwrite the next file of that name, once that one was renamed.
- **Requests that overlap on one path of a mount no longer mix** (bead
  `ley-line-open-18bfdd`). The host's NFS mount runs requests side by side, and
  nothing kept two on the same path apart: a file removed while it was being
  saved could come back, and a listing could miss a file that landed while it
  was read. Each request now waits for earlier ones on the paths it touches.
- **A file renamed while it is open keeps what is written to it** (bead
  `ley-line-open-18bfdd`). Renamed from a source path to an ignored one, a file
  that was written and not yet closed arrived without those bytes, and the
  close reported success. Renamed the other way, it lost what was written after
  the rename. Both now reach the file under its new name.
- **A mount no longer saves over or forgets another change in three rare
  orders** (bead `ley-line-open-18bfdd`). A new file whose name another writer
  had landed first took that file as its own when it was renamed, and its next
  save replaced it. On the NFS mount, a write that arrived just after a
  `COMMIT` had landed could be marked as saved. Ignore rules read while a
  `.gitignore` was being replaced were kept until the next one landed.
- **A crash while an entry changes kind leaves less behind** (bead
  `ley-line-open-18bfdd`). A directory that becomes a file was removed from the
  source directory before the file was ready, so a crash or a full disk in
  between left a conflict. It now goes just before the file takes its place.
  Files removed with their directory are recorded as gone only once that
  directory's removal is on the disk.
