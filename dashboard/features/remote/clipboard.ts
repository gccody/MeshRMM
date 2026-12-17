// The shared clipboard: what one side copies, the other can paste
// (agent/protocol/src/clipboard.rs and crates/clipboard). A copy carries
// each format it came in, plain text, HTML and an image, up to 32 MiB
// together; plain text alone goes in one `Clipboard` message, anything
// else as the postcard of its content in `ClipboardChunk`s.
//
// A page can't watch the computer's clipboard the way the Remote app does.
// Where the browser lets this site read it (Chromium, once allowed), the
// viewer reads it when the page gets focus and sends what changed; anywhere
// else it sends what the technician pastes, when they paste.
import { type ClipboardContent, type ClipboardImage, type SessionMessage, decodeClipboard, encodeClipboard } from "./protocol.ts";

export const MAX_CLIPBOARD_BYTES = 32 * 1024 * 1024;
export const MAX_CLIPBOARD_WIRE_BYTES = MAX_CLIPBOARD_BYTES + 64;
// The most plain text one `Clipboard` message carries.
export const MAX_CLIPBOARD_TEXT_BYTES = 60 * 1024;
const CHUNK_BYTES = 60 * 1024;

const utf8 = new TextEncoder();

export const hasFormats = (content: ClipboardContent) => content.text !== null || content.html !== null || content.image !== null;

// The bytes the formats take together.
export function contentBytes(content: ClipboardContent): number {
  return (content.text === null ? 0 : utf8.encode(content.text).length)
    + (content.html === null ? 0 : utf8.encode(content.html).length)
    + (content.image?.rgba.length ?? 0);
}

const validImage = (image: ClipboardImage) =>
  image.width > 0 && image.height > 0 && image.rgba.length % 4 === 0 && image.width * image.height === image.rgba.length / 4;

export function validContent(content: ClipboardContent): boolean {
  return (hasFormats(content) || content.left_out !== null)
    && contentBytes(content) <= MAX_CLIPBOARD_BYTES
    && (content.image === null || validImage(content.image))
    && (content.left_out === null
      || (content.left_out.bytes > MAX_CLIPBOARD_BYTES && (content.left_out.image === null || (content.left_out.image[0] > 0 && content.left_out.image[1] > 0))));
}

// The copy as a session can send it: whole when it fits, else without its
// image when the rest fits, else no format at all, with `left_out` saying
// what was dropped.
export function limited(content: ClipboardContent): ClipboardContent {
  const bytes = contentBytes(content);
  if (bytes <= MAX_CLIPBOARD_BYTES) return content;
  const imageBytes = content.image?.rgba.length ?? 0;
  if (content.image && bytes - imageBytes <= MAX_CLIPBOARD_BYTES) {
    return { ...content, image: null, left_out: { bytes, image: [content.image.width, content.image.height] } };
  }
  return { text: null, html: null, image: null, left_out: { bytes, image: null } };
}

