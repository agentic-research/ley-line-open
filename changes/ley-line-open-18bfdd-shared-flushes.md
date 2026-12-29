Section: Changed

- **Writes that land together share the checkout's flushes** (bead
  `ley-line-open-18bfdd`). Each file of a pass was flushed on its own, and on
  Linux its directory after it. A pass now flushes all its files at once and
  each directory once. A file's bytes still reach the disk before its rename,
  and the rename before the row that records it. `checkout::write_into`,
  `make_dir`, `link_into` and `remove_from` are no longer public.
