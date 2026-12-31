#!/usr/bin/env bash
# usage: zod_typecheck.sh <capnpc-schema-bridge-zod>
#
# Emit zod (validators plus TypeScript interfaces) from real .capnp through
# the plugin, then type-check the output with `tsc --strict` against the zod
# and TypeScript versions pinned in tools/zod-typecheck/package-lock.json.
# A generated file whose interface disagrees with its validator, as
# `$Traits.optional` did before #599 (TS2322), fails here
# (bead ley-line-open-d7d914).
#
# The packages install into a temp dir, never into the tree. A negative
# control proves the check is real: a file whose declared type disagrees
# with its validator must fail tsc.
set -euo pipefail

plugin=${1:?usage: $0 <capnpc-schema-bridge-zod>}
repo=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)
plugin=$(CDPATH='' cd -- "$(dirname "$plugin")" && pwd)/$(basename "$plugin")
spec="$repo/rs/ll-core/schema-spec"

command -v npm >/dev/null || { echo "zod_typecheck: npm is required" >&2; exit 1; }

work=$(mktemp -d "${TMPDIR:-/tmp}/leyline-zod-typecheck.XXXXXX")
trap 'rm -rf "$work"' EXIT
cp "$repo/tools/zod-typecheck/package.json" "$repo/tools/zod-typecheck/package-lock.json" \
  "$repo/tools/zod-typecheck/tsconfig.json" "$work/"
(cd "$work" && npm ci --ignore-scripts --no-audit --no-fund --silent)

mkdir -p "$work/out"
# Each schema compiles from a root that holds its imports, so the plugin
# writes beneath out/; the set covers $Traits.optional, $Traits.default,
# native defaults, lists, enums, unions and the CLI traits.
(cd "$repo/rs/ll-open/schema-bridge/tests/fixtures" &&
  capnp compile -I "$spec" -o"$plugin:$work/out" cli-traits.capnp &&
  capnp compile -o"$plugin:$work/out" integers.capnp)
(cd "$spec" && capnp compile -I "$spec" -o"$plugin:$work/out" execution/v1/execution.capnp)
generated=$(find "$work/out" -name '*.ts' | wc -l | tr -d ' ')
test "$generated" -ge 3 || { echo "zod_typecheck: expected 3 generated files, found $generated" >&2; exit 1; }

(cd "$work" && npx --no-install tsc -p tsconfig.json)
echo "zod_typecheck: $generated generated files pass tsc --strict"

# The integers' bounds, run: the vectors tests/integer_bounds.rs holds the JSON
# Schema output to, and what zod does with a 64-bit field.
cp "$repo/rs/ll-open/schema-bridge/tests/fixtures/integer-bounds.json" "$work/"
(cd "$work" && npx --no-install tsc --target es2022 --module esnext --moduleResolution bundler \
  --skipLibCheck --outDir js out/integers.zod.ts)
echo '{ "type": "module" }' > "$work/js/package.json"
cat > "$work/js/bounds.mjs" <<'EOF'
import { readFileSync } from "node:fs";
import { IntegersSchema } from "./integers.zod.js";
const { fields } = JSON.parse(readFileSync("integer-bounds.json", "utf8"));
const safe = Number.MAX_SAFE_INTEGER;
const cases = [
  ["i64", -safe, true], ["i64", safe, true], ["i64", -safe - 1, false], ["i64", safe + 1, false],
  ["u64", 0, true], ["u64", safe, true], ["u64", -1, false], ["u64", safe + 1, false],
  ["each", [65535], true], ["each", [65536], false],
];
for (const [field, { min, max }] of Object.entries(fields)) {
  cases.push([field, min, true], [field, max, true], [field, min - 1, false], [field, max + 1, false]);
}
for (const [field, value, admitted] of cases) {
  if (IntegersSchema.safeParse({ [field]: value }).success !== admitted) {
    throw new Error(`${field} = ${value}: expected ${admitted ? "admitted" : "refused"}`);
  }
}
console.log(`zod_typecheck: ${cases.length} integer bounds hold`);
EOF
(cd "$work" && node js/bounds.mjs)

# Negative control: an interface that says required where the validator says
# optional is the pre-#599 shape, and tsc must refuse it.
cat > "$work/out/control.ts" <<'EOF'
import { z } from "zod";
export const PlanSchema: z.ZodType<Plan> = z.lazy(() =>
  z.object({ config: z.string().optional() }).strict());
export interface Plan {
  config: string;
}
EOF
if (cd "$work" && npx --no-install tsc -p tsconfig.json >/dev/null 2>&1); then
  echo "zod_typecheck: the negative control type-checked; the check is not real" >&2
  exit 1
fi
echo "zod_typecheck: the negative control fails tsc, as it must"
