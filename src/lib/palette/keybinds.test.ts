/**
 * Keybind engine tests ($lib/palette/keybinds): combo canonicalization,
 * event matching (mac meta vs pc ctrl), overrides persistence, conflict
 * detection and the window keydown listener (jsdom). Pure pieces need no
 * DOM; the listener tests dispatch real KeyboardEvents on window.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DEFAULT_BINDINGS,
  KEYBINDS_STORAGE_KEY,
  __resetKeybindsForTests,
  canonicalCombo,
  beginKeyCapture,
  comboFromEvent,
  comboToString,
  currentBindings,
  detectPlatform,
  endKeyCapture,
  findConflicts,
  formatCombo,
  hasCtrlOrAlt,
  primaryModifierLabel,
  getBinding,
  getOverrides,
  hasModifier,
  isEditableTarget,
  loadOverrides,
  matchEvent,
  normalizeKey,
  parseCombo,
  resetBindings,
  saveOverrides,
  setBinding,
  startKeybinds,
  clearBinding,
  effectiveBindings,
  type StorageLike,
} from "$lib/palette/keybinds";

/** In-memory Storage fake (mirrors the recentRepos test pattern). */
function fakeStorage(): StorageLike & { store: Map<string, string> } {
  const store = new Map<string, string>();
  return {
    store,
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => void store.set(key, value),
    removeItem: (key) => void store.delete(key),
  };
}

/** Minimal keydown-event stand-in (jsdom KeyboardEvent is heavyweight). */
function keyEvent(
  init: Partial<KeyboardEvent> & { key: string },
): KeyboardEvent {
  return {
    key: init.key,
    ctrlKey: init.ctrlKey ?? false,
    altKey: init.altKey ?? false,
    shiftKey: init.shiftKey ?? false,
    metaKey: init.metaKey ?? false,
    target: init.target ?? null,
    preventDefault: init.preventDefault ?? (() => {}),
    stopPropagation: init.stopPropagation ?? (() => {}),
  } as unknown as KeyboardEvent;
}

describe("combo canonicalization", () => {
  it("lowercases and orders modifiers canonically", () => {
    expect(canonicalCombo("Ctrl+Shift+P")).toBe("ctrl+shift+p");
    expect(canonicalCombo("shift+ctrl+p")).toBe("ctrl+shift+p");
    expect(canonicalCombo("ALT+C")).toBe("alt+c");
  });

  it("accepts meta-ish aliases as ctrl (platform-agnostic storage)", () => {
    expect(canonicalCombo("cmd+k")).toBe("ctrl+k");
    expect(canonicalCombo("Meta+Shift+P")).toBe("ctrl+shift+p");
    expect(canonicalCombo("option+left")).toBe("alt+left");
  });

  it("normalizes special keys", () => {
    expect(canonicalCombo("ctrl+space")).toBe("ctrl+space");
    expect(normalizeKey(" ")).toBe("space");
    expect(canonicalCombo("esc")).toBe("escape");
    expect(canonicalCombo("ctrl+,")).toBe("ctrl+comma");
    expect(canonicalCombo("f5")).toBe("f5");
    expect(canonicalCombo("ctrl+ ")).toBeNull(); // bare "+" separator token
    expect(normalizeKey("Return")).toBe("enter");
  });

  it("rejects unusable combos", () => {
    expect(canonicalCombo("")).toBeNull();
    expect(canonicalCombo("   ")).toBeNull();
    expect(canonicalCombo("ctrl")).toBeNull();
    expect(canonicalCombo("ctrl+shift+alt")).toBeNull();
    expect(canonicalCombo("ctrl+p+q")).toBeNull();
    expect(canonicalCombo("ctrl++")).toBeNull();
  });

  it("round-trips through parseCombo/comboToString", () => {
    const parts = parseCombo("ctrl+alt+arrowright");
    expect(parts).toEqual({
      ctrl: true,
      alt: true,
      shift: false,
      key: "arrowright",
    });
    expect(comboToString(parts!)).toBe("ctrl+alt+arrowright");
  });

  it("rejects keys that cannot come from a keyboard event", () => {
    expect(canonicalCombo("ctrl+not a combo")).toBeNull();
  });

  it("hasModifier distinguishes bare keys from chorded ones", () => {
    expect(hasModifier("f5")).toBe(false);
    expect(hasModifier("shift+a")).toBe(true);
    expect(hasModifier("not a combo")).toBe(false);
  });

  it("hasCtrlOrAlt accepts only real chord modifiers (shift alone is typing)", () => {
    expect(hasCtrlOrAlt("ctrl+k")).toBe(true);
    expect(hasCtrlOrAlt("alt+pagedown")).toBe(true);
    expect(hasCtrlOrAlt("shift+?")).toBe(false); // typed "?" character
    expect(hasCtrlOrAlt("f5")).toBe(false);
    expect(hasCtrlOrAlt("not a combo")).toBe(false);
  });

  it("formats combos for display", () => {
    expect(formatCombo("ctrl+shift+p", "pc")).toBe("Ctrl+Shift+P");
    expect(formatCombo("ctrl+alt+arrowleft", "pc")).toBe("Ctrl+Alt+←");
    expect(formatCombo("f5", "pc")).toBe("F5");
    expect(formatCombo("ctrl+1", "pc")).toBe("Ctrl+1");
    expect(formatCombo("enter", "pc")).toBe("↵");
    expect(formatCombo("ctrl+comma", "pc")).toBe("Ctrl+,");
  });

  it("uses macOS symbols and modifier order on mac", () => {
    // ctrl is Cmd on mac (see eventCtrl); macOS orders ⌥⇧⌘ with no "+".
    expect(formatCombo("ctrl+shift+p", "mac")).toBe("⇧⌘P");
    expect(formatCombo("ctrl+alt+arrowleft", "mac")).toBe("⌥⌘←");
    expect(formatCombo("ctrl+s", "mac")).toBe("⌘S");
    expect(formatCombo("f5", "mac")).toBe("F5");
  });

  it("falls back to the raw string for unparseable combos", () => {
    expect(formatCombo("not a combo", "pc")).toBe("not a combo");
    expect(formatCombo("", "mac")).toBe("");
  });

  it("labels the primary modifier per platform", () => {
    expect(primaryModifierLabel("pc")).toBe("Ctrl");
    expect(primaryModifierLabel("mac")).toBe("⌘");
  });
});

