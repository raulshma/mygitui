/**
 * Keyboard-shortcut engine (M4 F2) — action-id → key-combo bindings with
 * user overrides.
 *
 * Pure pieces (combo parsing/canonicalization, event matching, conflict
 * detection, override persistence) live here as dependency-free functions so
 * they unit-test without a DOM; `startKeybinds()` wires the single capture-
 * phase `window` keydown listener that maps events to command ids.
 *
 * Combo strings are platform-agnostic and canonical: lowercase modifiers in
 * `ctrl` < `alt` < `shift` order, then the key (`"ctrl+shift+k"`,
 * `"ctrl+alt+arrowright"`, `"f5"`). On macOS `Cmd` plays `Ctrl`'s role: the
 * matcher normalizes `metaKey` to `ctrl` there (and accepts physical Ctrl
 * too), so one stored binding works on every platform. User overrides
 * persist to localStorage `"mygitui.keybinds"` as `{commandId: combo}`.
 *
 * Editable-target rule: while the focus is in an input/textarea/content-
 * editable, only combos carrying ctrl or alt are honored — plain letters,
 * F5, and shift-only chords (which ARE typed text: `shift+?` is the `?`
 * character) are ignored so typing is never hijacked.
 */

/** Minimal storage surface this module needs (subset of DOM `Storage`). */
export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

/** localStorage key holding user overrides (`{commandId: combo}`). */
export const KEYBINDS_STORAGE_KEY = "mygitui.keybinds";

/** Normalized platform for matcher semantics. */
export type Platform = "mac" | "pc";

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

/**
 * Default bindings, keyed by command id (the ids in `$lib/palette/commands`).
 *
 * Ctrl+K is the command palette's key (plan §12 P2: "command palette
 * (Ctrl+K) over existing commands") — it used to toggle the quick switcher,
 * which predated the palette's keybind-engine ownership; the switcher moved
 * onto the engine with Ctrl+Shift+K (§11: every shortcut documented in the
 * `?` cheatsheet and rebindable in Settings — the switcher's old
 * component-owned Ctrl+K was neither).
 */
export const DEFAULT_BINDINGS: Record<string, string> = {
  "app.palette": "ctrl+k",
  "app.quick-switcher": "ctrl+shift+k",
  "app.settings": "ctrl+comma",
  // The multi-repo dashboard (VS Code's Explorer-overview analog):
  // "O" for Overview; ctrl+shift+o was unbound across the registry.
  "overview.toggle": "ctrl+shift+o",
  // Machine files (ADR 0011): dual-pane file manager. F5 copy-to-other
  // pane stays pane-local (repo.refresh owns F5 globally; the capture
  // handler preempts it inside a machine pane, see startKeybinds).
  "machine.toggle": "ctrl+shift+m",
  "machine.rename": "f2",
  "machine.preview": "f3",
  "machine.edit": "f4",
  "machine.move-to-other": "f6",
  "machine.new-folder": "f7",
  "machine.delete": "delete",
  "repo.refresh": "f5",
  "tab.next": "ctrl+alt+arrowright",
  "tab.prev": "ctrl+alt+arrowleft",
  "panel.focus-status": "ctrl+1",
  "panel.focus-branches": "ctrl+2",
  "panel.focus-remotes": "ctrl+3",
  "panel.focus-stashes": "ctrl+4",
  "panel.focus-worktrees": "ctrl+5",
  "panel.focus-reflog": "ctrl+6",
  "panel.focus-undo": "ctrl+7",
  "panel.focus-files": "ctrl+8",
  // The repository search panel mirrors VS Code's Ctrl+Shift+F.
  "panel.focus-search": "ctrl+shift+f",
  // Terminal/History sit outside the 1–8 sidebar numbering (their slots
  // mirror PANEL_SHORTCUTS in $lib/palette/commands). The floating
  // assistant (not a layout panel — ADR 0012) takes Ctrl+Alt+A.
  "panel.focus-terminal": "ctrl+9",
  "panel.focus-history": "ctrl+0",
  "assistant.toggle": "ctrl+alt+a",
  // The GitHub panel (E1): "G" for GitHub; every digit slot was taken.
  "panel.focus-forge": "ctrl+shift+g",
  "files.quick-open": "ctrl+p",
  "files.save": "ctrl+s",
  "files.markdown-view": "ctrl+shift+v",
  // Diff surface (find + hunk/file navigation). PageUp/PageDown combos:
  // modifier+arrow combos would collide with CodeMirror's default keymap
  // (Alt-Arrow moves/copies lines in the file editor), and these were all
  // unused before.
  "diff.find": "ctrl+f",
  "diff.next-hunk": "alt+pagedown",
  "diff.prev-hunk": "alt+pageup",
  "diff.next-file": "alt+shift+pagedown",
  "diff.prev-file": "alt+shift+pageup",
  "diff.first-change": "alt+home",
  // The `?` cheatsheet. Pressing ? produces `event.key === "?"` with Shift
  // held (US layouts: ? is shift+/), so comboFromEvent canonicalizes it to
  // "shift+?" — that is the matching combo string, not "shift+/".
  "help.shortcuts": "shift+?",
  // Minimal UI undo (batch B item 41). ctrl+z was free across the registry;
  // the command is EDITABLE_HONORED so it never hijacks text undo in
  // inputs/editors (see EDITABLE_HONORED below).
  "edit.undo": "ctrl+z",
};

