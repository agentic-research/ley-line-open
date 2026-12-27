Section: Changed

- **A write costs what it changes, not what the repository holds** (bead
  `ley-line-open-18bfdd`, ADR-0050 W1). One write read every file's stat pair
  and hash, all of `_tree` three times, every `_checkout_index` row and every
  reference, and a delete also searched the whole projection for emptied
  directories. Each now reads the rows of the paths it touches. In a
  20,000-file store on Linux a create went from 75 ms to 6 ms with its
  checkout, and a delete from 119 ms to 4 ms; `tests/write_cost.rs` fails
  if a write's cost follows the store again. No table, address, reply or wire
  format changes. `storeRoot` is the same fold; the addresses of unchanged
  directories are kept in memory on the writer's connection and are never in
  the database file. A proposal whose new bytes cannot be parsed now also
  removes the directory rows the file was alone in, as a fresh parse would.
