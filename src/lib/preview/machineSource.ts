/**
 * The Machine-files preview source (ADR 0011 lanes behind the ADR 0020
 * renderer set): the stat classifies on the Machine itself (one bounded
 * head read), whole reads and range pages route like every other
 * Machine-files op — Client-process commands for Local/Device, daemon ops
 * for a paired Host.
 */

import { machineRead, machineReadRange, machineStat } from "$lib/machines/client";
import type { MachineEntry, MachineRef } from "$lib/machines/types";
import { normalizeKind } from "./kind";
import type { PreviewSource, SideInfo } from "./sources";

export function machinePreviewSource(ref: MachineRef): PreviewSource {
  return {
    info: async (path) => machineEntryInfo(await machineStat(ref, path)),
    read: (path) => machineRead(ref, path) as Promise<Uint8Array<ArrayBuffer>>,
    range: (path, offset, length) =>
      machineReadRange(ref, path, offset, length) as Promise<Uint8Array<ArrayBuffer>>,
  };
}

/**
 * The classifier fields of a Machine stat. `null` when the entry carries
 * no verdict: a directory, or a stat from a peer whose stat predates
 * `file_kind` — the caller then falls back to sniffing the first page.
 */
export function machineEntryInfo(entry: MachineEntry): SideInfo | null {
  if (entry.kind === "dir") return null;
  if (entry.file_kind === null || entry.file_kind === undefined) return null;
  return {
    kind: normalizeKind(entry.file_kind),
    mime: entry.mime ?? "application/octet-stream",
    size: entry.size,
    linkTarget: entry.link_target ?? "",
  };
}

/**
 * The legacy verdict for a stat without `file_kind`: UTF-8 text stays
 * editable, anything else previews. `head` is the file's first page.
 */
export function sniffedInfo(entry: MachineEntry, head: Uint8Array): SideInfo {
  const isText = !head.includes(0) && !hasUtf16Bom(head) && isValidUtf8(head);
  return {
    kind: isText ? "text" : "binary",
    mime: isText ? "text/plain" : "application/octet-stream",
    size: entry.size,
    linkTarget: entry.link_target ?? "",
  };
}

function hasUtf16Bom(head: Uint8Array): boolean {
  return (
    head.length >= 2 &&
    ((head[0] === 0xff && head[1] === 0xfe) || (head[0] === 0xfe && head[1] === 0xff))
  );
}

const utf8Decoder = new TextDecoder("utf-8", { fatal: true });

/** Strict UTF-8 validity of a head sample; a sequence cut by the sample
 * boundary is not evidence of binary content. */
function isValidUtf8(head: Uint8Array): boolean {
  for (let cut = 0; cut <= 3 && cut <= head.length; cut++) {
    try {
      utf8Decoder.decode(head.subarray(0, head.length - cut));
      return true;
    } catch {
      // Drop one more trailing byte of a possibly cut sequence.
    }
  }
  return false;
}