/**
 * Commands that must NOT fire while the focus sits in an editable target,
 * even though their combos carry ctrl (the editable rule above lets ctrl
 * chords through everywhere else — diff.find/files.save hijack text fields
 * on purpose). `edit.undo` is exempted: in an input or CodeMirror editor,
 * ctrl+z keeps its native TEXT undo; the UI-undo command works everywhere
 * else (panels, trees, the shell).
 */
export const EDITABLE_EXEMPT_IDS: ReadonlySet<string> = new Set(["edit.undo"]);

// ---------------------------------------------------------------------------
// Combo parsing / canonicalization
// ---------------------------------------------------------------------------

/** Parsed combo: modifier flags plus the (normalized) base key. */
export interface ComboParts {
  ctrl: boolean;
  alt: boolean;
  shift: boolean;
  /** Lowercase base key (`"p"`, `"f5"`, `"arrowright"`, `"space"`, …). */
  key: string;
}

const MODIFIER_ALIASES: Record<string, "ctrl" | "alt" | "shift"> = {
  ctrl: "ctrl",
  control: "ctrl",
  alt: "alt",
  option: "alt",
  opt: "alt",
  shift: "shift",
  // Meta-ish names all canonicalize to ctrl (platform-agnostic storage):
  meta: "ctrl",
  cmd: "ctrl",
  command: "ctrl",
  super: "ctrl",
  win: "ctrl",
};

/** Normalizes a key token (`" "` → `"space"`, `"Esc"` → `"escape"`, …). */
export function normalizeKey(raw: string): string {
  if (raw === " ") return "space"; // trim would eat a bare space key
  const key = raw.trim().toLowerCase();
  if (key === "spacebar") return "space";
  if (key === "esc") return "escape";
  if (key === "return") return "enter";
  if (key === "del") return "delete";
  if (key === "plus") return "+";
  // `event.key` reports the comma as ","; the binding token is "comma".
  if (key === "," || key === "comma") return "comma";
  return key;
}

/** Modifier names that never appear as a combo's base key. */
export function isModifierName(key: string): boolean {
  return key in MODIFIER_ALIASES;
}

/** Builds a canonical combo string directly without intermediate allocations. */
function buildComboString(
  ctrl: boolean,
  alt: boolean,
  shift: boolean,
  key: string,
): string {
  if (!ctrl && !alt && !shift) return key;
  return `${ctrl ? "ctrl+" : ""}${alt ? "alt+" : ""}${shift ? "shift+" : ""}${key}`;
}