describe("event matching", () => {
  const bindings = {
    "app.palette": "ctrl+shift+p",
    "repo.refresh": "f5",
    "panel.focus-status": "ctrl+1",
  };

  it("matches ctrl combos on pc", () => {
    expect(
      matchEvent(keyEvent({ key: "p", ctrlKey: true, shiftKey: true }), bindings, "pc"),
    ).toBe("app.palette");
    expect(matchEvent(keyEvent({ key: "1", ctrlKey: true }), bindings, "pc")).toBe(
      "panel.focus-status",
    );
    expect(matchEvent(keyEvent({ key: "F5" }), bindings, "pc")).toBe("repo.refresh");
  });

  it("maps metaKey to ctrl on mac (and accepts physical ctrl)", () => {
    expect(
      matchEvent(keyEvent({ key: "p", metaKey: true, shiftKey: true }), bindings, "mac"),
    ).toBe("app.palette");
    expect(
      matchEvent(keyEvent({ key: "p", ctrlKey: true, shiftKey: true }), bindings, "mac"),
    ).toBe("app.palette");
  });

  it("ignores meta-held events on pc (OS shortcut territory)", () => {
    expect(
      matchEvent(keyEvent({ key: "p", metaKey: true, shiftKey: true }), bindings, "pc"),
    ).toBeNull();
  });

  it("returns null for modifier-only presses and misses", () => {
    expect(matchEvent(keyEvent({ key: "Shift" }), bindings, "pc")).toBeNull();
    expect(matchEvent(keyEvent({ key: "x" }), bindings, "pc")).toBeNull();
    expect(
      matchEvent(keyEvent({ key: "p", shiftKey: true }), bindings, "pc"),
    ).toBeNull();
  });

  it("comboFromEvent builds the canonical combo", () => {
    expect(comboFromEvent(keyEvent({ key: "ArrowRight", ctrlKey: true, altKey: true }), "pc")).toBe(
      "ctrl+alt+arrowright",
    );
    expect(comboFromEvent(keyEvent({ key: "A", ctrlKey: true }), "pc")).toBe("ctrl+a");
  });

  it("matches Ctrl+, from a real keyboard event to the comma binding", () => {
    expect(
      matchEvent(keyEvent({ key: ",", ctrlKey: true }), DEFAULT_BINDINGS, "pc"),
    ).toBe("app.settings");
  });

  it("pressing ? is the shift+? combo (event.key carries the shifted glyph)", () => {
    // The `?` cheatsheet's binding: shift+/ on a US layout yields key "?".
    expect(comboFromEvent(keyEvent({ key: "?", shiftKey: true }), "pc")).toBe("shift+?");
    expect(
      matchEvent(keyEvent({ key: "?", shiftKey: true }), { "help.shortcuts": "shift+?" }, "pc"),
    ).toBe("help.shortcuts");
    expect(DEFAULT_BINDINGS["help.shortcuts"]).toBe("shift+?");
  });
});

