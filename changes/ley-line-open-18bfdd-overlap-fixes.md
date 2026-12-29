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