/** Serializes parts back to the canonical `ctrl+alt+shift+key` form. */
export function comboToString(parts: ComboParts): string {
  return buildComboString(parts.ctrl, parts.alt, parts.shift, parts.key);
}

/**
 * Parses a combo string into canonical parts, or `null` when it is not a
 * usable binding (empty, modifier-only, or an empty base key like
 * `"ctrl++"` after normalization).
 */
export function parseCombo(input: string): ComboParts | null {
  const parts: ComboParts = { ctrl: false, alt: false, shift: false, key: "" };
  let sawToken = false;
  for (const rawToken of input.split("+")) {
    const token = rawToken.trim().toLowerCase();
    if (token === "") continue;
    sawToken = true;
    const modifier = MODIFIER_ALIASES[token];
    if (modifier) {
      if (modifier === "ctrl") parts.ctrl = true;
      else if (modifier === "alt") parts.alt = true;
      else parts.shift = true;
      continue;
    }
    if (parts.key !== "") return null; // two base keys — not a combo
    parts.key = normalizeKey(token);
  }
  if (!sawToken || parts.key === "" || isModifierName(parts.key)) return null;
  if (/\s/.test(parts.key)) return null; // real key names have no spaces
  return parts;
}

/** Canonical form of a user-typed combo, or `null` when invalid. */
export function canonicalCombo(input: string): string | null {
  const parts = parseCombo(input);
  return parts === null ? null : comboToString(parts);
}

/** True when the combo carries at least one modifier (ctrl/alt/shift). */
export function hasModifier(combo: string): boolean {
  const parts = parseCombo(combo);
  return parts !== null && (parts.ctrl || parts.alt || parts.shift);
}

/**
 * True when the combo carries a real chord modifier (ctrl or alt) — one
 * that cannot come from plain typing. Shift alone does not qualify: on a
 * keyboard, shift+letter / shift+symbol IS just a typed character (`?`,
 * `!`, `A`), so such combos must stay out of the editable-target honor
 * list (see the module doc's editable rule).
 */
export function hasCtrlOrAlt(combo: string): boolean {
  const parts = parseCombo(combo);
  return parts !== null && (parts.ctrl || parts.alt);
}

/** Named keys that read better as a glyph than as their raw token. */
const KEY_GLYPHS: Record<string, string> = {
  arrowleft: "←",
  arrowright: "→",
  arrowup: "↑",
  arrowdown: "↓",
  enter: "↵",
  escape: "Esc",
  backspace: "⌫",
  delete: "Del",
  space: "Space",
  tab: "Tab",
  pageup: "PgUp",
  pagedown: "PgDn",
  home: "Home",
  end: "End",
  comma: ",",
};

function displayKey(key: string): string {
  const glyph = KEY_GLYPHS[key];
  if (glyph !== undefined) return glyph;
  return key.length === 1
    ? key.toUpperCase()
    : key.charAt(0).toUpperCase() + key.slice(1);
}

/**
 * Display form for hints: `"ctrl+shift+k"` → `"Ctrl+Shift+K"`, or `"⇧⌘K"`
 * on macOS where the matcher treats Cmd as `ctrl`. Modifier order follows
 * each platform's convention (macOS: ⌥⇧⌘, no separators).
 */
export function formatCombo(combo: string, platform: Platform = detectPlatform()): string {
  const parts = parseCombo(combo);
  if (parts === null) return combo;
  const key = displayKey(parts.key);
  if (platform === "mac") {
    return `${parts.alt ? "⌥" : ""}${parts.shift ? "⇧" : ""}${parts.ctrl ? "⌘" : ""}${key}`;
  }
  const tokens: string[] = [];
  if (parts.ctrl) tokens.push("Ctrl");
  if (parts.alt) tokens.push("Alt");
  if (parts.shift) tokens.push("Shift");
  tokens.push(key);
  return tokens.join("+");
}

/** The platform's primary modifier label, for hints built outside a combo. */
export function primaryModifierLabel(platform: Platform = detectPlatform()): string {
  return platform === "mac" ? "⌘" : "Ctrl";
}

