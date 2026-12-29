Section: Changed

- **A host FUSE mount answers other requests while one waits for the disk** (bead
  `ley-line-open-18bfdd`, ADR-0050 W4). The mount read its next request after
  it had answered the last, so programs saving at once waited in line and their
  writes never landed together. A save, rename, removal or creation is now
  answered from one of 16 threads. Requests on the same path still take effect
  in the order they came. On Linux, 32 writers that each create 8 files finish
  in 0.14 s instead of 0.37 s, and in 0.67 s instead of 4.7 s where a flush
  takes 5 ms; a lone writer takes about as long as before. Nothing outside the
  daemon changes. A guest's share still answers one request at a time. In the
  library crates, `HostFuse::new` returns a `Result`.