// What a copy lost for being too large, to tell whoever expected it.
export function leftOutProblem(content: ClipboardContent): string | null {
  const leftOut = content.left_out;
  if (!leftOut) return null;
  const limit = MAX_CLIPBOARD_BYTES / (1024 * 1024);
  const size = `${(leftOut.bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (leftOut.image && hasFormats(content)) {
    return `the copy is ${size}, more than the ${limit} MB a session’s clipboard carries, so its ${leftOut.image[0]} × ${leftOut.image[1]} image was not sent, only the rest of it`;
  }
  if (leftOut.image) {
    return `the copied ${leftOut.image[0]} × ${leftOut.image[1]} image is ${size}, more than the ${limit} MB a session’s clipboard carries, so it was not sent`;
  }
  return `the copy is ${size}, more than the ${limit} MB a session’s clipboard carries, so it was not sent`;
}

// The messages that carry `content`.
export function clipboardMessages(content: ClipboardContent): SessionMessage[] {
  if (content.text !== null && content.html === null && content.image === null && content.left_out === null && utf8.encode(content.text).length <= MAX_CLIPBOARD_TEXT_BYTES) {
    return [{ Clipboard: { text: content.text } }];
  }
  if (!validContent(content)) throw new Error("the clipboard content is invalid");
  const bytes = encodeClipboard(content);
  const messages: SessionMessage[] = [];
  for (let offset = 0; offset < bytes.length; offset += CHUNK_BYTES) {
    messages.push({ ClipboardChunk: { offset, total: bytes.length, data: bytes.subarray(offset, offset + CHUNK_BYTES) } });
  }
  return messages;
}

export class ClipboardError extends Error {}

// Puts a copy back together from its messages. A reliable, ordered channel
// carries one copy at a time each way; a new copy's first chunk starts over.
export class ClipboardReceiver {
  #parts: Uint8Array[] = [];
  #received = 0;
  #total = 0;

  // The copy, once its last message arrived; null before that.
  receive(message: SessionMessage): ClipboardContent | null {
    if (typeof message === "object" && "Clipboard" in message) {
      this.#reset();
      if (utf8.encode(message.Clipboard.text).length > MAX_CLIPBOARD_TEXT_BYTES) throw new ClipboardError("the clipboard text is too long");
      return { text: message.Clipboard.text, html: null, image: null, left_out: null };
    }
    if (typeof message !== "object" || !("ClipboardChunk" in message)) throw new ClipboardError("not a clipboard message");
    const { offset, total, data } = message.ClipboardChunk;
    if (offset === 0) {
      this.#reset();
      this.#total = total;
    }
    if (total === 0 || total > MAX_CLIPBOARD_WIRE_BYTES || total !== this.#total || offset !== this.#received || data.length === 0 || data.length > CHUNK_BYTES || offset + data.length > total) {
      this.#reset();
      throw new ClipboardError("a clipboard chunk is out of place");
    }
    this.#parts.push(data.slice());
    this.#received += data.length;
    if (this.#received < total) return null;
    const bytes = new Uint8Array(total);
    let at = 0;
    for (const part of this.#parts) {
      bytes.set(part, at);
      at += part.length;
    }
    this.#reset();
    const content = decodeClipboard(bytes);
    if (!validContent(content)) throw new ClipboardError("the clipboard content is invalid");
    return content;
  }

  #reset() {
    this.#parts = [];
    this.#received = 0;
    this.#total = 0;
  }
}

// Whether HTML shows text of its own, rather than only wrapping an image:
// a copied picture often comes as an image and an <img> that shows it, and
// is pasted as the image; rich text comes as text and HTML.
export function hasTextOfItsOwn(html: string): boolean {
  const HIDDEN = ["script", "style", "title", "template"];
  let rest = html;
  let hidden: string | null = null;
  while (rest) {
    if (rest.startsWith("<!--")) {
      const end = rest.indexOf("-->", 4);
      rest = end < 0 ? "" : rest.slice(end + 3);
    } else if (rest.startsWith("<")) {
      const close = rest.indexOf(">");
      const end = close < 0 ? rest.length : close + 1;
      const tag = rest.slice(1, end).replace(/>$/u, "");
      rest = rest.slice(end);
      const closing = tag.startsWith("/");
      const name = (/^\/?([A-Za-z0-9]*)/u.exec(tag)?.[1] ?? "").toLowerCase();
      if (closing && hidden === name) hidden = null;
      else if (!closing && hidden === null && HIDDEN.includes(name)) hidden = name;
    } else {
      const end = rest.indexOf("<");
      const text = (end < 0 ? rest : rest.slice(0, end)).replace(/&nbsp;|&#160;|&#xa0;/giu, " ");
      if (hidden === null && text.trim()) return true;
      rest = end < 0 ? "" : rest.slice(end);
    }
  }
  return false;
}

// Whether two copies hold the same formats, so the newer needn't be sent.
export function sameContent(a: ClipboardContent | null, b: ClipboardContent | null): boolean {
  if (!a || !b) return a === b;
  if (a.text !== b.text || a.html !== b.html) return false;
  if (!a.image || !b.image) return a.image === b.image;
  if (a.image.width !== b.image.width || a.image.height !== b.image.height || a.image.rgba.length !== b.image.rgba.length) return false;
  const left = a.image.rgba;
  const right = b.image.rgba;
  for (let index = 0; index < left.length; index += 1) if (left[index] !== right[index]) return false;
  return true;
}

// A copy from the formats the browser had, keeping the image only when
// it is the copy rather than an illustration of rich text.
export function contentFrom(text: string | null, html: string | null, image: ClipboardImage | null): ClipboardContent | null {
  const content: ClipboardContent = { text: text || null, html: html || null, image: html && hasTextOfItsOwn(html) ? null : image, left_out: null };
  return hasFormats(content) ? limited(content) : null;
}

// The browser's side: reading and writing the computer's clipboard. These
// need a page, not node.

// The pixels of an image file, or null when the browser can't decode it.
export async function imageFromBlob(blob: Blob): Promise<ClipboardImage | null> {
  try {
    const bitmap = await createImageBitmap(blob);
    try {
      const { width, height } = bitmap;
      if (width <= 0 || height <= 0 || width * height * 4 > MAX_CLIPBOARD_BYTES * 2) return null;
      const canvas = new OffscreenCanvas(width, height);
      const context = canvas.getContext("2d");
      if (!context) return null;
      context.drawImage(bitmap, 0, 0);
      const data = context.getImageData(0, 0, width, height).data;
      return { width, height, rgba: new Uint8Array(data.buffer, data.byteOffset, data.byteLength) };
    } finally {
      bitmap.close();
    }
  } catch {
    return null;
  }
}

async function pngFromImage(image: ClipboardImage): Promise<Blob> {
  const canvas = new OffscreenCanvas(image.width, image.height);
  const context = canvas.getContext("2d");
  if (!context) throw new Error("the browser can’t draw the image");
  const pixels = new ImageData(new Uint8ClampedArray(image.rgba.buffer as ArrayBuffer, image.rgba.byteOffset, image.rgba.byteLength), image.width, image.height);
  context.putImageData(pixels, 0, 0);
  return canvas.convertToBlob({ type: "image/png" });
}

// Whether the browser lets this site read the clipboard without asking:
// Chromium, once the technician allowed it.
export async function clipboardReadGranted(): Promise<boolean> {
  try {
    const status = await navigator.permissions.query({ name: "clipboard-read" as PermissionName });
    return status.state === "granted";
  } catch {
    // Firefox and Safari don't know the permission: they ask on each read.
    return false;
  }
}

// The computer's clipboard, read with the Clipboard API: null when it has
// nothing the session carries, such as copied files.
export async function readComputerClipboard(): Promise<ClipboardContent | null> {
  const items = await navigator.clipboard.read();
  const item = items[0];
  if (!item) return null;
  const text = item.types.includes("text/plain") ? await (await item.getType("text/plain")).text() : null;
  const html = item.types.includes("text/html") ? await (await item.getType("text/html")).text() : null;
  const imageType = item.types.find((type) => type.startsWith("image/"));
  const image = imageType && !(html && hasTextOfItsOwn(html)) ? await imageFromBlob(await item.getType(imageType)) : null;
  return contentFrom(text, html, image);
}

// Puts the device's copy on the computer's clipboard. A browser that wants a
// click or key press first refuses with NotAllowedError; Safari wants the
// write to start within the press itself, which is why the image's PNG is a
// promise handed to the ClipboardItem rather than awaited before.
export async function writeComputerClipboard(content: ClipboardContent): Promise<void> {
  if (!hasFormats(content)) return;
  const items: Record<string, Blob | Promise<Blob>> = {};
  if (content.text !== null) items["text/plain"] = new Blob([content.text], { type: "text/plain" });
  if (content.html !== null) items["text/html"] = new Blob([content.html], { type: "text/html" });
  if (content.image) items["image/png"] = pngFromImage(content.image);
  if (typeof ClipboardItem === "function" && typeof navigator.clipboard.write === "function") {
    try {
      await navigator.clipboard.write([new ClipboardItem(items)]);
      return;
    } catch (error) {
      // A browser that can't write HTML or images may still take the text.
      if (content.text === null || (error instanceof DOMException && error.name === "NotAllowedError")) throw error;
    }
  }
  if (content.text === null) throw new Error("this browser can only copy text");
  await navigator.clipboard.writeText(content.text);
}

// What the technician pasted: a copy for the clipboard, or files.
export type Pasted = { content: ClipboardContent | null; files: File[] };

// Browsers paste a copied picture as a file named image.png, and copied
// files as files with their names.
const PASTED_IMAGE = /^image\.(png|jpe?g|gif|webp|bmp|tiff?)$/iu;

export async function readPaste(data: DataTransfer): Promise<Pasted> {
  const files = [...data.files];
  const text = data.getData("text/plain");
  const html = data.getData("text/html");
  if (files.length === 1 && files[0].type.startsWith("image/") && PASTED_IMAGE.test(files[0].name)) {
    const image = await imageFromBlob(files[0]);
    if (image) return { content: contentFrom(text, html, image), files: [] };
  }
  if (files.length > 0) return { content: null, files };
  return { content: contentFrom(text, html, null), files: [] };
}