// ---------------------------------------------------------------------------
// Event → combo matching
// ---------------------------------------------------------------------------

/** True when `name` is the platform's canonical "ctrl" for this event. */
function eventCtrl(event: KeyboardEvent, platform: Platform): boolean {
  // On mac, Cmd (metaKey) plays Ctrl's role; physical Ctrl is accepted too.
  return platform === "mac"
    ? event.metaKey || event.ctrlKey
    : event.ctrlKey;
}

/**
 * Builds the canonical combo for a keydown event, or `null` when the event
 * cannot be a binding (modifier-only key press, or meta held on non-mac
 * where it would shadow an OS shortcut).
 */
export function comboFromEvent(
  event: KeyboardEvent,
  platform: Platform,
): string | null {
  if (platform !== "mac" && event.metaKey) return null;
  const key = normalizeKey(event.key);
  if (key === "" || isModifierName(key)) return null;
  return buildComboString(
    eventCtrl(event, platform),
    event.altKey,
    event.shiftKey,
    key,
  );
}

/**
 * Matches a keydown event against `bindings` (commandId → combo). Returns
 * the first matching command id, or `null`.
 */
export function matchEvent(
  event: KeyboardEvent,
  bindings: Record<string, string>,
  platform: Platform,
): string | null {
  const combo = comboFromEvent(event, platform);
  if (combo === null) return null;
  for (const [commandId, binding] of Object.entries(bindings)) {
    if (binding === combo) return commandId;
  }
  return null;
}

/**
 * Conflict detection: groups bindings by combo and returns every combo held
 * by more than one command (the warn list for a bindings UI).
 */
export function findConflicts(
  bindings: Record<string, string>,
): Array<{ combo: string; commandIds: string[] }> {
  const byCombo = new Map<string, string[]>();
  for (const [commandId, combo] of Object.entries(bindings)) {
    const list = byCombo.get(combo) ?? [];
    list.push(commandId);
    byCombo.set(combo, list);
  }
  const conflicts: Array<{ combo: string; commandIds: string[] }> = [];
  for (const [combo, commandIds] of byCombo) {
    if (commandIds.length > 1) {
      conflicts.push({ combo, commandIds: [...commandIds].sort() });
    }
  }
  conflicts.sort((a, b) => (a.combo < b.combo ? -1 : a.combo > b.combo ? 1 : 0));
  return conflicts;
}

// ---------------------------------------------------------------------------
// Overrides persistence
// ---------------------------------------------------------------------------

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Storage the module singleton persists to (rebindable in tests). */
let storageRef: StorageLike | null = defaultStorage();

/** Parses persisted overrides JSON, dropping malformed entries. */
function parseOverrides(raw: string | null): Record<string, string> {
  if (raw === null || raw === "") return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return {};
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return {};
  }
  const overrides: Record<string, string> = {};
  for (const [id, value] of Object.entries(parsed as Record<string, unknown>)) {
    if (typeof id !== "string" || id === "" || typeof value !== "string") continue;
    const canonical = canonicalCombo(value);
    if (canonical === null) continue; // drop malformed entries
    overrides[id] = canonical;
  }
  return overrides;
}

/** Loads user overrides (invalid JSON / entries are dropped silently). */
export function loadOverrides(storage: StorageLike | null = storageRef): Record<string, string> {
  if (storage === null) return {};
  try {
    return parseOverrides(storage.getItem(KEYBINDS_STORAGE_KEY));
  } catch {
    return {};
  }
}

/** Persists user overrides (storage failures are swallowed). */
export function saveOverrides(
  overrides: Record<string, string>,
  storage: StorageLike | null = storageRef,
): void {
  if (storage === null) return;
  try {
    storage.setItem(KEYBINDS_STORAGE_KEY, JSON.stringify(overrides));
  } catch {
    // Storage may be full or unavailable; bindings stay in memory.
  }
}

/** Default bindings merged with user overrides (overrides win). */
export function effectiveBindings(overrides: Record<string, string>): Record<string, string> {
  return { ...DEFAULT_BINDINGS, ...overrides };
}

