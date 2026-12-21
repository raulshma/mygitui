/**
 * Text decoding behind every preview and the editor (ADR 0020): the
 * classifier's MIME decides the charset. UTF-16 is declared as a charset
 * parameter and decodes read-only; everything else is strict UTF-8 —
 * invalid bytes throw rather than decode lossily (such content is a
 * `binary` kind and never reaches a text renderer).
 */

/** `charset=…` parameter of a MIME type, lower-cased (`null` when none). */
export function charsetOf(mime: string): string | null {
  const at = mime.indexOf("charset=");
  if (at === -1) return null;
  const rest = mime.slice(at + "charset=".length);
  const end = rest.indexOf(";");
  return (end === -1 ? rest : rest.slice(0, end)).trim().replace(/^["']|["']$/g, "").toLowerCase();
}

/** True for the UTF-16 BOM text kinds (read-only in every text surface). */
export function isUtf16Mime(mime: string): boolean {
  const charset = charsetOf(mime);
  return charset === "utf-16le" || charset === "utf-16be" || charset === "utf-16";
}

const utf8 = new TextDecoder("utf-8", { fatal: true });
const utf16le = new TextDecoder("utf-16le", { fatal: true });
const utf16be = new TextDecoder("utf-16be", { fatal: true });

/** Strict decode by declared charset (UTF-16 BOM text decodes with the
 * mark stripped, as `TextDecoder` does by default). Throws on bytes that
 * are not valid in that charset. */
export function decodeText(bytes: Uint8Array, mime: string): string {
  switch (charsetOf(mime)) {
    case "utf-16le":
      return utf16le.decode(bytes);
    case "utf-16be":
      return utf16be.decode(bytes);
    default:
      return utf8.decode(bytes);
  }
}

/** Best-effort decode for display only (hex fallback's ASCII column,
 * SVG source view): invalid bytes become U+FFFD, never a throw. */
const lossyUtf8 = new TextDecoder("utf-8", { fatal: false });

export function decodeTextLossy(bytes: Uint8Array, mime: string): string {
  try {
    return decodeText(bytes, mime);
  } catch {
    return lossyUtf8.decode(bytes);
  }
}
