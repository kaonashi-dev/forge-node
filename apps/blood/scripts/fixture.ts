// Converts the Rune client's recorded snapshot into the daemon's wire form, which is what this
// client decodes: ids become 16 raw bytes, everything else keeps its shape.
//
//   bun scripts/fixture.ts [snapshot.json] [out.msgpack]

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

const UUID = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

function head(tag: number, length: number): Buffer {
  const out = Buffer.alloc(5);
  out[0] = tag;
  out.writeUInt32BE(length, 1);
  return out;
}

function encode(value: Json): Buffer {
  if (value === null) return Buffer.from([0xc0]);
  if (typeof value === "boolean") return Buffer.from([value ? 0xc3 : 0xc2]);
  if (typeof value === "number") {
    const out = Buffer.alloc(9);
    if (Number.isInteger(value)) {
      out[0] = 0xd3;
      out.writeBigInt64BE(BigInt(value), 1);
    } else {
      out[0] = 0xcb;
      out.writeDoubleBE(value, 1);
    }
    return out;
  }
  if (typeof value === "string") {
    if (UUID.test(value)) {
      return Buffer.concat([Buffer.from([0xc4, 16]), Buffer.from(value.replaceAll("-", ""), "hex")]);
    }
    const text = Buffer.from(value);
    return Buffer.concat([head(0xdb, text.length), text]);
  }
  if (Array.isArray(value)) return Buffer.concat([head(0xdd, value.length), ...value.map(encode)]);
  const entries = Object.entries(value);
  return Buffer.concat([head(0xdf, entries.length), ...entries.flatMap(([key, item]) => [encode(key), encode(item)])]);
}

const root = new URL("..", import.meta.url).pathname;
const source = process.argv[2] ?? `${root}../ui/fixtures/snapshot.json`;
const target = process.argv[3] ?? `${root}target/snapshot.msgpack`;
await Bun.write(target, encode((await Bun.file(source).json()) as Json));