// ---------------------------------------------------------------------------
// Module singleton (live bindings + listener)
// ---------------------------------------------------------------------------

let overrides: Record<string, string> = loadOverrides();
/** Cached merged bindings (defaults + overrides); invalidated on mutation. */
let cachedEffective: Record<string, string> | null = null;
/** Reverse lookup combo → commandId (first-entry precedence); invalidated on mutation. */
let comboToCommand: Map<string, string> | null = null;
/** Cached detected platform (avoiding UA regex per hint / keydown). */
let detectedPlatform: Platform | null = null;

function invalidateBindingCache(): void {
  cachedEffective = null;
  comboToCommand = null;
}

function ensureEffective(): Record<string, string> {
  if (cachedEffective === null) {
    cachedEffective = effectiveBindings(overrides);
  }
  return cachedEffective;
}

function ensureComboToCommand(): Map<string, string> {
  if (comboToCommand === null) {
    const bindings = ensureEffective();
    const map = new Map<string, string>();
    for (const [commandId, combo] of Object.entries(bindings)) {
      // First-entry precedence matches matchEvent's Object.entries scan.
      if (!map.has(combo)) map.set(combo, commandId);
    }
    comboToCommand = map;
  }
  return comboToCommand;
}

/** User overrides currently in memory (what `setBinding` et al. mutate). */
export function getOverrides(): Record<string, string> {
  return { ...overrides };
}

/** Effective bindings right now (defaults + in-memory overrides). */
export function currentBindings(): Record<string, string> {
  return { ...ensureEffective() };
}

/** The effective combo for `commandId`, or `null` when unbound. */
export function getBinding(commandId: string): string | null {
  const bindings = ensureEffective();
  return Object.prototype.hasOwnProperty.call(bindings, commandId)
    ? bindings[commandId]!
    : null;
}

/**
 * Sets (or changes) a command's binding, persists the override and returns
 * the canonical combo. `null` return means the combo was invalid.
 */
export function setBinding(commandId: string, combo: string): string | null {
  const canonical = canonicalCombo(combo);
  if (canonical === null) return null;
  // An override equal to the default is redundant — drop it instead.
  if (DEFAULT_BINDINGS[commandId] === canonical) {
    if (commandId in overrides) {
      const next = { ...overrides };
      delete next[commandId];
      overrides = next;
    }
  } else {
    overrides = { ...overrides, [commandId]: canonical };
  }
  invalidateBindingCache();
  saveOverrides(overrides);
  return canonical;
}

/** Clears one command's override (falls back to its default). */
export function clearBinding(commandId: string): void {
  if (!(commandId in overrides)) return;
  const next = { ...overrides };
  delete next[commandId];
  overrides = next;
  invalidateBindingCache();
  saveOverrides(overrides);
}

/** Clears every override (all commands back to defaults). */
export function resetBindings(): void {
  overrides = {};
  invalidateBindingCache();
  saveOverrides(overrides);
}

/** Detects the matcher platform from the user agent (mac → "mac"), cached. */
export function detectPlatform(): Platform {
  if (detectedPlatform !== null) return detectedPlatform;
  try {
    const ua = globalThis.navigator?.userAgent ?? "";
    detectedPlatform = /mac|iphone|ipad|ipod/i.test(ua) ? "mac" : "pc";
  } catch {
    detectedPlatform = "pc";
  }
  return detectedPlatform;
}

/** True when the focus sits in an editable field (see module doc). */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return (
    target.tagName === "INPUT" ||
    target.tagName === "TEXTAREA" ||
    target.tagName === "SELECT" ||
    target.isContentEditable === true
  );
}

let cleanup: (() => void) | null = null;

// -- capture mode (rebind UIs) -------------------------------------------------
//
// A click-to-capture control (the Settings keybind editor) needs first crack
// at raw keydowns: the global matcher would otherwise swallow every
// already-bound combo in its window capture-phase listener before the
// capture button ever saw the event. While a sink is installed the listener
// hands each event to it and runs no global action; the sink decides what to
// swallow (preventDefault/stopPropagation) and when to end the capture.

