import { webcrypto } from "node:crypto";
import { describe, expect, it, vi } from "vitest";

// jsdom's crypto lacks subtle(); the production webview has it.
vi.stubGlobal("crypto", webcrypto);
import {
  b64DecodeText,
  b64EncodeBytes,
  pickSeedDoc,
  sha256Hex,
  type HostBufferRecord,
} from "./editorBufferSync";

const enc = new TextEncoder();

function buf(content: string, baseSha: string): HostBufferRecord {
  return {
    buffer_id: "buffer_1",
    path: "README.md",
    content_b64: b64EncodeBytes(enc.encode(content)),
    base_sha256: baseSha,
  };
}

describe("b64 helpers", () => {
  it("round-trips text including unicode", () => {
    const text = "héllo — wörld ✓\nline2";
    expect(b64DecodeText(b64EncodeBytes(enc.encode(text)))).toBe(text);
  });
});

describe("pickSeedDoc", () => {
  const diskText = "# basic fixture\n";
  const diskBytes = enc.encode(diskText);

  it("seeds an unsaved buffer whose base matches disk", async () => {
    const sha = await sha256Hex(diskBytes);
    const seed = await pickSeedDoc(
      diskBytes,
      diskText,
      buf("# basic fixture\nDRILL\n", sha),
    );
    expect(seed).toBe("# basic fixture\nDRILL\n");
  });

  it("never seeds over newer disk content (stale base)", async () => {
    const staleSha = await sha256Hex(enc.encode("older disk\n"));
    const seed = await pickSeedDoc(
      diskBytes,
      diskText,
      buf("# basic fixture\nDRILL\n", staleSha),
    );
    expect(seed).toBeNull();
  });

  it("returns null when the buffer matches disk or is absent", async () => {
    const sha = await sha256Hex(diskBytes);
    expect(await pickSeedDoc(diskBytes, diskText, buf(diskText, sha))).toBeNull();
    expect(await pickSeedDoc(diskBytes, diskText, null)).toBeNull();
    expect(
      await pickSeedDoc(diskBytes, diskText, {
        buffer_id: "b",
        path: "README.md",
        content_b64: "",
        base_sha256: sha,
      }),
    ).toBeNull();
  });
});
