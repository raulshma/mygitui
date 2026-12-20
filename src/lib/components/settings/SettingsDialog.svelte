<script lang="ts">
  /**
   * Settings dialog — the single hub for every app-wide preference.
   *
   * The content is data-driven: a static {@link SECTIONS} registry describes
   * every setting as a typed row (toggle / segmented / number / action /
   * custom), each wiring its OWN owning store — nothing is duplicated or
   * re-persisted here. The view renders rows generically, which buys:
   *
   * - **Search** (header field) across every section (title + description +
   *   keywords) with grouped results — the fastest path to "where is X?".
   * - **Keyboard navigation**: `/` or Ctrl/Cmd+F focuses the search field,
   *   ArrowUp/ArrowDown/Home/End walk the section nav, Escape clears the
   *   search first and closes the dialog second.
   * - **Full-row toggles**: clicking anywhere on a switch row flips it.
   *
   * Related dialogs (appearance customizer, AI settings, About) open through
   * the typed UI bus / hosts while this dialog stays open; it renders in the
   * `z-40` band (overlay + content) so those spawned dialogs always stack
   * above it regardless of which portal mounted first.
   *
   * The Advanced section remains the escape hatch: a read-only inspector of
   * the `mygitui.*` localStorage keys with copy-diagnostics, a keybind
   * reset, and a confirmed danger reset that clears those keys (the global
   * settings re-default immediately; the other stores re-read on next
   * launch).
   *
   * Stores arrive as props so tests can inject instances (the
   * CustomAppsSection pattern); production uses the singletons.
   */
  import { onMount, untrack } from "svelte";
  import { getVersion } from "@tauri-apps/api/app";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import { Slider } from "$lib/components/ui/slider/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Kbd } from "$lib/components/ui/kbd/index.js";
  import * as Collapsible from "$lib/components/ui/collapsible/index.js";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import CustomAppsSection from "$lib/components/openWith/CustomAppsSection.svelte";
  import AiSettingsSection from "$lib/components/ai/AiSettingsSection.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { toast } from "$lib/toast";
  import { t } from "$lib/i18n";
  import {
    appSettings,
    APP_SETTINGS_DEFAULTS,
    APP_SETTINGS_KEY,
    AppSettingsStore,
    AUTOFETCH_MINUTES_MAX,
    HISTORY_COMMIT_LIMIT_MAX,
    HISTORY_COMMIT_LIMIT_MIN,
    parseAppSettings,
    TERMINAL_FONT_MAX,
    TERMINAL_FONT_MIN,
  } from "$lib/state/appSettings.svelte";
  import {
    getThemePreference,
    setThemePreference,
    THEME_PREFERENCE_EVENT,
    type ThemePreference,
  } from "$lib/theme";
  import { isTauri } from "$lib/entry/dragdrop";