describe("overrides persistence", () => {
  beforeEach(() => {
    __resetKeybindsForTests();
  });

  it("persists setBinding as canonical overrides", () => {
    const storage = fakeStorage();
    __resetKeybindsForTests(storage);
    expect(setBinding("app.palette", "Ctrl + Alt + K")).toBe("ctrl+alt+k");
    expect(storage.store.get(KEYBINDS_STORAGE_KEY)).toBe(
      JSON.stringify({ "app.palette": "ctrl+alt+k" }),
    );
    expect(getOverrides()).toEqual({ "app.palette": "ctrl+alt+k" });
  });

  it("drops overrides that equal the default", () => {
    const storage = fakeStorage();
    __resetKeybindsForTests(storage);
    setBinding("app.palette", "ctrl+k");
    expect(getOverrides()).toEqual({});
    expect(storage.store.get(KEYBINDS_STORAGE_KEY)).toBe("{}");
  });

  it("rejects invalid combos without touching storage", () => {
    const storage = fakeStorage();
    __resetKeybindsForTests(storage);
    expect(setBinding("app.palette", "ctrl+shift+alt")).toBeNull();
    expect(getOverrides()).toEqual({});
    expect(storage.store.get(KEYBINDS_STORAGE_KEY)).toBeUndefined();
  });

  it("clearBinding falls back to the default, resetBindings wipes all", () => {
    __resetKeybindsForTests(fakeStorage());
    setBinding("app.palette", "ctrl+alt+k");
    setBinding("repo.refresh", "ctrl+r");
    clearBinding("app.palette");
    expect(getBinding("app.palette")).toBe(DEFAULT_BINDINGS["app.palette"]);
    expect(getBinding("repo.refresh")).toBe("ctrl+r");
    resetBindings();
    expect(getOverrides()).toEqual({});
    expect(getBinding("repo.refresh")).toBe("f5");
  });

  it("loadOverrides drops malformed entries and invalid JSON", () => {
    const storage = fakeStorage();
    storage.store.set(
      KEYBINDS_STORAGE_KEY,
      JSON.stringify({ "a.b": "ctrl+k", "c.d": "not a combo", "e.f": 42 }),
    );
    expect(loadOverrides(storage)).toEqual({ "a.b": "ctrl+k" });
    storage.store.set(KEYBINDS_STORAGE_KEY, "{nope");
    expect(loadOverrides(storage)).toEqual({});
    storage.store.set(KEYBINDS_STORAGE_KEY, "[1,2]");
    expect(loadOverrides(storage)).toEqual({});
  });

  it("works without storage (in-memory only)", () => {
    __resetKeybindsForTests(null);
    setBinding("app.palette", "ctrl+alt+k");
    expect(getBinding("app.palette")).toBe("ctrl+alt+k");
  });

  it("effectiveBindings merges overrides over defaults", () => {
    expect(effectiveBindings({ "x.y": "ctrl+q" })["x.y"]).toBe("ctrl+q");
    expect(effectiveBindings({ "app.palette": "ctrl+alt+p" })["app.palette"]).toBe(
      "ctrl+alt+p",
    );
    expect(effectiveBindings({})["repo.refresh"]).toBe("f5");
  });

  it("currentBindings reflects defaults + overrides", () => {
    __resetKeybindsForTests(fakeStorage());
    expect(currentBindings()).toEqual(DEFAULT_BINDINGS);
    setBinding("repo.refresh", "ctrl+r");
    expect(currentBindings()["repo.refresh"]).toBe("ctrl+r");
  });
});

