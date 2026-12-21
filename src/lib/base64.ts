/**
 * Base64 (STANDARD) bytes ⇄ text, shared by the preview sources and the
 * Machine-files client. Decoding prefers the built-in
 * `Uint8Array.fromBase64` where the webview has it.
 */

/** Base64 → bytes; prefers the built-in `fromBase64`. */
export function bytesFromBase64(b64: string): Uint8Array<ArrayBuffer> {
  const fast = (Uint8Array as unknown as { fromBase64?: (s: string) => Uint8Array<ArrayBuffer> })
    .fromBase64;
  if (typeof fast === "function") return fast.call(Uint8Array, b64);
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

/** Bytes → base64, chunked so large inputs stay under the argument limit. */
export function bytesToBase64(bytes: Uint8Array): string {
  let out = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    out += btoa(String.fromCharCode(...bytes.subarray(i, i + CHUNK)));
  }
  return out;
}
