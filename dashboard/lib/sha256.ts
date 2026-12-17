// SHA-256 fed a piece at a time, for files too large to hold in memory,
// which the browser's own crypto.subtle.digest needs whole.

const K = new Int32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

export class Sha256 {
  private readonly state = new Int32Array([
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ]);
  private readonly words = new Int32Array(64);
  private readonly block = new Uint8Array(64);
  private buffered = 0;
  private length = 0;

  update(data: Uint8Array) {
    let offset = 0;
    this.length += data.length;
    if (this.buffered > 0) {
      const taken = Math.min(64 - this.buffered, data.length);
      this.block.set(data.subarray(0, taken), this.buffered);
      this.buffered += taken;
      offset = taken;
      if (this.buffered < 64) return;
      this.compress(this.block, 0, 64);
      this.buffered = 0;
    }
    const whole = offset + Math.floor((data.length - offset) / 64) * 64;
    if (whole > offset) this.compress(data, offset, whole);
    if (whole < data.length) {
      this.block.set(data.subarray(whole));
      this.buffered = data.length - whole;
    }
  }

  // The digest in lowercase hex. The hash can't be fed more after.
  hex(): string {
    this.finish();
    return Array.from(this.state, (word) => (word >>> 0).toString(16).padStart(8, "0")).join("");
  }

  // The digest's 32 bytes. The hash can't be fed more after.
  digest(): Uint8Array<ArrayBuffer> {
    this.finish();
    const bytes = new Uint8Array(32);
    const view = new DataView(bytes.buffer);
    this.state.forEach((word, index) => view.setInt32(index * 4, word));
    return bytes;
  }

  private finish() {
    const bits = this.length * 8;
    const tail = new Uint8Array(this.buffered < 56 ? 64 - this.buffered : 128 - this.buffered);
    tail[0] = 0x80;
    const view = new DataView(tail.buffer);
    view.setUint32(tail.length - 8, Math.floor(bits / 2 ** 32));
    view.setUint32(tail.length - 4, bits >>> 0);
    const length = this.length;
    this.update(tail);
    this.length = length;
  }

  // Hashes the 64-byte blocks of `data` from `start` to `end`, with the
  // state in locals throughout: several times faster than per block.
  private compress(data: Uint8Array, start: number, end: number) {
    const w = this.words;
    const h = this.state;
    let h0 = h[0], h1 = h[1], h2 = h[2], h3 = h[3], h4 = h[4], h5 = h[5], h6 = h[6], h7 = h[7];
    for (let offset = start; offset < end; offset += 64) {
      for (let i = 0; i < 16; i++) {
        const at = offset + i * 4;
        w[i] = (data[at] << 24) | (data[at + 1] << 16) | (data[at + 2] << 8) | data[at + 3];
      }
      for (let i = 16; i < 64; i++) {
        const x = w[i - 15];
        const y = w[i - 2];
        const s0 = ((x >>> 7) | (x << 25)) ^ ((x >>> 18) | (x << 14)) ^ (x >>> 3);
        const s1 = ((y >>> 17) | (y << 15)) ^ ((y >>> 19) | (y << 13)) ^ (y >>> 10);
        w[i] = (w[i - 16] + s0 + w[i - 7] + s1) | 0;
      }
      let a = h0, b = h1, c = h2, d = h3, e = h4, f = h5, g = h6, k = h7;
      for (let i = 0; i < 64; i++) {
        const s1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
        const t1 = (k + s1 + ((e & f) ^ (~e & g)) + K[i] + w[i]) | 0;
        const s0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
        const t2 = (s0 + ((a & b) ^ (a & c) ^ (b & c))) | 0;
        k = g;
        g = f;
        f = e;
        e = (d + t1) | 0;
        d = c;
        c = b;
        b = a;
        a = (t1 + t2) | 0;
      }
      h0 = (h0 + a) | 0;
      h1 = (h1 + b) | 0;
      h2 = (h2 + c) | 0;
      h3 = (h3 + d) | 0;
      h4 = (h4 + e) | 0;
      h5 = (h5 + f) | 0;
      h6 = (h6 + g) | 0;
      h7 = (h7 + k) | 0;
    }
    h[0] = h0;
    h[1] = h1;
    h[2] = h2;
    h[3] = h3;
    h[4] = h4;
    h[5] = h5;
    h[6] = h6;
    h[7] = h7;
  }
}

// How much of a file is read at a time.
const SLICE_BYTES = 4 * 1024 * 1024;

// The SHA-256 of `file` in lowercase hex, read a slice at a time so a large
// file never sits whole in memory. `onProgress` gets the bytes hashed so
// far; `signal` stops it.
export async function sha256OfBlob(file: Blob, onProgress?: (bytes: number) => void, signal?: AbortSignal) {
  const hash = new Sha256();
  for (let start = 0; start < file.size; start += SLICE_BYTES) {
    signal?.throwIfAborted();
    const piece = new Uint8Array(await file.slice(start, start + SLICE_BYTES).arrayBuffer());
    hash.update(piece);
    onProgress?.(Math.min(file.size, start + SLICE_BYTES));
  }
  return hash.hex();
}