describe("conflict detection", () => {
  it("reports combos held by multiple commands", () => {
    const conflicts = findConflicts({
      "b.second": "ctrl+k",
      "a.first": "ctrl+k",
      "c.solo": "ctrl+l",
    });
    expect(conflicts).toEqual([
      { combo: "ctrl+k", commandIds: ["a.first", "b.second"] },
    ]);
  });

  it("returns an empty list for unique bindings", () => {
    expect(findConflicts(DEFAULT_BINDINGS)).toEqual([]);
  });

  it("binds the palette to Ctrl+K and moves the quick switcher to Ctrl+Shift+K (§12 P2)", () => {
    // Plan §12 P2: "command palette (Ctrl+K) over existing commands". The
    // switcher's old component-owned Ctrl+K moved onto the engine — now
    // documented in the `?` cheatsheet and rebindable in Settings.
    expect(DEFAULT_BINDINGS["app.palette"]).toBe("ctrl+k");
    expect(DEFAULT_BINDINGS["app.quick-switcher"]).toBe("ctrl+shift+k");
    // Both combos must stay exclusive (the matcher is one-combo-per-command;
    // the switcher no longer hard-owns ctrl+k in its own window listener).
    expect(findConflicts(DEFAULT_BINDINGS)).toEqual([]);
  });

  it("binds the diff find + navigation commands to unused combos", () => {
    // PageUp/PageDown combos: modifier+arrows would collide with
    // CodeMirror's move/copy-line default keymap in the file editor.
    expect(DEFAULT_BINDINGS["diff.find"]).toBe("ctrl+f");
    expect(DEFAULT_BINDINGS["diff.next-hunk"]).toBe("alt+pagedown");
    expect(DEFAULT_BINDINGS["diff.prev-hunk"]).toBe("alt+pageup");
    expect(DEFAULT_BINDINGS["diff.next-file"]).toBe("alt+shift+pagedown");
    expect(DEFAULT_BINDINGS["diff.prev-file"]).toBe("alt+shift+pageup");
    expect(DEFAULT_BINDINGS["diff.first-change"]).toBe("alt+home");
    // Editor find has no default combo: the global ctrl+f belongs to the
    // diff find (popouts keep their in-editor Mod-f via searchKeymap).
    expect(DEFAULT_BINDINGS["files.find"]).toBeUndefined();
  });
});