/** The active capture sink, or `null` when the engine matches normally. */
let captureSink: ((event: KeyboardEvent) => void) | null = null;

/**
 * Routes every non-repeat keydown the listener sees to `sink` instead of
 * matching bindings, until {@link endKeyCapture}. One sink at a time (the
 * last install wins — only the Settings editor uses this).
 */
export function beginKeyCapture(sink: (event: KeyboardEvent) => void): void {
  captureSink = sink;
}

/** Ends capture mode; the matcher behaves normally again. */
export function endKeyCapture(): void {
  captureSink = null;
}

/**
 * Installs the global keydown listener (capture phase, on `window`): matches
 * every event against the current bindings and invokes `onAction(commandId)`
 * for hits, swallowing the event (`preventDefault` + `stopPropagation`) so
 * shortcuts never leak into inputs. Idempotent — a second call attaches
 * nothing and returns a no-op cleanup. The returned function detaches.
 */
export function startKeybinds(onAction: (commandId: string) => void): () => void {
  if (cleanup !== null) return () => {};
  const platform = detectPlatform();
  const handler = (event: KeyboardEvent): void => {
    // Auto-repeat must not re-fire the bound action: holding a key repeats
    // keydown ~30×/s, which would flip-flop toggle targets (the palette)
    // every frame and enqueue duplicate fetch/pull/push network ops.
    if (event.repeat) return;
    if (captureSink !== null) {
      // A capture control owns the keyboard (keybind editor): it gets the
      // raw event and decides what to swallow; no global action fires.
      captureSink(event);
      return;
    }
    if (platform !== "mac" && event.metaKey) return;
    const ctrl = eventCtrl(event, platform);
    const alt = event.altKey;
    const editable = isEditableTarget(event.target);
    // Editable-target rule: skip plain / shift-only typing before normalizing
    // the key or allocating a combo string.
    if (editable && !ctrl && !alt) return;
    const key = normalizeKey(event.key);
    if (key === "" || isModifierName(key)) return;
    // Machine-files pane scope (ADR 0011): inside a machine pane, F5
    // means "copy to other pane", not the global repo.refresh. Panes
    // only mount while the screen is active, so the data attribute is
    // the scope signal (this module stays dependency-free).
    if (
      key === "f5" &&
      !ctrl &&
      !alt &&
      !event.shiftKey &&
      (event.target as HTMLElement | null)?.closest?.("[data-machine-pane]") != null
    ) {
      event.preventDefault();
      event.stopPropagation();
      // Document-level dispatch matches emitUiEvent's transport (the
      // typed bus in palette/events.ts); this module stays
      // dependency-free, so it cannot import the emitter.
      document.dispatchEvent(
        new CustomEvent("machine-pane-action", { detail: { action: "copy-to-other" } }),
      );
      return;
    }
    const combo = buildComboString(ctrl, alt, event.shiftKey, key);
    const commandId = ensureComboToCommand().get(combo) ?? null;
    if (commandId === null) return;
    // An exempt command never hijacks an editable target (see the doc on
    // EDITABLE_EXEMPT_IDS): match first (so overrides still register), then
    // bow out without swallowing the event.
    if (editable && EDITABLE_EXEMPT_IDS.has(commandId)) return;
    event.preventDefault();
    event.stopPropagation();
    onAction(commandId);
  };
  window.addEventListener("keydown", handler, true);
  cleanup = () => {
    window.removeEventListener("keydown", handler, true);
    cleanup = null;
  };
  return cleanup;
}

/**
 * Test helper: points the singleton at `storage` (`null` = in-memory only),
 * drops in-memory overrides, invalidates cached lookup tables/platform and
 * detaches any installed listener.
 */
export function __resetKeybindsForTests(storage: StorageLike | null = null): void {
  cleanup?.();
  cleanup = null;
  storageRef = storage;
  overrides = {};
  invalidateBindingCache();
  detectedPlatform = null;
}
