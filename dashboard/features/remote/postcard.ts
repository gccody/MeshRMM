// Postcard, the binary format of the Agent's control messages: serde's data
// model with variable-length integers, and nothing that names a field or a
// variant. See https://postcard.jamesmunns.com/wire-format. Values take the
// shape serde_json gives the same Rust types, so the codec is tested against
// the fixture the Rust protocol crate checks (see ./protocol.ts).

export class PostcardError extends Error {}

export class Reader {
  readonly #bytes: Uint8Array;
  #offset = 0;

  constructor(bytes: Uint8Array) {
    this.#bytes = bytes;
  }

  byte(): number {
    if (this.#offset >= this.#bytes.length) throw new PostcardError("the message ends early");
    return this.#bytes[this.#offset++];
  }

  // An unsigned integer of at most `bits` bits, seven bits to a byte.
  varint(bits: number): number {
    let value = 0;
    let scale = 1;
    for (let index = 0; index < Math.ceil(bits / 7); index += 1) {
      const byte = this.byte();
      value += (byte & 0x7f) * scale;
      if ((byte & 0x80) === 0) {
        if (value >= 2 ** bits) throw new PostcardError("an integer is out of range");
        return value;
      }
      scale *= 128;
    }
    throw new PostcardError("an integer is too long");
  }

  // The same, for integers wider than a JavaScript number holds exactly.
  bigVarint(bits: number): bigint {
    let value = 0n;
    let shift = 0n;
    for (let index = 0; index < Math.ceil(bits / 7); index += 1) {
      const byte = this.byte();
      value |= BigInt(byte & 0x7f) << shift;
      if ((byte & 0x80) === 0) {
        if (value >= 1n << BigInt(bits)) throw new PostcardError("an integer is out of range");
        return value;
      }
      shift += 7n;
    }
    throw new PostcardError("an integer is too long");
  }

  take(length: number): Uint8Array {
    if (length > this.#bytes.length - this.#offset) throw new PostcardError("the message ends early");
    const slice = this.#bytes.subarray(this.#offset, this.#offset + length);
    this.#offset += length;
    return slice;
  }

  finish() {
    if (this.#offset !== this.#bytes.length) throw new PostcardError("the message has bytes left over");
  }
}

export class Writer {
  #buffer = new Uint8Array(64);
  #length = 0;

  #reserve(extra: number) {
    const needed = this.#length + extra;
    if (needed <= this.#buffer.length) return;
    let size = this.#buffer.length * 2;
    while (size < needed) size *= 2;
    const grown = new Uint8Array(size);
    grown.set(this.#buffer.subarray(0, this.#length));
    this.#buffer = grown;
  }

  byte(value: number) {
    this.#reserve(1);
    this.#buffer[this.#length] = value & 0xff;
    this.#length += 1;
  }

  varint(value: number, bits: number) {
    if (!Number.isInteger(value) || value < 0 || value >= 2 ** bits) throw new PostcardError(`${value} is not a ${bits}-bit unsigned integer`);
    let rest = value;
    while (rest >= 0x80) {
      this.byte((rest % 128) | 0x80);
      rest = Math.floor(rest / 128);
    }
    this.byte(rest);
  }

  bigVarint(value: bigint, bits: number) {
    if (typeof value !== "bigint" || value < 0n || value >= 1n << BigInt(bits)) throw new PostcardError(`${value} is not a ${bits}-bit unsigned integer`);
    let rest = value;
    while (rest >= 0x80n) {
      this.byte(Number(rest & 0x7fn) | 0x80);
      rest >>= 7n;
    }
    this.byte(Number(rest));
  }

  put(bytes: Uint8Array) {
    this.#reserve(bytes.length);
    this.#buffer.set(bytes, this.#length);
    this.#length += bytes.length;
  }

  finish(): Uint8Array<ArrayBuffer> {
    return this.#buffer.slice(0, this.#length);
  }
}

// Methods, not function properties, so a Codec<T> is a Codec<unknown> too.
export type Codec<T> = {
  read(reader: Reader): T;
  write(writer: Writer, value: T): void;
};

function unsigned(bits: number): Codec<number> {
  return {
    read: (reader) => reader.varint(bits),
    write: (writer, value) => writer.varint(value, bits),
  };
}

// Signed integers are zigzag encoded: 0, -1, 1, -2… become 0, 1, 2, 3…
function signed(bits: number): Codec<number> {
  const limit = 2 ** (bits - 1);
  return {
    read: (reader) => {
      const value = reader.varint(bits);
      return value % 2 === 0 ? value / 2 : -(value + 1) / 2;
    },
    write: (writer, value) => {
      if (!Number.isInteger(value) || value < -limit || value >= limit) throw new PostcardError(`${value} is not a ${bits}-bit integer`);
      writer.varint(value < 0 ? -2 * value - 1 : 2 * value, bits);
    },
  };
}

export const u16 = unsigned(16);
export const u32 = unsigned(32);
export const i16 = signed(16);
export const i32 = signed(32);

// A u64 that counts something, such as bytes: a number, so one past 2^53 - 1,
// which nothing this viewer handles comes near, is refused.
export const u64: Codec<number> = {
  read: (reader) => {
    const value = reader.bigVarint(64);
    if (value > BigInt(Number.MAX_SAFE_INTEGER)) throw new PostcardError("an integer is too large");
    return Number(value);
  },
  write: (writer, value) => {
    if (!Number.isSafeInteger(value) || value < 0) throw new PostcardError(`${value} is not a 64-bit unsigned integer`);
    writer.bigVarint(BigInt(value), 64);
  },
};

// A u64 that names something, such as a file transfer: every bit of it
// matters, so it is a bigint.
export const u64Id: Codec<bigint> = {
  read: (reader) => reader.bigVarint(64),
  write: (writer, value) => writer.bigVarint(value, 64),
};

// A Vec<u8>: its length, then the bytes themselves. Read, it is a view of
// the message's bytes, not a copy.
export const bytes: Codec<Uint8Array> = {
  read: (reader) => reader.take(reader.varint(32)),
  write: (writer, value) => {
    if (!(value instanceof Uint8Array)) throw new PostcardError("bytes are not a Uint8Array");
    writer.varint(value.length, 32);
    writer.put(value);
  },
};

export const bool: Codec<boolean> = {
  read: (reader) => {
    const byte = reader.byte();
    if (byte > 1) throw new PostcardError("a boolean is neither 0 nor 1");
    return byte === 1;
  },
  write: (writer, value) => writer.byte(value ? 1 : 0),
};

const utf8 = new TextEncoder();

export const string: Codec<string> = {
  read: (reader) => new TextDecoder("utf-8", { fatal: true }).decode(reader.take(reader.varint(32))),
  write: (writer, value) => {
    const bytes = utf8.encode(value);
    writer.varint(bytes.length, 32);
    writer.put(bytes);
  },
};

export function option<T>(inner: Codec<T>): Codec<T | null> {
  return {
    read: (reader) => (bool.read(reader) ? inner.read(reader) : null),
    write: (writer, value) => {
      bool.write(writer, value !== null);
      if (value !== null) inner.write(writer, value);
    },
  };
}

export function vec<T>(item: Codec<T>): Codec<T[]> {
  return {
    read: (reader) => {
      const length = reader.varint(32);
      const items: T[] = [];
      for (let index = 0; index < length; index += 1) items.push(item.read(reader));
      return items;
    },
    write: (writer, items) => {
      writer.varint(items.length, 32);
      for (const value of items) item.write(writer, value);
    },
  };
}

// A tuple's items, one after another, as serde_json writes them: an array.
export function tuple<T extends unknown[]>(...items: { [K in keyof T]: Codec<T[K]> }): Codec<T> {
  return {
    read: (reader) => items.map((item) => item.read(reader)) as T,
    write: (writer, value) => {
      if (!Array.isArray(value) || value.length !== items.length) throw new PostcardError(`a tuple needs ${items.length} items`);
      items.forEach((item, index) => item.write(writer, value[index]));
    },
  };
}

// A struct's fields, in the order Rust declares them, which is the order
// postcard writes them in.
export function struct<T extends object>(fields: { [K in keyof T]: Codec<T[K]> }): Codec<T> {
  const entries = Object.entries(fields) as [keyof T & string, Codec<unknown>][];
  return {
    read: (reader) => {
      const value: Record<string, unknown> = {};
      for (const [name, field] of entries) value[name] = field.read(reader);
      return value as T;
    },
    write: (writer, value) => {
      for (const [name, field] of entries) field.write(writer, value[name]);
    },
  };
}

// An enum of unit variants, which serde writes as their names. `names`
// lists every variant, in order: postcard writes the index.
export function units<T extends string>(names: readonly T[]): Codec<T> {
  return {
    read: (reader) => {
      const name = names[reader.varint(32)];
      if (name === undefined) throw new PostcardError("unknown variant");
      return name;
    },
    write: (writer, value) => {
      const index = names.indexOf(value);
      if (index < 0) throw new PostcardError(`unknown variant ${value}`);
      writer.varint(index, 32);
    },
  };
}

export class UnknownVariant extends PostcardError {}

// An enum whose variants may carry data: serde writes a unit variant as its
// name, and one with data as `{ Name: data }`. `variants` gives each
// variant's index, and its data's codec or null for a unit variant. An
// index missing from it is an UnknownVariant, so a reader can skip a
// message it doesn't handle.
export function variants<T>(table: Record<string, readonly [index: number, data: Codec<unknown> | null]>): Codec<T> {
  const byIndex = new Map(Object.entries(table).map(([name, [index, data]]) => [index, { name, data }]));
  return {
    read: (reader) => {
      const variant = byIndex.get(reader.varint(32));
      if (!variant) throw new UnknownVariant("unknown variant");
      return (variant.data ? { [variant.name]: variant.data.read(reader) } : variant.name) as T;
    },
    write: (writer, value) => {
      const [name, data] = typeof value === "string" ? [value, undefined] : Object.entries(value as object)[0];
      const variant = table[name];
      if (!variant) throw new PostcardError(`unknown variant ${name}`);
      const [index, codec] = variant;
      if ((codec === null) !== (data === undefined)) throw new PostcardError(`variant ${name} has the wrong shape`);
      writer.varint(index, 32);
      codec?.write(writer, data);
    },
  };
}

export function encode<T>(codec: Codec<T>, value: T): Uint8Array<ArrayBuffer> {
  const writer = new Writer();
  codec.write(writer, value);
  return writer.finish();
}

// Decodes a whole message: bytes left over are an error.
export function decode<T>(codec: Codec<T>, bytes: Uint8Array): T {
  const reader = new Reader(bytes);
  const value = codec.read(reader);
  reader.finish();
  return value;
}