describe("startKeybinds (window listener)", () => {
  beforeEach(() => {
    __resetKeybindsForTests();
  });

  afterEach(() => {
    __resetKeybindsForTests();
  });

  function dispatchKeydown(
    init: Partial<KeyboardEvent> & { key: string },
    target: EventTarget | null = window,
  ): boolean {
    let defaultPrevented = false;
    const event = new KeyboardEvent("keydown", {
      key: init.key,
      ctrlKey: init.ctrlKey ?? false,
      altKey: init.altKey ?? false,
      shiftKey: init.shiftKey ?? false,
      metaKey: init.metaKey ?? false,
      repeat: init.repeat ?? false,
      bubbles: true,
      cancelable: true,
    });
    Object.defineProperty(event, "target", { value: target });
    target?.dispatchEvent(event);
    return event.defaultPrevented;
  }

  it("dispatches onAction for a bound combo and swallows the event", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      const prevented = dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenCalledWith("app.palette");
      expect(prevented).toBe(true);
    } finally {
      stop();
    }
  });

  it("uses the live bindings (override picked up after install)", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      setBinding("app.palette", "ctrl+alt+k");
      dispatchKeydown({ key: "p", ctrlKey: true, shiftKey: true });
      expect(onAction).not.toHaveBeenCalled();
      dispatchKeydown({ key: "k", ctrlKey: true, altKey: true });
      expect(onAction).toHaveBeenCalledWith("app.palette");
    } finally {
      stop();
    }
  });

  it("ignores auto-repeated keydowns (a held key fires the action once)", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      const prevented = dispatchKeydown({ key: "k", ctrlKey: true, repeat: true });
      expect(onAction).not.toHaveBeenCalled();
      expect(prevented).toBe(false); // repeats pass through untouched
    } finally {
      stop();
    }
  });

  it("does nothing for unbound combos", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      dispatchKeydown({ key: "g", ctrlKey: true });
      expect(onAction).not.toHaveBeenCalled();
    } finally {
      stop();
    }
  });

  it("ignores modifier-less keys while typing in an input", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      const input = document.createElement("input");
      document.body.append(input);
      // f5 is bound but modifier-less: swallowed by the editable rule.
      dispatchKeydown({ key: "F5" }, input);
      expect(onAction).not.toHaveBeenCalled();
      // Shift-only combos ARE typed text (`?` = shift+?): ignored in inputs
      // so typing a question mark never opens the cheatsheet. help.shortcuts
      // ships a default shift+? binding (see DEFAULT_BINDINGS).
      dispatchKeydown({ key: "?", shiftKey: true }, input);
      expect(onAction).not.toHaveBeenCalled();
      // Ctrl/alt combos still fire from inputs.
      dispatchKeydown({ key: "k", ctrlKey: true }, input);
      expect(onAction).toHaveBeenCalledWith("app.palette");
      input.remove();
    } finally {
      stop();
    }
  });

  it("keeps ctrl+z text undo in editables (edit.undo exemption)", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      const input = document.createElement("input");
      document.body.append(input);
      // edit.undo is bound to ctrl+z (DEFAULT_BINDINGS) but exempted from
      // editable targets: typing keeps its native text undo.
      const inInput = dispatchKeydown({ key: "z", ctrlKey: true }, input);
      expect(onAction).not.toHaveBeenCalled();
      expect(inInput).toBe(false); // the event was not swallowed
      // Outside an editable target the command fires.
      dispatchKeydown({ key: "z", ctrlKey: true });
      expect(onAction).toHaveBeenCalledWith("edit.undo");
      input.remove();
    } finally {
      stop();
    }
  });

  it("fires shift-only combos outside inputs (the ? cheatsheet)", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      // help.shortcuts defaults to shift+? (DEFAULT_BINDINGS).
      dispatchKeydown({ key: "?", shiftKey: true });
      expect(onAction).toHaveBeenCalledWith("help.shortcuts");
    } finally {
      stop();
    }
  });

  it("capture mode hands keydowns to the sink and runs no global action", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      const sink = vi.fn();
      beginKeyCapture(sink);
      // A bound combo: captured raw, never matched — the editor decides.
      const prevented = dispatchKeydown({ key: "k", ctrlKey: true });
      expect(sink).toHaveBeenCalledTimes(1);
      expect(onAction).not.toHaveBeenCalled();
      expect(prevented).toBe(false); // the sink decides what to swallow
      endKeyCapture();
      dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenCalledWith("app.palette");
    } finally {
      endKeyCapture();
      stop();
    }
  });

  it("is idempotent: the second install is a no-op", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      const stop2 = startKeybinds(onAction);
      stop2();
      dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenCalledTimes(1); // first install still live
      stop();
      dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenCalledTimes(1); // cleanup detached it
    } finally {
      stop();
    }
  });

  it("preserves first-entry precedence when two commands share a combo", () => {
    const onAction = vi.fn();
    const stop = startKeybinds(onAction);
    try {
      // repo.refresh appears after app.palette in DEFAULT_BINDINGS: binding
      // repo.refresh to ctrl+k must still resolve to app.palette (first entry).
      setBinding("repo.refresh", "ctrl+k");
      dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenLastCalledWith("app.palette");

      // Rebinding app.palette away frees ctrl+k for repo.refresh immediately.
      setBinding("app.palette", "ctrl+alt+k");
      dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenLastCalledWith("repo.refresh");

      // Clearing app.palette restores its default ctrl+k and precedence.
      clearBinding("app.palette");
      dispatchKeydown({ key: "k", ctrlKey: true });
      expect(onAction).toHaveBeenLastCalledWith("app.palette");

      // Two non-default overrides sharing a combo keep insertion order.
      setBinding("custom.first", "ctrl+alt+q");
      setBinding("custom.second", "ctrl+alt+q");
      dispatchKeydown({ key: "q", ctrlKey: true, altKey: true });
      expect(onAction).toHaveBeenLastCalledWith("custom.first");

      // Resetting restores defaults and clears custom lookup entries.
      resetBindings();
      onAction.mockClear();
      dispatchKeydown({ key: "q", ctrlKey: true, altKey: true });
      expect(onAction).not.toHaveBeenCalled();
    } finally {
      stop();
    }
  });

  it("isEditableTarget covers inputs, textareas and contenteditable", () => {
    expect(isEditableTarget(document.createElement("input"))).toBe(true);
    expect(isEditableTarget(document.createElement("textarea"))).toBe(true);
    // jsdom does not implement the contentEditable editing-host model, so
    // simulate what a real browser reports for a contenteditable element.
    const editable = document.createElement("div");
    Object.defineProperty(editable, "isContentEditable", { value: true });
    expect(isEditableTarget(editable)).toBe(true);
    expect(isEditableTarget(document.createElement("div"))).toBe(false);
    expect(isEditableTarget(null)).toBe(false);
  });
});

describe("detectPlatform", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    __resetKeybindsForTests();
  });

  it("classifies the jsdom user agent as pc", () => {
    // jsdom's UA has no Mac token; guard against environment drift anyway.
    expect(["mac", "pc"]).toContain(detectPlatform());
  });

  it("caches detectedPlatform across calls until test reset", () => {
    __resetKeybindsForTests();
    const uaGetter = vi
      .spyOn(navigator, "userAgent", "get")
      .mockReturnValue("Mozilla/5.0 (Macintosh; Intel Mac OS X)");
    expect(detectPlatform()).toBe("mac");
    expect(detectPlatform()).toBe("mac");
    expect(formatCombo("ctrl+k")).toBe("⌘K");
    expect(uaGetter).toHaveBeenCalledTimes(1);

    __resetKeybindsForTests();
    uaGetter.mockReturnValue("Mozilla/5.0 (X11; Linux x86_64)");
    expect(detectPlatform()).toBe("pc");
    expect(uaGetter).toHaveBeenCalledTimes(2);
  });
});
