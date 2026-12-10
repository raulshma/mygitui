/**
 * diffPrefs (task 1.9): the whitespace MODE is the source of truth, with
 * the legacy `ignore-ws` boolean migrating (`true` → `ignore_all`) and
 * `ignoreWs` derived from the mode; hunk context (task 1.8) persists as a
 * validated number defaulting to 3.
 */
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  ALL_CONTEXT_LINES,
  diffPrefs,
  readContextLinesPref,
  readIgnoreWsPref,
  readWsModePref,
  setContextLines,
  setIgnoreWs,
  setWsMode,
} from "./diffPrefs.svelte";

beforeEach(() => {
  localStorage.clear();
});

afterEach(() => {
  localStorage.clear();
  setWsMode("all");
  setContextLines(3);
});

describe("whitespace mode pref", () => {
  it("defaults to all with nothing stored", () => {
    expect(readWsModePref()).toBe("all");
    expect(readIgnoreWsPref()).toBe(false);
  });

  it("migrates the legacy ignore-ws=true to ignore_all", () => {
    localStorage.setItem("mygitui.diff.ignore-ws", JSON.stringify(true));
    expect(readWsModePref()).toBe("ignore_all");
    expect(readIgnoreWsPref()).toBe(true);
  });

  it("migrates the legacy ignore-ws=false to all", () => {
    localStorage.setItem("mygitui.diff.ignore-ws", JSON.stringify(false));
    expect(readWsModePref()).toBe("all");
  });

  it("prefers a valid stored mode over the legacy bool", () => {
    localStorage.setItem("mygitui.diff.ignore-ws", JSON.stringify(true));
    localStorage.setItem("mygitui.diff.ws-mode", JSON.stringify("ignore_at_eol"));
    expect(readWsModePref()).toBe("ignore_at_eol");
  });

  it("falls back to the legacy bool for a garbled stored mode", () => {
    localStorage.setItem("mygitui.diff.ws-mode", "{not json");
    localStorage.setItem("mygitui.diff.ignore-ws", JSON.stringify(true));
    expect(readWsModePref()).toBe("ignore_all");
    localStorage.setItem("mygitui.diff.ws-mode", JSON.stringify("sometimes"));
    expect(readWsModePref()).toBe("ignore_all");
  });

  it("setWsMode persists the mode and derives ignoreWs", () => {
    setWsMode("ignore_blank_lines");
    expect(diffPrefs.wsMode).toBe("ignore_blank_lines");
    expect(diffPrefs.ignoreWs).toBe(true);
    expect(readWsModePref()).toBe("ignore_blank_lines");
    // Legacy key stays in sync with the exact -w meaning.
    expect(localStorage.getItem("mygitui.diff.ignore-ws")).toBe(JSON.stringify(false));

    setWsMode("ignore_all");
    expect(diffPrefs.ignoreWs).toBe(true);
    expect(localStorage.getItem("mygitui.diff.ignore-ws")).toBe(JSON.stringify(true));

    setWsMode("all");
    expect(diffPrefs.ignoreWs).toBe(false);
  });

  it("setIgnoreWs maps onto the mode endpoints", () => {
    setIgnoreWs(true);
    expect(diffPrefs.wsMode).toBe("ignore_all");
    setIgnoreWs(false);
    expect(diffPrefs.wsMode).toBe("all");
    expect(diffPrefs.ignoreWs).toBe(false);
  });
});

describe("context lines pref", () => {
  it("defaults to 3 with nothing stored", () => {
    expect(readContextLinesPref()).toBe(3);
  });

  it("round-trips stored values and rejects garbled ones", () => {
    setContextLines(10);
    expect(diffPrefs.contextLines).toBe(10);
    expect(readContextLinesPref()).toBe(10);

    localStorage.setItem("mygitui.diff.context-lines", JSON.stringify("five"));
    expect(readContextLinesPref()).toBe(3);
    localStorage.setItem("mygitui.diff.context-lines", JSON.stringify(-1));
    expect(readContextLinesPref()).toBe(3);
    localStorage.setItem("mygitui.diff.context-lines", JSON.stringify(0));
    expect(readContextLinesPref()).toBe(0);
  });

  it("clamps writes into [0, ALL_CONTEXT_LINES] and round-trips All", () => {
    setContextLines(ALL_CONTEXT_LINES + 1);
    expect(diffPrefs.contextLines).toBe(ALL_CONTEXT_LINES);
    expect(readContextLinesPref()).toBe(ALL_CONTEXT_LINES);
    setContextLines(500);
    expect(diffPrefs.contextLines).toBe(500);
    setContextLines(-3);
    expect(diffPrefs.contextLines).toBe(0);
  });
});
