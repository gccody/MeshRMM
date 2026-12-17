// A ZIP archive of files kept as they are (stored, not compressed), built
// as a Blob from the files' own Blobs so a large archive is never copied
// into memory. Received files are hashed with CRC-32 as they arrive, so the
// archive needs no second pass over them. Archives and files past 4 GiB use
// ZIP64; names are UTF-8.

const TABLE = (() => {
  const table = new Uint32Array(256);
  for (let index = 0; index < 256; index += 1) {
    let value = index;
    for (let bit = 0; bit < 8; bit += 1) value = value & 1 ? 0xedb88320 ^ (value >>> 1) : value >>> 1;
    table[index] = value >>> 0;
  }
  return table;
})();

export class Crc32 {
  #value = 0xffffffff;

  update(data: Uint8Array) {
    let value = this.#value;
    for (let index = 0; index < data.length; index += 1) value = TABLE[(value ^ data[index]) & 0xff] ^ (value >>> 8);
    this.#value = value;
  }

  get value(): number {
    return (this.#value ^ 0xffffffff) >>> 0;
  }
}

// A file, or a folder when `data` is null, by its `/`-separated path.
export type ZipItem = { path: string; data: Blob | null; crc: number };

const LIMIT_32 = 0xffffffff;
const LIMIT_16 = 0xffff;
// Names are UTF-8.
const UTF8_FLAG = 0x0800;
const DIRECTORY_ATTRIBUTE = 0x10;

// The local time `at` as MS-DOS stores it, from 1980.
function dosTime(at: Date): { time: number; date: number } {
  const year = Math.max(1980, Math.min(2107, at.getFullYear()));
  return {
    time: (at.getHours() << 11) | (at.getMinutes() << 5) | Math.floor(at.getSeconds() / 2),
    date: ((year - 1980) << 9) | ((at.getMonth() + 1) << 5) | at.getDate(),
  };
}

class Bytes {
  readonly view: DataView;
  readonly bytes: Uint8Array<ArrayBuffer>;
  #at = 0;
  constructor(length: number) {
    this.bytes = new Uint8Array(length);
    this.view = new DataView(this.bytes.buffer);
  }
  u16(value: number) {
    this.view.setUint16(this.#at, value, true);
    this.#at += 2;
    return this;
  }
  u32(value: number) {
    this.view.setUint32(this.#at, value >>> 0, true);
    this.#at += 4;
    return this;
  }
  u64(value: number) {
    this.view.setBigUint64(this.#at, BigInt(value), true);
    this.#at += 8;
    return this;
  }
  raw(data: Uint8Array) {
    this.bytes.set(data, this.#at);
    this.#at += data.length;
    return this;
  }
}

export function zipBlob(items: readonly ZipItem[], at = new Date()): Blob {
  const { time, date } = dosTime(at);
  const utf8 = new TextEncoder();
  const parts: BlobPart[] = [];
  const central: Uint8Array<ArrayBuffer>[] = [];
  let offset = 0;
  for (const item of items) {
    const folder = item.data === null;
    const name = utf8.encode(folder ? `${item.path}/` : item.path);
    const size = item.data?.size ?? 0;
    const crc = folder ? 0 : item.crc;
    const bigSize = size >= LIMIT_32;
    const bigOffset = offset >= LIMIT_32;
    const version = bigSize || bigOffset ? 45 : 20;

    // The local header gives both sizes in its ZIP64 field when they don't
    // fit its own.
    const local = new Bytes(30 + name.length + (bigSize ? 20 : 0))
      .u32(0x04034b50)
      .u16(version)
      .u16(UTF8_FLAG)
      .u16(0)
      .u16(time)
      .u16(date)
      .u32(crc)
      .u32(bigSize ? LIMIT_32 : size)
      .u32(bigSize ? LIMIT_32 : size)
      .u16(name.length)
      .u16(bigSize ? 20 : 0)
      .raw(name);
    if (bigSize) local.u16(0x0001).u16(16).u64(size).u64(size);
    parts.push(local.bytes);
    if (item.data) parts.push(item.data);

    // The central header's ZIP64 field holds only the values that don't
    // fit its own, in this order.
    const extra = (bigSize ? 16 : 0) + (bigOffset ? 8 : 0);
    const entry = new Bytes(46 + name.length + (extra ? 4 + extra : 0))
      .u32(0x02014b50)
      .u16(45)
      .u16(version)
      .u16(UTF8_FLAG)
      .u16(0)
      .u16(time)
      .u16(date)
      .u32(crc)
      .u32(bigSize ? LIMIT_32 : size)
      .u32(bigSize ? LIMIT_32 : size)
      .u16(name.length)
      .u16(extra ? 4 + extra : 0)
      .u16(0)
      .u16(0)
      .u16(0)
      .u32(folder ? DIRECTORY_ATTRIBUTE : 0)
      .u32(bigOffset ? LIMIT_32 : offset)
      .raw(name);
    if (extra) {
      entry.u16(0x0001).u16(extra);
      if (bigSize) entry.u64(size).u64(size);
      if (bigOffset) entry.u64(offset);
    }
    central.push(entry.bytes);
    offset += local.bytes.length + size;
  }

  const directoryOffset = offset;
  const directorySize = central.reduce((sum, entry) => sum + entry.length, 0);
  parts.push(...central);
  const big = items.length >= LIMIT_16 || directoryOffset >= LIMIT_32 || directorySize >= LIMIT_32;
  if (big) {
    const record = directoryOffset + directorySize;
    parts.push(
      new Bytes(56)
        .u32(0x06064b50)
        .u64(44)
        .u16(45)
        .u16(45)
        .u32(0)
        .u32(0)
        .u64(items.length)
        .u64(items.length)
        .u64(directorySize)
        .u64(directoryOffset).bytes,
      new Bytes(20).u32(0x07064b50).u32(0).u64(record).u32(1).bytes,
    );
  }
  parts.push(
    new Bytes(22)
      .u32(0x06054b50)
      .u16(0)
      .u16(0)
      .u16(big ? LIMIT_16 : items.length)
      .u16(big ? LIMIT_16 : items.length)
      .u32(big ? LIMIT_32 : directorySize)
      .u32(big ? LIMIT_32 : directoryOffset)
      .u16(0).bytes,
  );
  return new Blob(parts, { type: "application/zip" });
}
