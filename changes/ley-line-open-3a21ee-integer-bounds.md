Section: Changed

- **schema-bridge bounds each integer by its width** (bead
  `ley-line-open-3a21ee`, cloister's ask 18). A `UInt16` was any non-negative
  integer in the zod and JSON Schema outputs, so a port of 70000 passed; every
  8-, 16- and 32-bit field now has both its bounds in both. A 64-bit field in
  the JSON Schema and tool definitions is a number in its exact range or a
  decimal string: the daemon has written the string since v0.3.0, and the
  schema refused it. zod holds a 64-bit field to what a JavaScript number holds
  exactly and does not read the string. **Before upgrading:** regenerating
  changes every schema with an integer field.
