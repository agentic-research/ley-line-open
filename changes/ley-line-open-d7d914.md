Section: Added

- **Project CLI argument, placeholder, and operation tag annotations into
  tooldefs** (bead `ley-line-open-d7d914`, #599). Align optional TypeScript
  properties with Zod validators and name unsupported legal Cap'n Proto
  union constructs in diagnostics. `OpInfo` gains `tags @4`, so the
  published `execution.tools.json` bytes change (`OpInfo.tags` is required
  in its JSON Schema); a consumer that pins that file by digest, such as
  Cloister's `llo-execution-contract.lock.json`, moves its digest.