import { isTauriAndroid } from "$lib/android/background";
  import { updater } from "$lib/stores/updater.svelte";
  import { autofetch } from "$lib/stores/autofetch.svelte";
  import { forgeStore } from "$lib/stores/forge.svelte";
  import {
    forgeHosts,
    perfConfigGet,
    perfConfigSet,
    perfRelaunch,
    perfTrimMemory,
    type GpuMode,
    type PerformanceConfig,
    type PerformanceStatePayload,
  } from "$lib/ipc/client";
  import { customApps, type CustomAppsStore } from "$lib/openwith/customApps.svelte";
  import {
    terminalThemePref,
    type TerminalThemePreference,
  } from "$lib/terminal/terminalThemes.svelte";
  import { readDiffModePref, writeDiffModePref } from "$lib/diff/modePref";
  import { readWrapPref, writeWrapPref } from "$lib/diff/wrapPref";
  import { editorPrefs } from "$lib/components/files/editorPrefs.svelte";
  import { fileTreePrefs } from "$lib/components/panels/fileTreePrefs.svelte";
  import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import {
    beginKeyCapture,
    clearBinding,
    comboFromEvent,
    currentBindings,
    DEFAULT_BINDINGS,
    detectPlatform,
    endKeyCapture,
    resetBindings,
    setBinding,
  } from "$lib/palette/keybinds";
  import { COMMANDS } from "$lib/palette/commands";
  import {
    matchesShortcutQuery,
    shortcutSections,
    type ShortcutSection,
  } from "$lib/palette/shortcutSections";
  import { bindingConflict, conflictWarning } from "./keybindsModel";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import { openAboutDialog } from "$lib/components/aboutDialog";
  import { formatDateTime } from "$lib/git/format";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import {
    applySettingsImport,
    collectSettingsExport,
    parseSettingsImport,
    validateSettingsImport,
  } from "./settingsTransfer";
  import {
    emptyPrefs,
    loadHistoryPrefs,
    saveHistoryPrefs,
  } from "$lib/stores/historyPrefs";
  import { branchColorStore, type BranchColorRule } from "$lib/stats/branchColors.svelte";
  import {
    commitExtras,
    COMMIT_WIDTH_MAX,
    COMMIT_WIDTH_MIN,
  } from "$lib/commit/commitExtras.svelte";
  import { UI_SCALE_MAX, UI_SCALE_MIN, UI_SCALE_STEP } from "$lib/state/appSettings.svelte";
  import { APP_VERSION } from "$lib/version";
  import iconChevronDown from "@ktibow/iconset-material-symbols/expand-more";

  /** localStorage prefix the Advanced inspector / reset scope themselves to. */
  const APP_KEY_PREFIX = "mygitui.";

  // --- Row registry types -----------------------------------------------------

  /** One pill of a segmented control. */
  interface SegmentedOption {
    value: string;
    label: string;
    /** Rendered but not selectable (placeholder for future choices). */
    disabled?: boolean;
  }

  /** Text that may be computed at render time (version lines, statuses). */
  type DynamicText = string | (() => string);

  function resolveText(text: DynamicText): string {
    return typeof text === "function" ? text() : text;
  }

  /** Pill styling for one segmented option (selected / unselected / disabled placeholder). */
  function pillClass(option: SegmentedOption, current: string): string {
    if (option.disabled === true) return "cursor-not-allowed text-muted-foreground/60";
    return current === option.value
      ? "cursor-pointer bg-background font-medium text-foreground shadow-sm"
      : "cursor-pointer text-muted-foreground hover:text-foreground";
  }

  interface BaseRowDef {
    /** Stable id — the `settings-<id>-label` span anchors the control's label. */
    id: string;
    title: string;
    description?: DynamicText;
    /** Extra search terms beyond title + description. */
    keywords?: string;
    /** Renders the row dimmed and inert (e.g. a child of a master toggle). */
    disabled?: () => boolean;
  }

  /** Boolean setting: a full-row-clickable card with a switch. */
  interface ToggleRowDef extends BaseRowDef {
    kind: "toggle";
    get: () => boolean;
    set: (value: boolean) => void;
  }

  /** 2–3 choice setting rendered as a segmented pill control. */
  interface SegmentedRowDef extends BaseRowDef {
    kind: "segmented";
    options: readonly SegmentedOption[];
    get: () => string;
    set: (value: string) => void;
  }

  /** Numeric setting (number input; optionally a companion slider). */
  interface NumberRowDef extends BaseRowDef {
    kind: "number";
    ariaLabel: string;
    min: number;
    max: number;
    /** Unit suffix rendered after the input ("min", "px"). */
    unit?: string;
    /** Renders a slider alongside the input. */
    slider?: boolean;
    get: () => number;
    set: (value: number) => void;
  }

  /** One button of an {@link ActionRowDef}. */
  interface ActionButtonDef {
    label: DynamicText;
    onclick: () => void;
    disabled?: () => boolean;
    destructive?: boolean;
    /** Rendered only while this returns true (e.g. "Restart now"). */
    hidden?: () => boolean;
  }

  /** A card with text on the left and button(s) on the right. */
  interface ActionRowDef extends BaseRowDef {
    kind: "action";
    /** Live status line above the description (updater state). */
    status?: () => string | null;
    /** Tints the card + title as the section's danger zone. */
    danger?: boolean;
    buttons: readonly ActionButtonDef[];
  }

  /** Hand-drawn block (override list, custom apps, storage inspector, ai settings). */
  interface CustomRowDef extends BaseRowDef {
    kind: "custom";
    render: "overrides" | "apps" | "inspector" | "keybinds" | "repo-history" | "repo-colors" | "ai";
  }

  type SettingRowDef =
    | ToggleRowDef
    | SegmentedRowDef
    | NumberRowDef
    | ActionRowDef
    | CustomRowDef;

  interface SectionDef {
    id: SectionId;
    label: string;
    /** Semantic icon name resolved through the active icon set. */
    icon: string;
    /** One-liner under the section heading. */
    blurb: string;
    intro?: string;
    outro?: string;
    rows: readonly SettingRowDef[];
  }

  export type SectionId =
    | "general"
    | "appearance"
    | "repo"
    | "git"
    | "forge"
    | "editor"
    | "terminal"
    | "openwith"
    | "machines"
    | "ai"
    | "updates"
    | "keybinds"
    | "performance"
    | "advanced";

  let {
    open = $bindable(false),
    initialSection = "general",
    settings = appSettings,
    apps = customApps,
    embedded = null,
    section = null,
    onSelectSection,
    onSectionTitle,
  }: {
    open?: boolean;
    initialSection?: SectionId;
    /** Global-settings store (injectable for tests; default: the singleton). */
    settings?: AppSettingsStore;
    /** Custom open-with apps store (injectable for tests; default: the singleton). */
    apps?: CustomAppsStore;
    /**
     * Phone shell (no dialog — the content fills the Settings tab):
     * `"list"` is the two-level hub's first level (search + section
     * list), `"section"` renders one section's rows. `null` (desktop) is
     * the dialog.
     */
    embedded?: "list" | "section" | null;
    /** The section `embedded: "section"` renders. */
    section?: SectionId | null;
    /** Embedded: the user picked a section (the shell pushes its screen). */
    onSelectSection?: (id: SectionId) => void;
    /** Embedded section: reports its heading, for the shell's app bar. */
    onSectionTitle?: (title: string) => void;
  } = $props();

  /** Active left-nav section. */
  let active = $state<SectionId>("general");

  let lastOpen = false;
  let prevSection: SectionId = "general";

  $effect(() => {
    if (embedded) return;
    if (open) {
      if (!lastOpen || initialSection !== prevSection) {
        active = initialSection;
        query = "";
      }
      lastOpen = true;
      prevSection = initialSection;
    } else {
      lastOpen = false;
    }
  });

  // Embedded: the shell's screen decides which section is showing (it
  // owns Back between the list and a section).
  $effect(() => {
    if (!embedded) return;
    const wanted = section ?? initialSection;
    if (active !== wanted || query !== "") {
      active = wanted;
      query = "";
    }
  });

  onMount(() => {
    // Embedded, the shell routes the event into the Settings tab itself.
    if (embedded) return;
    const off = onUiEvent("open-ai-settings", () => {
      active = "ai";
      query = "";
      open = true;
    });
    return off;
  });

  // --- General: theme + about -------------------------------------------------

  /** Mirror of the theme preference (the theme module notifies via event). */
  let themeChoice = $state<ThemePreference>(getThemePreference());
  onMount(() => {
    const sync = () => (themeChoice = getThemePreference());
    window.addEventListener(THEME_PREFERENCE_EVENT, sync);
    return () => window.removeEventListener(THEME_PREFERENCE_EVENT, sync);
  });

  /** App version (Tauri runtime; falls back to package.json in plain-browser runs). */
  let version = $state(APP_VERSION);
  onMount(() => {
    if (!isTauri()) return;
    void getVersion()
      .then((v) => {
        if (typeof v === "string" && v !== "") version = v;
      })
      .catch(() => {
        // Runtime refused/could not answer — keep the fallback constant.
      });
  });

  // --- Editor & Diffs: localStorage-backed prefs (mirrored on open) -----------

  /** Diff layout mirror — the pref module is localStorage, not reactive. */
  let diffMode = $state<"split" | "unified">(readDiffModePref());
  /** Diff wrap mirror (default ON, matching readWrapPref). */
  let diffWrap = $state(readWrapPref());

  // Re-read the non-reactive prefs whenever the dialog opens (they may have
  // been flipped by the diff toolbar / palette since the last visit).
  $effect(() => {
    if (!open) return;
    untrack(() => {
      diffMode = readDiffModePref();
      diffWrap = readWrapPref();
      themeChoice = getThemePreference();
    });
  });

  // --- Git: per-repo auto-fetch overrides -------------------------------------

  /** Per-repo cadence overrides, sorted for stable rendering. */
  const autofetchOverrides = $derived(
    Object.entries(autofetch.config).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
  );

  // --- GitHub: gh auth state (E1 §9.1) ---------------------------------------

  /**
   * One-line `gh` state for the GitHub section's auth row (`null` before
   * the first probe lands — the Refresh button forces one).
   */
  function forgeStatusLine(): string | null {
    if (!settings.githubEnabled) {
      return "GitHub integration is off — no gh requests are made";
    }
    const status = forgeStore.status;
    if (status === null) {
      return forgeStore.statusLoading ? "Checking for gh…" : null;
    }
    if (!status.available) {
      return "gh not found on PATH — install it from cli.github.com";
    }
    return status.authed
      ? `gh ${status.version} — authenticated`
      : `gh ${status.version} — not authenticated (run \`gh auth login\`)`;
  }

  /** Forces a fresh `forge_status` + host-cache refresh (manual refresh). */
  async function refreshForgeStatus(): Promise<void> {
    if (!settings.githubEnabled) return;
    await Promise.all([
      forgeStore.refreshStatus(),
      forgeHosts().catch(() => null),
    ]);
  }

  // Opening the GitHub section probes gh once when nothing is known yet —
  // never while the integration is off (that is the whole point of the
  // master switch).
  $effect(() => {
    if (active !== "forge" || !settings.githubEnabled) return;
    if (forgeStore.status !== null || forgeStore.statusLoading) return;
    untrack(() => void forgeStore.refreshStatus());
  });

  // --- This repository (per-repo overrides, active-tab scoped) ----------------
  //
  // The section consolidates the per-repo overrides that already exist —
  // auto-fetch cadence, saved history filters, branch-color rules, the
  // commit wrap-ruler width — reading and writing the SAME stores the
  // panels use. No new persistence schema; the section itself only appears
  // while a repository tab is active (the workspace session, which has no
  // form fields here, is honestly omitted).

  /** Active tab's repo root, or `null` on the home view (hides the section). */
  const activeRoot = $derived(tabStore.active?.root ?? null);
  const activeRepoName = $derived(tabStore.active?.name ?? "");

  // Saved history-filter mirrors (localStorage prefs, not reactive stores —
  // re-read when the dialog opens or the repo changes, like diffMode).
  let historyText = $state("");
  let historyAuthor = $state("");
  let historyPath = $state("");

  $effect(() => {
    const root = activeRoot;
    if (!open || root === null) return;
    untrack(() => {
      const prefs = loadHistoryPrefs(root) ?? emptyPrefs();
      historyText = prefs.filter.text;
      historyAuthor = prefs.filter.author;
      historyPath = prefs.filter.path;
    });
  });

  /** Persists one history-filter field through the prefs module. */
  function setHistoryField(field: "text" | "author" | "path", value: string): void {
    const root = activeRoot;
    if (root === null) return;
    if (field === "text") historyText = value;
    else if (field === "author") historyAuthor = value;
    else historyPath = value;
    const prefs = loadHistoryPrefs(root) ?? emptyPrefs();
    saveHistoryPrefs(root, {
      ...prefs,
      filter: { ...prefs.filter, [field]: value },
    });
  }

  /** Clears the repo's saved history state (filters + selection + pane). */
  function resetHistoryPrefs(): void {
    const root = activeRoot;
    if (root === null) return;
    saveHistoryPrefs(root, emptyPrefs());
    historyText = "";
    historyAuthor = "";
    historyPath = "";
    toast(`Cleared saved history state for ${activeRepoName || root}`, { kind: "info" });
  }

  // Branch-color rules (the StatsPanel's editor data, consolidated here).
  $effect(() => {
    const root = activeRoot;
    if (!open || root === null) return;
    branchColorStore.ensure(root);
  });

  const branchRules = $derived(activeRoot === null ? [] : branchColorStore.rules(activeRoot));

  /** Add-rule form mirrors. */
  let rulePattern = $state("");
  let ruleColor = $state("");

  function addBranchRule(): void {
    const root = activeRoot;
    if (root === null) return;
    const rule = branchColorStore.addRule(root, rulePattern, ruleColor);
    if (rule === null) {
      toast("A rule needs a pattern and a color (duplicate patterns are rejected)", {
        kind: "error",
      });
      return;
    }
    rulePattern = "";
    ruleColor = "";
  }

  function removeBranchRule(index: number): void {
    const root = activeRoot;
    if (root === null) return;
    branchColorStore.removeRule(root, index);
  }

  // --- Settings export / import ------------------------------------------------

  /** Hidden file input backing the Import button. */
  let importEl = $state<HTMLInputElement | null>(null);

  /**
   * Downloads the settings bundle as JSON via a Blob + object-URL anchor
   * (the workspace file-save flow writes through the backend's workdir
   * commands, which cannot reach an arbitrary save path).
   */
  function exportSettings(): void {
    try {
      const file = collectSettingsExport(globalThis.localStorage ?? null);
      const blob = new Blob([JSON.stringify(file, null, 2)], {
        type: "application/json",
      });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = `mygitui-settings-${file.exportedAt.slice(0, 10)}.json`;
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
      // Revoke on a delay so the download has started before the URL dies.
      setTimeout(() => URL.revokeObjectURL(url), 5_000);
      toast(`Exported ${Object.keys(file.data).length} setting groups`, {
        kind: "success",
      });
    } catch {
      toast("Settings export failed", { kind: "error" });
    }
  }

  function importSettings(): void {
    importEl?.click();
  }

  /** Confirm gate for the post-import reload (most stores read at launch). */
  let reloadOpen = $state(false);

  /** The reload the import flow offers: everything re-reads at launch. */
  function reloadNow(): void {
    reloadOpen = false;
    location.reload();
  }

  async function onImportFile(event: Event): Promise<void> {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0] ?? null;
    input.value = ""; // allow re-picking the same file later
    if (file === null) return;
    let text = "";
    try {
      text = await file.text();
    } catch {
      toast("Could not read the selected file", { kind: "error" });
      return;
    }
    const parsed = parseSettingsImport(text);
    if (!parsed.ok) {
      toast(`Import failed: ${parsed.error}`, { kind: "error" });
      return;
    }
    const checked = validateSettingsImport(parsed.file);
    if (!checked.ok) {
      toast(`Import failed: ${checked.error} — nothing was applied`, {
        kind: "error",
      });
      return;
    }
    const applied = applySettingsImport(globalThis.localStorage ?? null, parsed.file);
    // Live-refresh the one store with a write path (the rest read at launch,
    // hence the reload offer below).
    const settingsData = parsed.file.data[APP_SETTINGS_KEY];
    if (settingsData !== undefined) settings.update(parseAppSettings(settingsData));
    toast(`Imported ${applied.length} setting ${applied.length === 1 ? "group" : "groups"}`, {
      kind: "success",
    });
    if (applied.some((key) => key !== APP_SETTINGS_KEY)) reloadOpen = true;
  }

  // --- Updates ----------------------------------------------------------------

  const updateStatusLine = $derived.by(() => {
    switch (updater.status) {
      case "checking":
        return "Checking for updates…";
      case "uptodate":
        return "You're on the latest version";
      case "available":
        return updater.info !== null
          ? `Update to v${updater.info.version} available`
          : "Update available";
      case "downloading": {
        const percent = updater.percent;
        return percent === null
          ? "Downloading update…"
          : `Downloading update — ${percent}%`;
      }
      case "ready":
        return updater.info !== null
          ? `Update to v${updater.info.version} ready — restart to apply`
          : "Update ready — restart to apply";
      case "error":
        return `Update failed: ${updater.error ?? "unknown error"}`;
      default:
        return "Never checked";
    }
  });

  const lastCheckLine = $derived(
    updater.lastCheck === null
      ? "Never"
      : formatDateTime(Math.floor(updater.lastCheck / 1000)),
  );

  /** True while a poll or download is in flight (Check button disabled). */
  const updateBusy = $derived(
    updater.status === "checking" || updater.status === "downloading",
  );

  const DEFAULT_PERF_CONFIG: PerformanceConfig = {
    gpu_mode: "auto",
    low_memory_js: false,
    single_renderer_process: false,
    low_memory_on_background: true,
  };

  let perfState = $state<PerformanceStatePayload>({
    config: { ...DEFAULT_PERF_CONFIG },
    applied_args: "",
    pending_args: "",
    restart_required: false,
    webview_trim_supported: false,
  });
  let perfSaving = $state(false);
  let perfTrimming = $state(false);

  async function refreshPerfState(): Promise<void> {
    if (!isTauri()) return;
    try {
      perfState = await perfConfigGet();
    } catch {
      // Outside Tauri or pre-boot: retain safe local defaults.
    }
  }

  async function updatePerfConfig(patch: Partial<PerformanceConfig>): Promise<void> {
    const next: PerformanceConfig = { ...perfState.config, ...patch };
    perfState = { ...perfState, config: next };
    if (!isTauri()) return;
    perfSaving = true;
    try {
      perfState = await perfConfigSet(next);
    } catch {
      toast("Could not save performance configuration", { kind: "error" });
    } finally {
      perfSaving = false;
    }
  }

  async function trimMemoryNow(): Promise<void> {
    if (!isTauri()) {
      toast("Memory trimming runs inside the desktop app", { kind: "info" });
      return;
    }
    perfTrimming = true;
    try {
      const trimmed = await perfTrimMemory();
      toast(
        trimmed
          ? "Requested WebView memory trim"
          : "WebView memory trimming is supported on Windows only",
        { kind: "info" },
      );
    } catch {
      toast("Could not trim WebView memory", { kind: "error" });
    } finally {
      perfTrimming = false;
    }
  }

  function applyLowRamPreset(): void {
    settings.update({
      unmountInactivePanels: true,
      unmountClosedOverlays: true,
      historyCommitLimit: 2500,
      graphMaxDpr: 1,
    });
    void updatePerfConfig({
      gpu_mode: "software",
      low_memory_js: true,
      single_renderer_process: true,
      low_memory_on_background: true,
    });
    toast("Low-RAM preset applied (restart to apply WebView2 flags)", { kind: "success" });
  }

  function restorePerformanceDefaults(): void {
    settings.update({
      unmountInactivePanels: APP_SETTINGS_DEFAULTS.unmountInactivePanels,
      unmountClosedOverlays: APP_SETTINGS_DEFAULTS.unmountClosedOverlays,
      historyCommitLimit: APP_SETTINGS_DEFAULTS.historyCommitLimit,
      graphMaxDpr: APP_SETTINGS_DEFAULTS.graphMaxDpr,
    });
    void updatePerfConfig({ ...DEFAULT_PERF_CONFIG });
    toast("Performance settings restored to defaults", { kind: "info" });
  }

  function setGpuMode(value: string): void {
    if (value === "auto" || value === "in-process" || value === "software") {
      void updatePerfConfig({ gpu_mode: value satisfies GpuMode });
    }
  }

  function setGraphMaxDpr(value: string): void {
    const parsed = Number(value);
    if (parsed === 0 || parsed === 1 || parsed === 1.5 || parsed === 2) {
      settings.update({ graphMaxDpr: parsed });
    }
  }

  $effect(() => {
    if (!open || !isTauri()) return;
    if (active === "performance" || query.trim() !== "") {
      void untrack(() => refreshPerfState());
    }
  });

  // --- Advanced: inspector + diagnostics + danger reset -----------------------

  /** One `mygitui.*` localStorage row (raw stored string). */
  interface SettingsEntry {
    key: string;
    value: string;
  }

  /** Inspector rows, refreshed when the section opens or on demand. */
  let entries = $state<SettingsEntry[]>([]);

  /** Re-scans localStorage for `mygitui.*` keys (never throws). */
  function rescan(): void {
    const out: SettingsEntry[] = [];
    try {
      const storage = globalThis.localStorage;
      if (storage) {
        for (let i = 0; i < storage.length; i++) {
          const key = storage.key(i);
          if (key === null || !key.startsWith(APP_KEY_PREFIX)) continue;
          out.push({ key, value: storage.getItem(key) ?? "" });
        }
      }
    } catch {
      // Storage unavailable (privacy modes); the inspector stays empty.
    }
    out.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
    entries = out;
  }

  // The inspector reflects storage when it can be on screen (localStorage is
  // not reactive); the Refresh button re-runs it mid-visit.
  $effect(() => {
    if (!open) return;
    if (active === "advanced" || query.trim() !== "") rescan();
  });

  /** Pretty-prints an inspector row's stored JSON when parseable. */
  function prettyValue(value: string): string {
    try {
      return JSON.stringify(JSON.parse(value), null, 2);
    } catch {
      return value;
    }
  }

  /** Copies every `mygitui.*` key/value as JSON to the clipboard. */
  async function copyDiagnostics(): Promise<void> {
    const payload: Record<string, unknown> = {};
    for (const entry of entries) {
      try {
        payload[entry.key] = JSON.parse(entry.value);
      } catch {
        payload[entry.key] = entry.value;
      }
    }
    try {
      await navigator.clipboard.writeText(JSON.stringify(payload, null, 2));
      toast("App settings copied as JSON", { kind: "success" });
    } catch {
      toast("Could not access the clipboard", { kind: "error" });
    }
  }

  /** Resets every keybind override (defaults restored). */
  function resetKeybinds(): void {
    resetBindings();
    toast("Keyboard shortcuts reset to defaults", { kind: "success" });
  }

  /** Confirm gate for the danger reset. */
  let resetOpen = $state(false);

  /**
   * Danger reset: clears every `mygitui.*` localStorage key, then re-defaults
   * the global settings (which re-persist their envelope). The other stores
   * keep their in-memory state for this session and re-read their defaults
   * on the next launch — the confirm copy says exactly that.
   */
  function resetAllSettings(): void {
    try {
      const storage = globalThis.localStorage;
      if (storage) {
        const doomed: string[] = [];
        for (let i = 0; i < storage.length; i++) {
          const key = storage.key(i);
          if (key !== null && key.startsWith(APP_KEY_PREFIX)) doomed.push(key);
        }
        for (const key of doomed) storage.removeItem(key);
      }
    } catch {
      // Storage unavailable: nothing persisted to clear.
    }
    settings.reset();
    rescan();
    toast("App settings reset to defaults", { kind: "info" });
  }

  // --- Keyboard shortcuts editor ------------------------------------------------

  /**
   * Click-to-capture rebinding over the palette registry (the shared
   * section/binding derivation in `shortcutSections.ts` — the `?` cheatsheet
   * renders the same data). The engine owns persistence via `setBinding` /
   * `clearBinding`; this component only mirrors the effective map (module
   * state is not reactive) and re-syncs it on open and after every mutation.
   *
   * Capture: the row's button is armed with `beginKeyCapture` (the global
   * matcher must not swallow already-bound combos first), captures the next
   * keydown through `comboFromEvent`, and Escape cancels. A conflict found
   * with `bindingConflict` (findConflicts over the candidate map) shows an
   * inline warning and the binding applies only after "Use anyway".
   */

  /** Mirror of the effective bindings (defaults + overrides). */
  let keybindMap = $state<Record<string, string>>({});
  /** Command id whose capture control is armed, or `null`. */
  let capturing = $state<string | null>(null);
  /** Candidate combo awaiting a conflict confirmation. */
  let pendingCombo = $state<{ id: string; combo: string } | null>(null);
  /** Filter over the command list. */
  let keybindQuery = $state("");

  // Re-sync the mirror when the dialog opens (bindings may have changed via
  // the palette command since the last visit); a closed dialog never stays
  // armed — the capture effect below tears the sink down with it.
  $effect(() => {
    if (!open) return;
    untrack(() => {
      keybindMap = currentBindings();
      capturing = null;
      pendingCombo = null;
    });
  });

  // While a row is armed, raw keydowns route through the engine's capture
  // sink into the capture handler; disarming (or closing the dialog) ends it.
  $effect(() => {
    if (!open || capturing === null) return;
    beginKeyCapture((event) => onCaptureKeydown(event, capturing!));
    return () => endKeyCapture();
  });

  /** Filtered + grouped command list (registry order). */
  const keybindSections = $derived.by<ShortcutSection[]>(() =>
    shortcutSections(keybindMap)
      .map((section) => ({
        ...section,
        entries: section.entries.filter((entry) =>
          matchesShortcutQuery(entry, keybindQuery),
        ),
      }))
      .filter((section) => section.entries.length > 0),
  );

  const keybindMatchCount = $derived(
    keybindSections.reduce((sum, section) => sum + section.entries.length, 0),
  );

  /** Inline warning for the pending conflicting combo, or `null`. */
  const pendingWarning = $derived(
    pendingCombo === null
      ? null
      : bindingConflict(keybindMap, COMMANDS, pendingCombo.id, pendingCombo.combo),
  );

  function startCapture(id: string): void {
    capturing = id;
    pendingCombo = null;
  }

  function cancelCapture(): void {
    capturing = null;
    pendingCombo = null;
  }

  /** Applies through the engine (persists) and refreshes the mirror. */
  function applyBinding(id: string, combo: string): void {
    if (setBinding(id, combo) === null) return;
    keybindMap = currentBindings();
    cancelCapture();
  }

  function clearOneBinding(id: string): void {
    clearBinding(id);
    keybindMap = currentBindings();
    if (capturing === id) cancelCapture();
  }

  /**
   * The armed control's keydown: Escape cancels; anything that parses as a
   * combo is captured — conflict-free combos apply immediately, colliding
   * ones park as `pendingCombo` behind the inline warning. The event is
   * always swallowed so capturing never scrolls, tabs away, or closes the
   * dialog.
   */
  function onCaptureKeydown(event: KeyboardEvent, id: string): void {
    if (capturing !== id) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      cancelCapture();
      return;
    }
    const combo = comboFromEvent(event, detectPlatform());
    if (combo === null) return; // modifier-only press — keep listening
    event.preventDefault();
    event.stopPropagation();
    if (bindingConflict(keybindMap, COMMANDS, id, combo) === null) {
      applyBinding(id, combo);
    } else {
      pendingCombo = { id, combo };
    }
  }

  function confirmPendingBinding(): void {
    if (pendingCombo === null) return;
    applyBinding(pendingCombo.id, pendingCombo.combo);
  }

  /** True when a row's binding is a user override (differs from the default). */
  function isOverride(id: string): boolean {
    return keybindMap[id] !== undefined && keybindMap[id] !== DEFAULT_BINDINGS[id];
  }

  // --- Search -----------------------------------------------------------------

  /** Search field text; empty string = not searching. */
  let query = $state("");
  let searchEl = $state<HTMLInputElement | null>(null);

  /** Search glyph resolved reactively (plain divs can't host `{@const}`). */
  const searchIcon = $derived(appIcon("search"));

  /** Close glyph for the header button (text fallback while a set loads). */
  const closeIcon = $derived(appIcon("close"));

  const normalizedQuery = $derived(query.trim().toLowerCase());
  const searching = $derived(normalizedQuery !== "");

  /** Static search haystack for one row. */
  function rowHaystack(row: SettingRowDef): string {
    const description = typeof row.description === "string" ? row.description : "";
    return `${row.title} ${description} ${row.keywords ?? ""}`.toLowerCase();
  }

  /** Picking a section is explicit intent — leave search mode. */
  function selectSection(id: SectionId): void {
    if (embedded) {
      // A cross-link from another section: the shell stacks that screen.
      onSelectSection?.(id);
      return;
    }
    active = id;
    query = "";
  }

  // The phone's app bar shows the section's name (the component owns the
  // only list of them).
  $effect(() => {
    if (embedded === "section") onSectionTitle?.(`${activeSection.label}`);
  });

  function onSearchKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape" && query !== "") {
      event.preventDefault();
      event.stopPropagation();
      query = "";
    }
  }

  function onKeydown(event: KeyboardEvent): void {
    const target = event.target as HTMLElement | null;
    const inField =
      target !== null &&
      (target.tagName === "INPUT" ||
        target.tagName === "TEXTAREA" ||
        target.tagName === "SELECT" ||
        target.isContentEditable);
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "f" && !inField) {
      event.preventDefault();
      searchEl?.focus();
      searchEl?.select();
      return;
    }
    if (event.key === "/" && !inField) {
      event.preventDefault();
      searchEl?.focus();
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      close();
    }
  }

  // --- Nav keyboard walking ---------------------------------------------------

  function onNavKeydown(event: KeyboardEvent): void {
    if (
      event.key !== "ArrowDown" &&
      event.key !== "ArrowUp" &&
      event.key !== "Home" &&
      event.key !== "End"
    ) {
      return;
    }
    event.preventDefault();
    const index = sections.findIndex((section) => section.id === active);
    const last = sections.length - 1;
    const next =
      event.key === "ArrowDown"
        ? Math.min(index + 1, last)
        : event.key === "ArrowUp"
          ? Math.max(index - 1, 0)
          : event.key === "Home"
            ? 0
            : last;
    const target = sections[next];
    if (!target || target.id === active) return;
    selectSection(target.id);
    document.getElementById(`settings-nav-${target.id}`)?.focus();
  }

  // Keep the active section visible in the nav while walking with keys.
  // (Optional call: jsdom and old webviews don't implement scrollIntoView.)
  $effect(() => {
    if (!open) return;
    document.getElementById(`settings-nav-${active}`)?.scrollIntoView?.({
      block: "nearest",
    });
  });

  function close(): void {
    // `open` is bindable and the app shell passes no onclose — clearing it
    // here is what actually dismisses the dialog (Close button / Escape).
    open = false;
  }

  // --- Row setters ------------------------------------------------------------

  function setTheme(value: string): void {
    if (value === "system" || value === "light" || value === "dark") {
      themeChoice = value;
      setThemePreference(value);
    }
  }

  function setFileIcons(value: string): void {
    fileIconPreferences.setTheme(
      value === "material" || value === "minimal" ? value : "colorful",
    );
  }

  function setDiffMode(value: string): void {
    diffMode = value === "unified" ? "unified" : "split";
    writeDiffModePref(diffMode);
  }

  function setMdView(value: string): void {
    editorPrefs.setMdView(value === "edit" || value === "preview" ? value : "split");
  }

  function setTerminalTheme(value: string): void {
    if (value === "system" || value === "light" || value === "dark") {
      terminalThemePref.set(value satisfies TerminalThemePreference);
    }
  }

  // --- Section registry ---------------------------------------------------------

  /**
   * The dialog's entire content. Getters read reactive stores during render,
   * so every row tracks its store; setters write straight through.
   */
  const BASE_SECTIONS: readonly SectionDef[] = [
    {
      id: "general",
      label: "General",
      icon: "tune",
      blurb: "Theme and the app itself.",
      rows: [
        {
          kind: "segmented",
          id: "theme",
          title: "Theme",
          description:
            "“Match system” follows the OS and switches live; a fixed choice overrides it.",
          keywords: "dark light appearance scheme system",
          options: [
            { value: "system", label: "Match system" },
            { value: "light", label: "Light" },
            { value: "dark", label: "Dark" },
          ],
          get: () => themeChoice,
          set: setTheme,
        },
        {
          kind: "toggle",
          id: "open-favorites-on-launch",
          title: "Open favorite repos on launch",
          description:
            "Restores up to five favorited repositories next to the last session's tabs (star repos from the quick switcher or the tab-strip menu).",
          keywords: "favorites star launch restore startup quick switcher",
          get: () => settings.openFavoritesOnLaunch,
          set: (value) => settings.update({ openFavoritesOnLaunch: value }),
        },
        {
          kind: "toggle",
          id: "host-resources-footer",
          title: "Host resources in the status bar",
          description:
            "Live CPU, memory and disk readout for the active repository's Host in the footer, with an overload warning when the Host is stalling (ADR 0010). Turning this off hides the chip, stops its polling, and suppresses those warnings.",
          keywords: "host resources cpu memory disk storage performance footer status bar overload pressure machine load",
          get: () => settings.hostResourcesFooterEnabled,
          set: (value) => settings.update({ hostResourcesFooterEnabled: value }),
        },
        {
          kind: "toggle",
          id: "quick-targets-footer",
          title: "Quick targets menu in the status bar",
          description:
            "Footer menu over the Local Host, paired Hosts and legacy Devices: daemon start, Host sessions, device connect/disconnect, Host pairing, and the last operation. It can also be hidden for an individual repository from the menu itself.",
          keywords: "quick targets hosts devices menu mini daemon pairing connect footer status bar machines",
          get: () => settings.quickTargetsFooterEnabled,
          set: (value) => settings.update({ quickTargetsFooterEnabled: value }),
        },
        {
          kind: "action",
          id: "quick-targets-hidden-repos",
          title: "Quick targets hidden repositories",
          description: () =>
            settings.quickTargetsHiddenRepos.length === 0
              ? "The quick targets menu is shown for every repository."
              : `Hidden for ${settings.quickTargetsHiddenRepos.length} repositor${settings.quickTargetsHiddenRepos.length === 1 ? "y" : "ies"}: ${settings.quickTargetsHiddenRepos.slice(0, 3).join(", ")}${settings.quickTargetsHiddenRepos.length > 3 ? ` (+${settings.quickTargetsHiddenRepos.length - 3} more)` : ""}.`,
          keywords: "quick targets hidden repositories per repo show everywhere footer",
          buttons: [
            {
              label: "Show everywhere",
              onclick: () => settings.clearQuickTargetsHidden(),
            },
          ],
        },
        {
          kind: "toggle",
          id: "adb-menu-footer",
          title: "Android mini menu in the status bar",
          description:
            "Footer Android menu implementing adb_helper's mini mode: adb daemon start/restart/kill, device list, scrcpy, logcat, install & launch, TCP/IP, reboot, wireless connect and pairing. Desktop only; it polls only while open. Turning this off hides the chip.",
          keywords: "android adb mini scrcpy logcat daemon devices pairing wireless footer status bar platform-tools",
          get: () => settings.adbMenuFooterEnabled,
          set: (value) => settings.update({ adbMenuFooterEnabled: value }),
        },
        {
          kind: "action",
          id: "about",
          title: "mygitui",
          description: () => `Version ${version} · Fast, configurable Git GUI`,
          keywords: "version about license info",
          buttons: [{ label: "About", onclick: () => openAboutDialog() }],
        },
      ],
      outro: "The interface language is English; more languages are planned.",
    },
    {
      id: "appearance",
      label: "Appearance",
      icon: "palette",
      blurb: "How the app looks — customizer and file icons.",
      rows: [
        {
          kind: "segmented",
          id: "language",
          title: t("settings.language"),
          description:
            "Interface language (the i18n pilot ships English; more locales are planned).",
          keywords: "language locale i18n translation english",
          options: [
            { value: "en", label: "English" },
            { value: "more", label: t("settings.languageMore"), disabled: true },
          ],
          get: () => settings.value.locale,
          set: (value) => settings.update({ locale: value === "en" ? "en" : settings.value.locale }),
        },
        {
          kind: "action",
          id: "appearance-customize",
          title: "Customize appearance",
          description:
            "Style, base color, theme, chart colors, fonts, icon set, radius and menu accents — changes apply live.",
          keywords: "style font radius icons menu colors preset customizer",
          buttons: [
            { label: "Customize…", onclick: () => emitUiEvent("open-appearance") },
          ],
        },
        {
          kind: "segmented",
          id: "file-icons",
          title: "File icons",
          description: "File-type glyphs in the file trees and the diff header.",
          keywords: "icon set glyphs colorful material minimal",
          options: [
            { value: "colorful", label: "Colorful" },
            { value: "material", label: "Material" },
            { value: "minimal", label: "Minimal" },
          ],
          get: () => fileIconPreferences.theme,
          set: setFileIcons,
        },
      ],
    },
    {
      id: "repo",
      label: "This repository",
      icon: "folder-code",
      blurb: "Per-repo overrides for the repository in the active tab.",
      rows: [
        {
          kind: "number",
          id: "repo-autofetch",
          title: "Auto-fetch every",
          description:
            "This repo's fetch cadence override; 0 clears it so the default cadence applies. Set from here or the Branches panel.",
          keywords: "override fetch interval per repo minutes cadence",
          ariaLabel: "Auto-fetch override for this repository, in minutes",
          min: 0,
          max: AUTOFETCH_MINUTES_MAX,
          unit: "min",
          get: () => (activeRoot !== null ? (autofetch.config[activeRoot] ?? 0) : 0),
          set: (value) => {
            if (activeRoot !== null) {
              autofetch.setInterval(activeRoot, Number.isFinite(value) ? value : 0);
            }
          },
        },
        {
          kind: "number",
          id: "repo-commit-width",
          title: "Commit message wrap ruler",
          description:
            "Vertical guide column in the commit message box (git convention: 72). Per repository.",
          keywords: "commit width ruler wrap columns message guide",
          ariaLabel: "Commit message wrap-ruler column for this repository",
          min: COMMIT_WIDTH_MIN,
          max: COMMIT_WIDTH_MAX,
          unit: "col",
          get: () => (activeRoot !== null ? commitExtras.widthFor(activeRoot) : 72),
          set: (value) => {
            if (activeRoot !== null && Number.isFinite(value)) {
              commitExtras.setWidth(activeRoot, value);
            }
          },
        },
        {
          kind: "custom",
          id: "repo-history",
          title: "Saved history filters",
          keywords: "history filter saved state per repo reset",
          render: "repo-history",
        },
        {
          kind: "custom",
          id: "repo-colors",
          title: "Branch color rules",
          keywords: "branch colors graph rules per repo patterns",
          render: "repo-colors",
        },
      ],
      outro:
        "These fields edit the same stores the panels use. The workspace session (open files and diffs) is managed from the workspace itself and has no form here.",
    },
    {
      id: "git",
      label: "Git",
      icon: "account-tree",
      blurb: "Undo safety nets, confirmations and background fetching.",
      rows: [
        {
          kind: "toggle",
          id: "checkpoints",
          title: "Checkpoints for git changes",
          description:
            "Snapshot a restorable undo point before working-copy discards and cleans — restore them from the Undo panel.",
          keywords: "checkpoint undo snapshot safety",
          get: () => settings.checkpointsEnabled,
          set: (value) => settings.update({ checkpointsEnabled: value }),
        },
        {
          kind: "toggle",
          id: "confirm-discard",
          title: "Confirm before discard",
          description:
            "Ask for confirmation before discarding working-copy changes. Turn off if the prompt feels noisy — discards then apply immediately.",
          keywords: "confirm discard prompt destructive clean",
          get: () => settings.confirmDiscard,
          set: (value) => settings.update({ confirmDiscard: value }),
        },
        {
          kind: "toggle",
          id: "use-commit-template",
          title: "Use commit template",
          description:
            "Prefill the commit message box from the repository's `.gitmessage` file (its root), once per repo, only when the box is empty.",
          keywords: "commit template gitmessage prefill message",
          get: () => settings.useCommitTemplate,
          set: (value) => settings.update({ useCommitTemplate: value }),
        },
        {
          kind: "number",
          id: "autofetch",
          title: "Auto-fetch every",
          description:
            "Default cadence for repositories without their own override; 0 disables auto-fetch. Per-repo overrides are set from the Branches panel.",
          keywords: "fetch interval background poll minutes cadence",
          ariaLabel: "Default auto-fetch interval in minutes",
          min: 0,
          max: AUTOFETCH_MINUTES_MAX,
          unit: "min",
          get: () => settings.defaultAutofetchMinutes,
          set: (value) =>
            settings.update({
              defaultAutofetchMinutes: Number.isFinite(value) ? value : 0,
            }),
        },
        {
          kind: "custom",
          id: "autofetch-overrides",
          title: "Per-repo auto-fetch overrides",
          keywords: "override cadence per repo interval",
          render: "overrides",
        },
      ],
    },
    {
      // GitHub (E1, plan §9.1): a master switch plus one toggle per surface.
      // Off never spawns `gh` — the IPC client rejects gated commands before
      // invoke, pollers drop their lanes and the Rust runner refuses as a
      // second line of defense.
      id: "forge",
      label: "GitHub",
      icon: "merge-type",
      blurb: "Turn GitHub surfaces on or off, gh auth, footer cadence and toasts.",
      rows: [
        {
          kind: "toggle",
          id: "github-enabled",
          title: "GitHub integration",
          description:
            "Master switch for every GitHub feature. Off makes no requests to gh at all — chips, pull requests, Actions, Issues and notifications stop and their pollers unregister.",
          keywords: "github integration enable disable master off gh network requests",
          get: () => settings.githubEnabled,
          set: (value) => settings.update({ githubEnabled: value }),
        },
        {
          kind: "toggle",
          id: "github-pull-requests",
          title: "Pull requests & checks",
          description:
            "PR lists, the current branch's PR, CI checks, diffs, review threads and PR actions (merge/close/comment/review/checkout).",
          keywords: "pull request pr checks review merge diffs",
          get: () => settings.githubPullRequests,
          set: (value) => settings.update({ githubPullRequests: value }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "toggle",
          id: "github-actions",
          title: "Actions runs",
          description:
            "GitHub Actions run lists, run logs, reruns, cancels and workflow dispatch.",
          keywords: "actions workflow runs rerun logs dispatch ci",
          get: () => settings.githubActions,
          set: (value) => settings.update({ githubActions: value }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "toggle",
          id: "github-issues",
          title: "Issues",
          description:
            "The Issues workspace plus its background activity polling for new issues and comments.",
          keywords: "issues issue browser activity polling",
          get: () => settings.githubIssues,
          set: (value) => settings.update({ githubIssues: value }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "toggle",
          id: "github-notifications",
          title: "Notifications",
          description:
            "The account-wide unread notification threads in the GitHub panel.",
          keywords: "notifications unread threads inbox",
          get: () => settings.githubNotifications,
          set: (value) => settings.update({ githubNotifications: value }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "toggle",
          id: "github-status-chips",
          title: "Status-bar chips",
          description:
            "The footer PR/checks/run chips and their background snapshot polling.",
          keywords: "status bar chips footer snapshot polling",
          get: () => settings.githubStatusChips,
          set: (value) => settings.update({ githubStatusChips: value }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "action",
          id: "forge-auth",
          title: "GitHub CLI (gh)",
          description:
            "mygitui talks to GitHub through the gh CLI — no token is stored in the app. Refresh also re-reads the hosts `gh auth status` reports (GitHub Enterprise remotes).",
          keywords: "gh auth login token enterprise install github cli",
          status: forgeStatusLine,
          buttons: [
            {
              label: "Refresh",
              onclick: () => void refreshForgeStatus(),
              disabled: () => !settings.githubEnabled,
            },
          ],
        },
        {
          kind: "number",
          id: "forge-cadence",
          title: "GitHub snapshot every",
          description:
            "How often the active repository's GitHub state (pull request, checks, latest run) refreshes in the footer; 0 disables background polling. Other open repositories poll every 5 minutes; a hidden window never spawns gh.",
          keywords: "github snapshot cadence poll seconds footer chips",
          ariaLabel: "GitHub snapshot interval in seconds",
          min: 0,
          max: 3600,
          unit: "s",
          get: () => settings.forgeSnapshotSeconds,
          set: (value) =>
            settings.update({
              forgeSnapshotSeconds: Number.isFinite(value) ? value : 0,
            }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "toggle",
          id: "forge-failure-toasts",
          title: "Toast when checks or runs fail",
          description:
            "Failures are the one GitHub event the footer interrupts for. Turn off for fully silent chips.",
          keywords: "toast failure failing checks run notification",
          get: () => settings.forgeFailureToasts,
          set: (value) => settings.update({ forgeFailureToasts: value }),
          disabled: () => !settings.githubEnabled,
        },
        {
          kind: "toggle",
          id: "forge-activity-toasts",
          title: "Toast on GitHub activity",
          description:
            "Opt-in toasts for PR-opened and run-started transitions (off by default — failures above stay governed by their own toggle).",
          keywords: "toast activity pull request run started",
          get: () => settings.forgeActivityToasts,
          set: (value) => settings.update({ forgeActivityToasts: value }),
          disabled: () => !settings.githubEnabled,
        },
      ],
    },
    {
      id: "editor",
      label: "Editor & Diffs",
      icon: "difference",
      blurb: "Diff layout, wrapping and file-editor defaults.",
      rows: [
        {
          kind: "segmented",
          id: "diff-layout",
          title: "Diff layout",
          description:
            "Split = side by side, unified = inline. Applies to diffs opened afterwards; the diff toolbar flips the current one.",
          keywords: "diff split unified side side-by-side inline layout compare",
          options: [
            { value: "split", label: "Split" },
            { value: "unified", label: "Unified" },
          ],
          get: () => diffMode,
          set: setDiffMode,
        },
        {
          kind: "toggle",
          id: "diff-wrap",
          title: "Wrap long diff lines",
          description:
            "Off = horizontal scrolling per diff, like the toolbar's wrap toggle.",
          keywords: "wrap diff lines soft horizontal scroll",
          get: () => diffWrap,
          set: (value) => {
            diffWrap = value;
            writeWrapPref(value);
          },
        },
        {
          kind: "toggle",
          id: "editor-wrap",
          title: "Wrap lines in the editor",
          description: "Soft-wrap for files opened in the file workspace.",
          keywords: "wrap editor lines soft",
          get: () => editorPrefs.wrap,
          set: (value) => editorPrefs.setWrap(value),
        },
        {
          kind: "segmented",
          id: "md-view",
          title: "Markdown default view",
          description:
            "How markdown files open in the editor (Ctrl+Shift+V cycles live).",
          keywords: "markdown preview split edit view",
          options: [
            { value: "edit", label: "Edit" },
            { value: "split", label: "Split" },
            { value: "preview", label: "Preview" },
          ],
          get: () => editorPrefs.mdView,
          set: setMdView,
        },
        {
          kind: "toggle",
          id: "show-ignored",
          title: "Show ignored files",
          description: "List gitignored paths in the Files panel tree.",
          keywords: "ignored gitignored hidden files tree",
          get: () => fileTreePrefs.showIgnored,
          set: (value) => fileTreePrefs.setShowIgnored(value),
        },
      ],
    },
    {
      id: "terminal",
      label: "Terminal",
      icon: "terminal",
      blurb: "Palette and text size for the built-in terminal.",
      rows: [
        {
          kind: "segmented",
          id: "terminal-theme",
          title: "Terminal theme",
          description:
            "“Match app” derives colors from the scheme live; a fixed choice pins an independent palette. Applies to running sessions immediately.",
          keywords: "terminal colors palette dark light scheme",
          options: [
            { value: "system", label: "Match app" },
            { value: "light", label: "Light" },
            { value: "dark", label: "Dark" },
          ],
          get: () => terminalThemePref.preference,
          set: setTerminalTheme,
        },
        {
          kind: "number",
          id: "terminal-font",
          title: "Font size",
          description:
            "Saved with the app settings — applies to new terminal sessions (use the panel's Restart to pick it up); running sessions keep their current size.",
          keywords: "font size text pixels scale terminal",
          ariaLabel: "Terminal font size in pixels",
          min: TERMINAL_FONT_MIN,
          max: TERMINAL_FONT_MAX,
          unit: "px",
          slider: true,
          get: () => settings.terminalFontSize,
          set: (value) =>
            settings.update({
              terminalFontSize: Number.isFinite(value)
                ? value
                : APP_SETTINGS_DEFAULTS.terminalFontSize,
            }),
        },
      ],
    },
    {
      id: "openwith",
      label: "Open With",
      icon: "open-in-new",
      blurb: "Editors and tools that open files from the header menu.",
      intro:
        "Detected editors come from this machine; custom apps below join them in the header's “Open with” menu. Nothing is synced.",
      rows: [
        {
          kind: "custom",
          id: "custom-apps",
          title: "Custom apps",
          keywords: "custom apps open with editors launcher commands",
          render: "apps",
        },
      ],
    },
    {
      id: "machines",
      label: "Machines",
      icon: "devices",
      blurb: "Hosts this device reaches, and how it finds them.",
      intro:
        "A Host is a machine running mygitui that owns repositories; this device is a Client of each Host it is paired with. Pairing always verifies the Host's fingerprint, whichever way its address was found.",
      rows: [
        {
          kind: "toggle",
          id: "host-discovery",
          title: "Find Hosts on this network",
          description:
            "Listens for paired and not-yet-paired Hosts advertising Remote Access over the local network, so the Hosts panel can offer them with one tap and a paired Host whose address changed reconnects by itself. Nothing pairs without the code read on the Host. Browsing pauses while the app is in the background.",
          keywords:
            "discover mdns bonjour lan nearby hosts machines network remote access pairing firewall local",
          get: () => settings.hostDiscoveryAuto,
          set: (value) => settings.update({ hostDiscoveryAuto: value }),
        },
        {
          kind: "action",
          id: "host-setup",
          title: "Set up another machine as a Host",
          description:
            "Over SSH: mygitui is installed (or updated) on the machine, Remote Access is switched on, its daemon starts, and this device is paired with it at Full access. Other devices then find it under Nearby.",
          keywords:
            "install host ssh device upgrade daemon remote access setup wizard pair machine discoverable",
          buttons: [
            {
              label: "Set up a Host…",
              onclick: () => emitUiEvent("open-host-setup", {}),
            },
          ],
        },
      ],
      outro:
        "On Android, finding Hosts on the network needs the local-network permission the app asks for the first time it looks.",
    },
    {
      id: "ai",
      label: "AI",
      icon: "bolt",
      blurb: "AI features, providers and transparency.",
      rows: [
        {
          kind: "custom",
          id: "ai-settings",
          title: "AI features & providers",
          description:
            "Master switch, status bar indicator, OpenCode/OpenRouter configuration, models, agentic feature modes, usage budgets, custom prompt templates, and permissions.",
          keywords:
            "ai llm provider backend opencode openrouter prompt budget permissions model status activity agentic token",
          render: "ai",
        },
      ],
    },
    {
      id: "updates",
      label: "Updates",
      icon: "cloud-download",
      blurb: "Automatic checks, downloads and install timing.",
      rows: [
        {
          kind: "toggle",
          id: "auto-check",
          title: "Check for updates automatically",
          description: "Polls at most every 12 hours after launch.",
          keywords: "update check automatic poll",
          get: () => updater.autoCheck,
          set: (value) => updater.setAutoCheck(value),
        },
        {
          kind: "toggle",
          id: "auto-download",
          title: "Download updates automatically",
          description:
            "Starts the download as soon as an update is found; installing always waits for your restart click.",
          keywords: "update download automatic install",
          get: () => updater.autoDownload,
          set: (value) => updater.setAutoDownload(value),
        },
        {
          kind: "action",
          id: "update-status",
          title: "Update status",
          status: () => updateStatusLine,
          description: () => `Last check: ${lastCheckLine}`,
          keywords: "update check version restart install latest",
          buttons: [
            {
              label: () => (updateBusy ? "Checking…" : "Check for updates"),
              onclick: () => void updater.checkNow({ manual: true }),
              disabled: () => updateBusy,
            },
            {
              label: "Restart now",
              onclick: () => updater.relaunch(),
              hidden: () => updater.status !== "ready",
            },
          ],
        },
      ],
    },
    {
      id: "keybinds",
      label: "Keyboard shortcuts",
      icon: "swap-horiz",
      blurb: "Rebind every palette command — overrides are remembered per machine.",
      rows: [
        {
          kind: "custom",
          id: "keybind-editor",
          title: "Command shortcuts",
          description:
            "Click a shortcut and press the new combo (Esc cancels). Collisions warn before they apply; Reset restores a command's default.",
          keywords:
            "keybinds shortcuts hotkeys rebind capture bindings palette keyboard reset",
          render: "keybinds",
        },
      ],
    },
    {
      id: "performance",
      label: "Performance & Memory",
      icon: "cleaning-services",
      blurb: "Control WebView2 processes, GPU rendering, and DOM/cache retention.",
      intro:
        "The native Rust backend uses ~15–25 MB; most RAM is held by Chromium/WebView2 GPU and renderer processes. Software GPU mode eliminates the separate WebView2 GPU process (~70–90 MB on Windows) after a restart.",
      rows: [
        {
          kind: "action",
          id: "perf-presets",
          title: "Memory profile",
          status: () =>
            perfState.restart_required
              ? "Restart required for WebView2 startup changes to take effect"
              : "Active profile matches running WebView2 flags",
          description:
            "Apply aggressive WebView2 + UI memory savings in one click, or restore defaults.",
          keywords: "preset low ram memory profile restart trim optimize",
          buttons: [
            {
              label: "Apply Low-RAM preset",
              onclick: applyLowRamPreset,
              disabled: () => perfSaving,
            },
            {
              label: "Restore defaults",
              onclick: restorePerformanceDefaults,
              disabled: () => perfSaving,
            },
            {
              label: "Restart now",
              onclick: () => void perfRelaunch(),
              hidden: () => !perfState.restart_required,
            },
          ],
        },
        {
          kind: "segmented",
          id: "perf-gpu-mode",
          title: "GPU acceleration (WebView2)",
          description:
            "Hardware uses a separate GPU process; In-process shares the browser process; Software disables GPU compositing to cut the ~80 MB GPU process (Windows, restart required).",
          keywords: "gpu webview2 hardware software acceleration compositing process ram",
          options: [
            { value: "auto", label: "Hardware" },
            { value: "in-process", label: "In-process" },
            { value: "software", label: "Software" },
          ],
          get: () => perfState.config.gpu_mode,
          set: setGpuMode,
          disabled: () => perfSaving,
        },
        {
          kind: "toggle",
          id: "perf-low-mem-js",
          title: "Compact JavaScript heap",
          description:
            "Pass --js-flags=--optimize-for-size to V8 at launch to favor smaller JS heaps over peak throughput (Windows WebView2, restart required).",
          keywords: "v8 javascript heap optimize size memory startup flag",
          get: () => perfState.config.low_memory_js,
          set: (value) => void updatePerfConfig({ low_memory_js: value }),
          disabled: () => perfSaving,
        },
        {
          kind: "toggle",
          id: "perf-single-renderer",
          title: "Single WebView2 renderer process",
          description:
            "Pass --renderer-process-limit=1 so popout windows share one renderer process instead of spawning extras (Windows WebView2, restart required).",
          keywords: "renderer process limit single popout webview2",
          get: () => perfState.config.single_renderer_process,
          set: (value) => void updatePerfConfig({ single_renderer_process: value }),
          disabled: () => perfSaving,
        },
        {
          kind: "toggle",
          id: "perf-bg-trim",
          title: "Trim WebView2 memory when unfocused",
          description:
            "Lowers Windows WebView2 MemoryUsageTargetLevel when the window loses focus or minimizes, reclaiming cached pages and JS/Blink buffers automatically.",
          keywords: "trim background unfocused minimize memory target level webview2 windows",
          get: () => perfState.config.low_memory_on_background,
          set: (value) => void updatePerfConfig({ low_memory_on_background: value }),
          disabled: () => perfSaving,
        },
        {
          kind: "action",
          id: "perf-trim-now",
          title: "Reclaim WebView memory now",
          description:
            "Requests Windows WebView2 to release idle V8/Blink/Skia caches immediately.",
          keywords: "trim gc flush reclaim memory now",
          buttons: [
            {
              label: () => (perfTrimming ? "Trimming…" : "Trim memory now"),
              onclick: () => void trimMemoryNow(),
              disabled: () => perfTrimming,
            },
          ],
        },
        {
          kind: "toggle",
          id: "perf-unmount-panels",
          title: "Unmount inactive workspace panels",
          description:
            "Drops hidden sidebar and tab panels from the DOM instead of keeping them mounted with display:none. Terminal PTY sessions stay alive in the background.",
          keywords: "unmount inactive panels keepalive dom memory",
          get: () => settings.unmountInactivePanels,
          set: (value) => settings.update({ unmountInactivePanels: value }),
        },
        {
          kind: "toggle",
          id: "perf-unmount-overlays",
          title: "Unmount closed dialogs",
          description:
            "Tears down Command Palette, Quick Switcher, Appearance, and Settings DOM trees shortly after closing.",
          keywords: "unmount closed overlays dialogs modals dom memory",
          get: () => settings.unmountClosedOverlays,
          set: (value) => settings.update({ unmountClosedOverlays: value }),
        },
        {
          kind: "number",
          id: "perf-history-limit",
          title: "Commit history load limit",
          description:
            "Maximum commits streamed per repository log (0 = unlimited). Capping large repositories (e.g. 2500) trims JS heap and backend revwalk memory.",
          keywords: "history commit limit stream cap log memory",
          ariaLabel: "Maximum commits to load per history stream (0 for unlimited)",
          min: HISTORY_COMMIT_LIMIT_MIN,
          max: HISTORY_COMMIT_LIMIT_MAX,
          unit: "commits",
          get: () => settings.historyCommitLimit,
          set: (value) =>
            settings.update({
              historyCommitLimit: Number.isFinite(value)
                ? value
                : APP_SETTINGS_DEFAULTS.historyCommitLimit,
            }),
        },
        {
          kind: "segmented",
          id: "perf-graph-dpr",
          title: "Commit graph pixel density",
          description:
            "Caps the commit-graph canvas backing resolution to save GPU/Skia texture memory on high-DPI displays.",
          keywords: "graph canvas dpr resolution hidpi vram gpu texture",
          options: [
            { value: "0", label: "Native" },
            { value: "2", label: "2×" },
            { value: "1.5", label: "1.5×" },
            { value: "1", label: "1×" },
          ],
          get: () => String(settings.graphMaxDpr),
          set: setGraphMaxDpr,
        },
      ],
    },
    {
      id: "advanced",
      label: "Advanced",
      icon: "inventory",
      blurb: "Keybinds, local storage and the danger zone.",
      rows: [
        {
          kind: "action",
          id: "keybinds",
          title: "Keyboard shortcuts",
          description:
            "Rebind commands in the Keyboard shortcuts section; overrides are remembered per machine.",
          keywords: "keybinds shortcuts hotkeys reset bindings palette",
          buttons: [{ label: "Reset all keybinds", onclick: resetKeybinds }],
        },
        {
          kind: "custom",
          id: "storage-inspector",
          title: "Local storage",
          keywords: "storage diagnostics keys json debug inspector",
          render: "inspector",
        },
        {
          kind: "action",
          id: "export-import",
          title: "Export / import settings",
          description:
            "Download every known app setting (appearance, keybinds, pins, auto-fetch cadences, favorites, recents, workspace sessions) as one JSON file, or apply such a file back. Import validates every group before anything applies, then offers a reload so every store picks it up.",
          keywords: "export import backup restore transfer json migrate settings",
          buttons: [
            { label: "Export settings", onclick: exportSettings },
            { label: "Import settings…", onclick: importSettings },
          ],
        },
        {
          kind: "action",
          id: "reset-all",
          title: "Reset all app settings",
          danger: true,
          description:
            "Clears every “mygitui.*” local-storage entry (theme, appearance, AI, diff/editor/file-tree prefs, keybinds, update schedule, auto-fetch cadences, Open With apps). Repositories on disk are not touched.",
          keywords: "reset wipe clear defaults danger destructive",
          buttons: [
            {
              label: "Reset settings…",
              onclick: () => (resetOpen = true),
              destructive: true,
            },
          ],
        },
      ],
      outro:
        "Shell actions are configured per repository in the Actions panel and the command palette. The Overview, pins and session restore live on the Overview screen.",
    },
  ];

  /** Shared card chrome for every row; focus-within echoes keyboard focus. */
  const ROW_CARD =
    "flex items-center justify-between gap-4 rounded-xl border border-border bg-card/40 px-4 py-3 transition-colors focus-within:border-ring/50";
  /** Danger-zone variant (destructive action rows): tinted, no hover affordance. */
  const ROW_CARD_DANGER =
    "flex items-center justify-between gap-4 rounded-xl border border-destructive/30 bg-destructive/5 px-4 py-3";
  const ROW_TEXT = "flex min-w-0 flex-col gap-0.5";
  const ROW_TITLE = "text-sm font-medium text-foreground";
  const ROW_DESC = "text-ui-meta text-muted-foreground";

  /**
   * Visible sections: the per-repo "This repository" section exists only
   * while a repository tab is active (its rows read the active tab's
   * root). The remote Host setup installs this app's desktop binary, so
   * its row is a desktop row only.
   */
  const sections = $derived.by<readonly SectionDef[]>(() => {
    let list: readonly SectionDef[] = BASE_SECTIONS;
    if (activeRoot === null) {
      list = list.filter((section) => section.id !== "repo");
    }
    if (isTauriAndroid()) {
      list = list.map((section) =>
        section.id === "machines"
          ? { ...section, rows: section.rows.filter((row) => row.id !== "host-setup") }
          : section,
      );
    }
    return list;
  });

  /** Falls back to the first visible section when the active one hides. */
  const activeSection = $derived.by<SectionDef>(() => {
    const found = sections.find((section) => section.id === active);
    return found ?? sections[0]!;
  });

  // A section that vanished (its repo tab closed) must not stay selected.
  $effect(() => {
    if (!open) return;
    if (!sections.some((section) => section.id === active)) {
      active = sections[0]!.id;
    }
  });

  /** Section-header glyph (mirrors {@link searchIcon}: same reason). */
  const activeSectionIcon = $derived(appIcon(activeSection.icon));

  /** Sections with ≥1 matching row, in nav order. */
  const searchResults = $derived.by(() => {
    if (!searching) return [];
    return sections.map((section) => ({
      section,
      rows: section.rows.filter((row) => rowHaystack(row).includes(normalizedQuery)),
    })).filter((group) => group.rows.length > 0);
  });

  /** Total matching rows across sections (for the result count line). */
  const searchResultCount = $derived(
    searchResults.reduce((sum, group) => sum + group.rows.length, 0),
  );
</script>

<!-- Row renderer: shared by the section view and search results. -->
{#snippet renderRows(rowList: readonly SettingRowDef[])}
  {#each rowList as row (row.id)}
    {#if row.kind === "toggle"}
      <!-- svelte-ignore a11y_click_events_have_key_events -->
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="setting-row {ROW_CARD} {row.disabled?.()
          ? 'opacity-60'
          : 'cursor-pointer hover:border-ring/50 hover:bg-muted/40'}"
        onclick={() => {
          if (row.disabled?.()) return;
          row.set(!row.get());
        }}
      >
        <span class={ROW_TEXT}>
          <span id={`settings-${row.id}-label`} class={ROW_TITLE}>{row.title}</span>
          <span class={ROW_DESC}>{resolveText(row.description ?? "")}</span>
        </span>
        <Switch
          class="mt-0.5 flex-none"
          aria-labelledby={`settings-${row.id}-label`}
          checked={row.get()}
          disabled={row.disabled?.() ?? false}
          onclick={(event) => event.stopPropagation()}
          onCheckedChange={(checked) => row.set(checked)}
        />
      </div>
    {:else if row.kind === "segmented"}
      <div class="setting-row {ROW_CARD} {row.disabled?.() ? 'opacity-60' : ''}">
        <span class={ROW_TEXT}>
          <span id={`settings-${row.id}-label`} class={ROW_TITLE}>{row.title}</span>
          <span class={ROW_DESC}>{resolveText(row.description ?? "")}</span>
        </span>
        <div
          class="flex flex-none items-center rounded-lg border border-border bg-muted/60 p-0.5"
          role="radiogroup"
          aria-labelledby={`settings-${row.id}-label`}
        >
          {#each row.options as option (option.value)}
            <button
              type="button"
              role="radio"
              aria-checked={row.get() === option.value}
              disabled={option.disabled === true || (row.disabled?.() ?? false)}
              class="rounded-md px-2.5 py-1 text-ui-meta transition-colors focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary {pillClass(
                option,
                row.get(),
              )}"
              onclick={() => row.set(option.value)}
            >
              {option.label}
            </button>
          {/each}
        </div>
      </div>
    {:else if row.kind === "number"}
      <div class="setting-row {ROW_CARD} {row.disabled?.() ? 'opacity-60' : ''}">
        <span class={ROW_TEXT}>
          <span id={`settings-${row.id}-label`} class={ROW_TITLE}>{row.title}</span>
          <span class={ROW_DESC}>{resolveText(row.description ?? "")}</span>
        </span>
        <span class="flex flex-none items-center gap-2">
          {#if row.slider}
            <Slider
              class="w-24 flex-none"
              type="single"
              min={row.min}
              max={row.max}
              step={1}
              aria-label={`${row.ariaLabel} slider`}
              value={row.get()}
              disabled={row.disabled?.() ?? false}
              onValueChange={(next) => row.set(next)}
            />
          {/if}
          <span class="flex flex-none items-center gap-1">
            <Input
              class="w-16 rounded-md text-center tabular-nums"
              type="number"
              min={row.min}
              max={row.max}
              step={1}
              aria-label={row.ariaLabel}
              value={row.get()}
              disabled={row.disabled?.() ?? false}
              onchange={(event) => {
                const raw = Number((event.currentTarget as HTMLInputElement).value);
                row.set(raw);
              }}
            />
            {#if row.unit}
              <span class="text-ui-meta text-muted-foreground">{row.unit}</span>
            {/if}
          </span>
        </span>
      </div>
    {:else if row.kind === "action"}
      <div class="setting-row {row.danger ? ROW_CARD_DANGER : ROW_CARD}">
        <span class={ROW_TEXT}>
          <span class={ROW_TITLE} class:text-destructive={row.danger}>{row.title}</span>
          {#if row.status}
            {@const statusText = row.status()}
            {#if statusText !== null}
              <span class="text-sm text-foreground" role="status">{statusText}</span>
            {/if}
          {/if}
          <span class={ROW_DESC}>{resolveText(row.description ?? "")}</span>
        </span>
        <span class="flex flex-none items-center gap-2">
          {#each row.buttons.filter((button) => !button.hidden?.()) as button, i (i)}
            <Button
              variant={button.destructive ? "destructive" : "outline"}
              class="rounded-full"
              type="button"
              disabled={button.disabled?.()}
              onclick={button.onclick}
            >
              {resolveText(button.label)}
            </Button>
          {/each}
        </span>
      </div>
    {:else if row.render === "overrides"}
      <div class="overrides flex flex-col gap-1.5">
        <span id="settings-autofetch-overrides-label" class={ROW_TITLE}>{row.title}</span>
        {#if autofetchOverrides.length === 0}
          <p class="m-0 {ROW_DESC}">
            No overrides — every open repository follows the default cadence.
          </p>
        {:else}
          <ul class="m-0 flex list-none flex-col gap-1 p-0" role="list" aria-label="Per-repo auto-fetch overrides">
            {#each autofetchOverrides as [root, minutes] (root)}
              <li class="flex min-w-0 items-center justify-between gap-3 rounded-md border border-border px-2.5 py-1.5">
                <span class="min-w-0 truncate font-mono text-ui-meta text-foreground" title={root}>{root}</span>
                <span class="flex flex-none items-center gap-2">
                  <span class="{ROW_DESC} tabular-nums">{minutes} min</span>
                  <Hint label={`Clear the auto-fetch override for ${root}`}>
                    {#snippet child({ props })}
                      <Button
                        {...props}
                        variant="ghost"
                        size="icon-xs"
                        type="button"
                        aria-label={`Clear auto-fetch override for ${root}`}
                        onclick={() => autofetch.setInterval(root, 0)}
                      >
                        {#if closeIcon}
                          <Icon icon={closeIcon} size={12} />
                        {:else}
                          ×
                        {/if}
                      </Button>
                    {/snippet}
                  </Hint>
                </span>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    {:else if row.render === "apps"}
      <CustomAppsSection store={apps} />
    {:else if row.render === "ai"}
      <AiSettingsSection />
    {:else if row.render === "repo-history"}
      <div class="flex flex-col gap-2">
        <span class="flex min-w-0 flex-col gap-0.5">
          <span id={`settings-${row.id}-label`} class={ROW_TITLE}>{row.title}</span>
          <span class={ROW_DESC}>
            The History panel restores these filter fields for {activeRepoName || "this repository"}.
          </span>
        </span>
        <div class="grid gap-2 sm:grid-cols-3">
          <label class="flex min-w-0 flex-col gap-1">
            <span class="text-ui-meta text-muted-foreground">Search text</span>
            <input
              class="h-7 w-full rounded-lg border border-border bg-black/5 px-2 text-ui-base text-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
              type="text"
              aria-label="Saved history search text"
              bind:value={historyText}
              onchange={() => setHistoryField("text", historyText)}
            />
          </label>
          <label class="flex min-w-0 flex-col gap-1">
            <span class="text-ui-meta text-muted-foreground">Author</span>
            <input
              class="h-7 w-full rounded-lg border border-border bg-black/5 px-2 text-ui-base text-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
              type="text"
              aria-label="Saved history author filter"
              bind:value={historyAuthor}
              onchange={() => setHistoryField("author", historyAuthor)}
            />
          </label>
          <label class="flex min-w-0 flex-col gap-1">
            <span class="text-ui-meta text-muted-foreground">Path</span>
            <input
              class="h-7 w-full rounded-lg border border-border bg-black/5 px-2 font-mono text-ui-meta text-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
              type="text"
              aria-label="Saved history path filter"
              bind:value={historyPath}
              onchange={() => setHistoryField("path", historyPath)}
            />
          </label>
        </div>
        <div class="flex items-center gap-2">
          <Button variant="outline" class="h-7 rounded-full px-3 text-ui-meta" type="button" onclick={resetHistoryPrefs}>
            Clear saved state
          </Button>
          <span class="{ROW_DESC}">Also clears the repo's saved selection and detail pane.</span>
        </div>
      </div>
    {:else if row.render === "repo-colors"}
      <div class="flex flex-col gap-2">
        <span class="flex min-w-0 flex-col gap-0.5">
          <span id={`settings-${row.id}-label`} class={ROW_TITLE}>{row.title}</span>
          <span class={ROW_DESC}>
            Pattern → color rules for the commit graph (first match wins; the Stats panel edits the same list).
          </span>
        </span>
        {#if branchRules.length === 0}
          <p class="m-0 {ROW_DESC}">No color rules for this repository yet.</p>
        {:else}
          <ul class="m-0 flex list-none flex-col gap-1 p-0" role="list" aria-label="Branch color rules">
            {#each branchRules as rule, i (rule.pattern)}
              <li class="flex min-w-0 items-center justify-between gap-3 rounded-md border border-border px-2.5 py-1.5">
                <span class="flex min-w-0 items-center gap-2">
                  <span
                    class="size-3.5 shrink-0 rounded-full border border-border"
                    style="background: {rule.color}"
                    aria-hidden="true"
                  ></span>
                  <span class="min-w-0 truncate font-mono text-ui-meta text-foreground" title={rule.pattern}>{rule.pattern}</span>
                </span>
                <span class="flex flex-none items-center gap-2">
                  <span class="{ROW_DESC} font-mono" title={rule.color}>{rule.color}</span>
                  <Hint label={`Remove the ${rule.pattern} rule`}>
                    {#snippet child({ props })}
                      <Button
                        {...props}
                        variant="ghost"
                        size="icon-xs"
                        type="button"
                        aria-label={`Remove branch color rule ${rule.pattern}`}
                        onclick={() => removeBranchRule(i)}
                      >
                        {#if closeIcon}
                          <Icon icon={closeIcon} size={12} />
                        {:else}
                          ×
                        {/if}
                      </Button>
                    {/snippet}
                  </Hint>
                </span>
              </li>
            {/each}
          </ul>
        {/if}
        <div class="flex flex-wrap items-center gap-2">
          <input
            class="h-7 w-40 rounded-lg border border-border bg-black/5 px-2 font-mono text-ui-meta text-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
            type="text"
            placeholder="pattern (e.g. feature/*)"
            aria-label="New branch color rule pattern"
            bind:value={rulePattern}
          />
          <input
            class="h-7 w-28 rounded-lg border border-border bg-black/5 px-2 font-mono text-ui-meta text-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
            type="text"
            placeholder="color"
            aria-label="New branch color rule color"
            bind:value={ruleColor}
          />
          <Button
            variant="outline"
            class="h-7 rounded-full px-3 text-ui-meta"
            type="button"
            disabled={rulePattern.trim() === "" || ruleColor.trim() === ""}
            onclick={addBranchRule}
          >
            Add rule
          </Button>
        </div>
      </div>
    {:else if row.render === "keybinds"}
      <div class="flex flex-col gap-2">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <span class="flex min-w-0 flex-col gap-0.5">
            <span id={`settings-${row.id}-label`} class={ROW_TITLE}>{row.title}</span>
            <span class={ROW_DESC}>{resolveText(row.description ?? "")}</span>
          </span>
          <div class="relative flex w-full max-w-xs min-w-40 flex-none items-center">
            {#if searchIcon}
              <span class="pointer-events-none absolute left-2 top-1/2 -translate-y-1/2 text-muted-foreground">
                <Icon icon={searchIcon} size={13} />
              </span>
            {/if}
            <input
              class="h-7 w-full rounded-lg border border-border bg-black/5 pl-7 pr-2 text-ui-base text-foreground placeholder:text-muted-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
              type="text"
              placeholder="Filter commands…"
              aria-label="Filter commands"
              bind:value={keybindQuery}
              onkeydown={(event) => {
                // Escape clears the filter first (dialog closes second).
                if (event.key === "Escape" && keybindQuery !== "") {
                  event.preventDefault();
                  event.stopPropagation();
                  keybindQuery = "";
                }
              }}
            />
          </div>
        </div>

        {#if pendingCombo !== null && pendingWarning !== null}
          <!-- Inline conflict warning: shown BEFORE the binding applies;
               "Use anyway" applies it, any re-capture replaces it. -->
          <p
            class="m-0 flex flex-wrap items-center gap-x-3 gap-y-1 rounded-lg border border-border bg-muted/40 px-3 py-2 {ROW_DESC}"
            role="alert"
          >
            <span class="min-w-0 flex-1 text-foreground">{conflictWarning(pendingWarning)}.</span>
            <span class="flex flex-none items-center gap-2">
              <Button variant="outline" class="h-7 rounded-full px-3 text-ui-meta" type="button" onclick={confirmPendingBinding}>
                Use anyway
              </Button>
              <Button variant="ghost" class="h-7 rounded-full px-3 text-ui-meta" type="button" onclick={cancelCapture}>
                Cancel
              </Button>
            </span>
          </p>
        {/if}

        {#if keybindSections.length === 0}
          <p class="m-0 rounded-xl border border-dashed border-border px-4 py-6 text-center {ROW_DESC}">
            No commands match “{keybindQuery}”.
          </p>
        {:else}
          {#each keybindSections as section (section.name)}
            <section class="flex flex-col gap-1" aria-label={`${section.name} commands`}>
              <h4 class="m-0 pt-2 text-ui-meta font-semibold uppercase tracking-wide text-muted-foreground">
                {section.name}
              </h4>
              {#each section.entries as entry (entry.command.id)}
                <div class="flex items-center justify-between gap-3 rounded-lg border border-border bg-card/40 px-3 py-1.5">
                  <span class="min-w-0 flex-1 truncate text-sm text-foreground" title={entry.command.title}>
                    {entry.command.title}
                  </span>
                  <span class="flex flex-none items-center gap-1.5">
                    {#if isOverride(entry.command.id)}
                      <span class="rounded-full bg-primary/10 px-1.5 py-px text-ui-micro text-primary-ink">custom</span>
                    {/if}
                    <!-- The capture control: shows the binding when idle,
                         "Press keys…" while armed; captures on keydown. -->
                    <button
                      type="button"
                      class="min-w-28 cursor-pointer rounded-md border border-border bg-muted/50 px-2.5 py-1 text-center text-ui-meta text-foreground transition-colors hover:border-ring/50 hover:bg-muted focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary {capturing === entry.command.id ? 'border-primary bg-background' : ''}"
                      aria-label={`Change shortcut for ${entry.command.title}`}
                      aria-pressed={capturing === entry.command.id}
                      onclick={(event) => {
                        startCapture(entry.command.id);
                        (event.currentTarget as HTMLButtonElement).focus();
                      }}
                      onkeydown={(event) => onCaptureKeydown(event, entry.command.id)}
                    >
                      {#if capturing === entry.command.id}
                        Press keys… (Esc cancels)
                      {:else if entry.display !== null}
                        <Kbd>{entry.display}</Kbd>
                      {:else}
                        Unbound
                      {/if}
                    </button>
                    <Hint label="Restore the default shortcut">
                      {#snippet child({ props })}
                        <Button
                          {...props}
                          variant="ghost"
                          size="icon-xs"
                          type="button"
                          class="text-muted-foreground hover:bg-accent hover:text-accent-foreground"
                          aria-label={`Reset shortcut for ${entry.command.title}`}
                          disabled={keybindMap[entry.command.id] === undefined}
                          onclick={() => clearOneBinding(entry.command.id)}
                        >
                          {#if closeIcon}
                            <Icon icon={closeIcon} size={12} />
                          {:else}
                            ×
                          {/if}
                        </Button>
                      {/snippet}
                    </Hint>
                  </span>
                </div>
              {/each}
            </section>
          {/each}
          <p class="m-0 {ROW_DESC}">
            {keybindMatchCount}
            {keybindMatchCount === 1 ? "command" : "commands"}
          </p>
        {/if}
      </div>
    {:else if row.render === "inspector"}
      <div class="inspector flex flex-col gap-2">
        <div class="inspector-head flex flex-wrap items-center justify-between gap-2">
          <span class={ROW_TITLE}>
            Local storage ({entries.length}
            {entries.length === 1 ? "key" : "keys"})
          </span>
          <span class="flex flex-none gap-2">
            <Button variant="outline" class="rounded-full" type="button" onclick={rescan}>
              Refresh
            </Button>
            <Button variant="outline" class="rounded-full" type="button" onclick={() => void copyDiagnostics()}>
              Copy diagnostics
            </Button>
          </span>
        </div>
        {#if entries.length === 0}
          <p class="m-0 rounded-xl border border-dashed border-border px-4 py-3 {ROW_DESC}">
            No “{APP_KEY_PREFIX}” entries in local storage.
          </p>
        {:else}
          <ul class="m-0 flex list-none flex-col gap-1 p-0" role="list" aria-label="Stored app settings">
            {#each entries as entry (entry.key)}
              <li>
                <Collapsible.Root class="rounded-md border border-border bg-muted/30">
                  <Collapsible.Trigger
                    class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-md px-2.5 py-1.5 text-left hover:bg-muted focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary"
                  >
                    <span class="min-w-0 truncate font-mono text-ui-meta text-foreground">{entry.key}</span>
                    <Icon icon={iconChevronDown} size={14} />
                  </Collapsible.Trigger>
                  <Collapsible.Content class="border-t border-border px-2.5 py-1.5">
                    <pre class="m-0 max-h-40 overflow-auto whitespace-pre-wrap break-all font-mono text-ui-micro text-muted-foreground">{prettyValue(entry.value)}</pre>
                  </Collapsible.Content>
                </Collapsible.Root>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    {/if}
  {/each}
{/snippet}


{#snippet body()}
  {#if searching}
    <section aria-label="Search results" class="flex flex-col gap-4">
      <div class="flex flex-col gap-0.5 pb-1">
        <h3 class="m-0 text-sm font-semibold text-foreground">Search results</h3>
        <p class="m-0 {ROW_DESC}">
          {#if searchResults.length === 0}
            Nothing matches “{query}”.
          {:else}
            {searchResultCount}
            {searchResultCount === 1 ? "setting" : "settings"} in
            {searchResults.length}
            {searchResults.length === 1 ? "section" : "sections"}
          {/if}
        </p>
      </div>
      {#if searchResults.length === 0}
        <p class="m-0 rounded-xl border border-dashed border-border px-4 py-6 text-center {ROW_DESC}">
          Try “wrap”, “theme”, “fetch”, “terminal”, “keys” or “updates”.
        </p>
      {:else}
        {#each searchResults as group (group.section.id)}
          <section class="flex flex-col gap-2" aria-label={group.section.label}>
            <h4 class="m-0 text-ui-meta font-semibold uppercase tracking-wide text-muted-foreground">
              {group.section.label}
            </h4>
            {@render renderRows(group.rows)}
          </section>
        {/each}
      {/if}
    </section>
  {:else}
    <!-- {#key} replays the entrance per section switch: 150ms,
         transform+opacity only; reduced-motion collapses globally. -->
    {#key activeSection.id}
      <section aria-labelledby="settings-section-heading" class="flex animate-in flex-col gap-2 fade-in-0 slide-in-from-bottom-1 duration-150">
        <div id="settings-section-heading" class="flex items-center gap-2.5 pb-2">
          {#if activeSectionIcon}
            <span class="flex size-7 flex-none items-center justify-center rounded-lg bg-primary/10 text-primary-ink">
              <Icon icon={activeSectionIcon} size={15} />
            </span>
          {/if}
          <div class="flex min-w-0 flex-col gap-0.5">
            <h3 class="m-0 text-base font-semibold text-foreground">{activeSection.label}</h3>
            <p class="m-0 {ROW_DESC}">{activeSection.blurb}</p>
          </div>
        </div>
        {#if activeSection.intro}
          <p class="m-0 {ROW_DESC}">{activeSection.intro}</p>
        {/if}
        {@render renderRows(activeSection.rows)}
        {#if activeSection.outro}
          <p class="m-0 {ROW_DESC}">{activeSection.outro}</p>
        {/if}
      </section>
    {/key}
  {/if}
{/snippet}

{#if embedded === "section"}
  <!-- Phone: one section fills the tab (the shell draws the app bar). -->
  <section
    class="flex min-h-0 flex-1 flex-col"
    aria-labelledby="settings-section-heading"
    data-testid="phone-settings-section"
  >
    <div class="min-h-0 flex-1 overflow-y-auto px-4 py-4 pb-8">
      {@render body()}
    </div>
  </section>
{:else if embedded === "list"}
  <!-- Phone: the hub's first level — search over a full-width section list. -->
  <section class="flex min-h-0 flex-1 flex-col" aria-label="Settings" data-testid="phone-settings-list">
    <div class="relative flex-none px-4 pt-2 pb-1">
      {#if searchIcon}
        <span class="pointer-events-none absolute left-7 top-1/2 -translate-y-1/2 text-muted-foreground">
          <Icon icon={searchIcon} size={18} />
        </span>
      {/if}
      <input
        bind:this={searchEl}
        bind:value={query}
        class="h-11 w-full rounded-full border border-border bg-black/5 pl-11 pr-10 text-[1rem] text-foreground placeholder:text-muted-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
        type="search"
        placeholder="Search settings"
        aria-label="Search settings"
        onkeydown={onSearchKeydown}
      />
    </div>
    <div class="min-h-0 flex-1 overflow-y-auto px-2 pb-8">
      {#if searching}
        <div class="px-2">
          {@render body()}
        </div>
      {:else}
        <ul class="m-0 flex list-none flex-col gap-0.5 p-0">
          {#each sections as item (item.id)}
            {@const itemIcon = appIcon(item.icon)}
            <li>
              <button
                class="flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
                type="button"
                onclick={() => selectSection(item.id)}
                data-phone-settings-section={item.id}
              >
                <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
                  {#if itemIcon}<Icon icon={itemIcon} size={22} />{/if}
                </span>
                <span class="flex min-w-0 flex-1 flex-col gap-0.5">
                  <span class="text-[1rem] leading-5 font-medium">{item.label}</span>
                  <span class="line-clamp-2 text-sm leading-5 text-muted-foreground">{item.blurb}</span>
                </span>
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  </section>
{:else if open}
  <Dialog.Root bind:open>
    <!--
      z-40 band: the settings hub is the only dialog that SPAWNS other dialogs
      (appearance customizer, AI settings, About). Those keep the default z-50,
      so they always stack above the hub no matter which portal mounted first.
    -->
    <Dialog.Content
      class="flex h-[min(38rem,calc(100dvh_-_2rem))] w-[min(52rem,calc(100vw_-_2rem))] max-w-none flex-col gap-0 overflow-hidden p-0 text-popover-foreground sm:max-w-none z-40"
      overlayClass="z-40 bg-black/40"
      role="dialog"
      aria-modal="true"
      aria-labelledby="settings-title"
      aria-describedby="settings-description"
      showCloseButton={false}
      escapeKeydownBehavior="ignore"
      interactOutsideBehavior="ignore"
      onkeydown={onKeydown}
    >
      <header class="flex flex-none items-center gap-4 border-b border-border px-5 py-3">
        <Dialog.Title id="settings-title" class="m-0 shrink-0 font-semibold text-foreground">Settings</Dialog.Title>
        <!-- Search lives in the header: the dialog's fast path gets full width
             while the rail stays a pure section list. -->
        <div class="relative ml-auto w-full max-w-xs min-w-40">
          {#if searchIcon}
            <span class="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-muted-foreground">
              <Icon icon={searchIcon} size={13} />
            </span>
          {/if}
          <input
            bind:this={searchEl}
            bind:value={query}
            class="h-7 w-full rounded-lg border border-border bg-black/5 pl-7 pr-12 text-ui-base text-foreground placeholder:text-muted-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary dark:bg-black/20"
            type="text"
            placeholder="Search settings…"
            aria-label="Search settings"
            onkeydown={onSearchKeydown}
          />
          {#if query !== ""}
            <button
              type="button"
              class="absolute right-0.5 top-1/2 flex size-6 -translate-y-1/2 cursor-pointer items-center justify-center rounded-full text-muted-foreground hover:text-foreground focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary [&_svg:not([class*='size-'])]:size-3"
              aria-label="Clear search"
              onclick={() => (query = "")}
            >
              {#if closeIcon}
                <Icon icon={closeIcon} size={12} />
              {:else}
                ×
              {/if}
            </button>
          {:else}
            <Kbd class="absolute right-2 top-1/2 -translate-y-1/2">/</Kbd>
          {/if}
        </div>
        <Button variant="ghost" size="icon" class="flex-none rounded-full text-muted-foreground" type="button" aria-label="Close settings" onclick={close}>
          {#if closeIcon}
            <Icon icon={closeIcon} size={16} />
          {:else}
            ×
          {/if}
        </Button>
      </header>

      <div class="flex min-h-0 flex-1">
        <!-- Sticky section nav: pure section list (search lives in the header) -->
        <nav
          class="flex w-44 flex-none flex-col gap-0.5 overflow-y-auto border-r border-border bg-muted/30 px-2 py-3"
          aria-label="Settings sections"
        >
          {#each sections as section (section.id)}
            {@const sectionIcon = appIcon(section.icon)}
            {@const isActive = active === section.id && !searching}
            <button
              id={`settings-nav-${section.id}`}
              class="relative flex w-full cursor-pointer items-center gap-2 rounded-lg px-2.5 py-1.5 text-left text-sm transition-colors {isActive
                ? 'bg-accent font-medium text-accent-foreground'
                : 'text-muted-foreground hover:bg-muted hover:text-foreground'} focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary"
              type="button"
              aria-current={isActive ? "true" : undefined}
              onclick={() => selectSection(section.id)}
              onkeydown={onNavKeydown}
            >
              {#if isActive}
                <!-- Left edge indicator: the activity-rail's active language. -->
                <span class="absolute -left-2 top-1/2 h-4 w-0.5 -translate-y-1/2 rounded-full bg-primary" aria-hidden="true"></span>
              {/if}
              {#if sectionIcon}
                <span class="flex-none {isActive ? 'text-primary-ink' : 'text-muted-foreground/80'}">
                  <Icon icon={sectionIcon} size={15} />
                </span>
              {/if}
              <span class="truncate">{section.label}</span>
            </button>
          {/each}
        </nav>

        <!-- Content pane (the only scroller) -->
        <div class="min-h-0 flex-1 overflow-y-auto px-5 py-4">
          {@render body()}
        </div>
      </div>

      <!-- Footer: the quiet close. Description (aria-describedby target) on
           the left, keyboard hints on the right. -->
      <footer class="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 border-t border-border px-5 py-2">
        <p id="settings-description" class="m-0 text-ui-meta text-muted-foreground">
          Every app-wide preference in one place. Changes apply immediately.
        </p>
        <p class="m-0 flex flex-none items-center gap-1 text-ui-meta text-muted-foreground" aria-hidden="true">
          <Kbd class="text-ui-micro">/</Kbd>
          <span>search</span>
          <span class="text-border">·</span>
          <Kbd class="text-ui-micro">Esc</Kbd>
          <span>close</span>
        </p>
      </footer>
    </Dialog.Content>
  </Dialog.Root>
{/if}

<ConfirmDialog
  bind:open={resetOpen}
  title="Reset all app settings?"
  message="Every “mygitui.*” entry in local storage is cleared. The global settings re-default immediately; the other stores re-read their defaults on the next launch. Repositories on disk are not touched."
  confirmLabel="Reset settings"
  danger
  onConfirm={resetAllSettings}
/>

<ConfirmDialog
  bind:open={reloadOpen}
  title="Reload to finish the import?"
  message="The imported settings are stored, but most panels read their settings once at launch. Reload now to apply everything (open editors with unsaved changes keep their files on disk; only unsaved buffer edits are lost). You can also reload later — restarting the app applies the same settings."
  confirmLabel="Reload now"
  onConfirm={reloadNow}
/>

<!-- Import file picker (hidden; the Advanced row's button opens it). -->
<input
  bind:this={importEl}
  type="file"
  accept="application/json,.json"
  class="hidden"
  aria-label="Import settings file"
  onchange={(event) => void onImportFile(event)}
/>
