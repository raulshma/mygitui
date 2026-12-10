/**
 * Render-time hunk fingerprint (task 0.3): sent with every hunk/lines
 * stage, unstage and discard target so the backend can verify the hunk it
 * recomputes is the hunk the user actually saw, instead of trusting the
 * positional hunk index against a possibly-stale rendered diff.
 *
 * CANONICAL FINGERPRINT SPEC — byte-exact mirror of the backend in
 * `src-tauri/src/diffcore.rs` (`hunk_fingerprint`). Both sides MUST
 * implement exactly this:
 *
 * ```text
 * canonical = "mygitui-hunk-v1\n"
 *           + "old_start={old_start}\n"
 *           + "new_start={new_start}\n"
 *           + "lines={line_count}\n"
 *           + for each line (in hunk order, origins ' ', '+' and '-' only):
 *             "{origin}\t{normalized_text}\n"
 * normalized_text = text with ALL trailing '\r'/'\n' characters removed
 *   (TS `/[\r\n]+$/`; Rust `trim_end_matches(['\n', '\r'])`). FE line text
 *   arrives already trimmed by the backend's `file_from_delta`; the trim
 *   is idempotent, so re-applying it here keeps both sides in agreement.
 * fingerprint = FNV-1a-64 over the canonical string's UTF-8 bytes
 *   (offset basis 0xcbf29ce484222325, prime 0x100000001b3, wrapping),
 *   rendered as 16 lowercase zero-padded hex chars.
 * ```
 *
 * All lines (not just the first few) enter the hash: a stale diff must be
 * detected even when the mutation lands deep inside the hunk.
 */
import type { DiffHunk } from "$lib/ipc/types";

const FNV1A64_OFFSET = 0xcbf29ce484222325n;
const FNV1A64_PRIME = 0x100000001b3n;
const MASK_64 = (1n << 64n) - 1n;

/** FNV-1a-64 of the canonical string's UTF-8 bytes, as 16 hex chars. */
function fnv1a64Hex(canonical: string): string {
  let hash = FNV1A64_OFFSET;
  for (const byte of new TextEncoder().encode(canonical)) {
    hash ^= BigInt(byte);
    hash = (hash * FNV1A64_PRIME) & MASK_64;
  }
  return hash.toString(16).padStart(16, "0");
}

/**
 * Fingerprint of one rendered hunk. Lines whose origin is not ' ', '+'
 * or '-' (e.g. `\ No newline` metadata) are skipped, matching the
 * backend's raw-hunk construction.
 */
export function hunkFingerprint(
  hunk: Pick<DiffHunk, "old_start" | "new_start" | "lines">,
): string {
  const lines = hunk.lines.filter(
    (line) => line.origin === " " || line.origin === "+" || line.origin === "-",
  );
  let canonical =
    `mygitui-hunk-v1\nold_start=${hunk.old_start}\nnew_start=${hunk.new_start}\n` +
    `lines=${lines.length}\n`;
  for (const line of lines) {
    canonical += `${line.origin}\t${line.text.replace(/[\r\n]+$/, "")}\n`;
  }
  return fnv1a64Hex(canonical);
}
