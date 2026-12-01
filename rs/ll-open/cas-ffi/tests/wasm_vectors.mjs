import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const vectors = JSON.parse(readFileSync(new URL(
  "../../../ll-core/schema-spec/sigma/v1/test-vectors/constructions.json",
  import.meta.url,
)));
const { instance: { exports: cas } } = await WebAssembly.instantiate(
  readFileSync(process.argv[2]),
);
const { memory, leyline_cas_alloc: alloc, leyline_cas_free: free } = cas;
assert.equal(typeof alloc, "function", "missing leyline_cas_alloc");
assert.equal(typeof free, "function", "missing leyline_cas_free");

function call(fn, inputs, expectedLength = 32) {
  const output = alloc(32);
  const buffers = [];
  try {
    for (const input of inputs) {
      const ptr = alloc(input.length);
      buffers.push([ptr, input.length]);
      new Uint8Array(memory.buffer, ptr, input.length).set(input);
    }
    new Uint8Array(memory.buffer, output, 32).fill(0xa5);
    assert.equal(fn(...buffers.flat(), output, 32), expectedLength);
    return Buffer.from(new Uint8Array(memory.buffer, output, 32)).toString("hex");
  } finally {
    for (const [ptr, length] of buffers) free(ptr, length);
    free(output, 32);
  }
}

function u64(value) {
  const bytes = Buffer.alloc(8);
  bytes.writeBigUInt64LE(BigInt(value));
  return bytes;
}

for (const vector of vectors.sigmaBytes) {
  const input = vector.inputHex === undefined
    ? Buffer.alloc(vector.len, Buffer.from(vector.repeatByte, "hex"))
    : Buffer.from(vector.inputHex, "hex");
  assert.equal(call(cas.leyline_hash_bytes, [input]), vector.address, vector.name);
}

const domains = { ByteStream: 1, ChunkSet: 2, RowSet: 3 };
for (const vector of vectors.partition) {
  const scheme = Buffer.from(vector.scheme);
  const params = Buffer.from(vector.paramsHex, "hex");
  const prefix = Buffer.alloc(5);
  prefix[0] = domains[vector.domain];
  prefix.writeUInt32LE(vector.canonVersion, 1);
  const spec = Buffer.concat([prefix, u64(scheme.length), scheme, u64(params.length), params]);
  const encodeEntries = (list) => Buffer.concat([
    u64(list.length),
    ...list.flatMap(({ addr, a, b }) => [Buffer.from(addr, "hex"), u64(a), u64(b)]),
  ]);
  const entries = encodeEntries(vector.entries);
  assert.equal(call(cas.leyline_partition_address, [spec, entries]), vector.address, vector.name);
  // Set domains (ChunkSet, RowSet) commit to the multiset of entries, so any
  // enumeration order folds to one address; ByteStream commits to its order.
  if (vector.entries.length > 1) {
    const reversed = call(cas.leyline_partition_address, [spec, encodeEntries([...vector.entries].reverse())]);
    if (vector.domain === "ByteStream") {
      assert.notEqual(reversed, vector.address, `${vector.name}: ByteStream order is committed`);
    } else {
      assert.equal(reversed, vector.address, `${vector.name}: set order is erased`);
    }
  }
  // A declared scheme length of 2^32 + n must be refused, not truncated to n
  // by a 32-bit usize: truncation would fold this spec to the vector's address.
  const wide = Buffer.concat([prefix, u64(2n ** 32n + BigInt(scheme.length)), scheme, u64(params.length), params]);
  assert.equal(call(cas.leyline_partition_address, [wide, entries], -1), "a5".repeat(32), `${vector.name}: wide scheme length`);
  assert.equal(call(cas.leyline_partition_address, [spec, entries.subarray(0, -1)], -1), "a5".repeat(32));
  assert.equal(call(cas.leyline_partition_address, [spec, u64(2n ** 32n)], -1), "a5".repeat(32));
  assert.equal(call(cas.leyline_partition_address, [Buffer.concat([spec, Buffer.of(0)]), entries], -1), "a5".repeat(32));
}
console.log(`CAS Wasm matched ${vectors.sigmaBytes.length} blob and ${vectors.partition.length} partition vectors`);
