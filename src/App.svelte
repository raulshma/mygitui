<script lang="ts">
  /**
   * mygitui application shell (M1): tab strip over open repositories + a
   * per-tab status summary stub (full panels — working copy, diff, history —
   * land later in M1). With no tabs open, the home area lists recent
   * repositories; clicking one (or dropping a folder / passing CLI paths)
   * opens it as a tab via the tab store.
   */
  import { onMount, tick, untrack } from "svelte";
  import { onBackButtonPress } from "@tauri-apps/api/app";
  import { listen } from "@tauri-apps/api/event";
  import { invoke } from "@tauri-apps/api/core";
  import { initTheme } from "$lib/theme";
  import { appearance } from "$lib/theme/appearance.svelte";
  import { startMenuColor } from "$lib/theme/menu-color";
  import { startIconSets } from "$lib/components/icons/library.svelte";
  import { isTauri, listenDragDrop } from "$lib/entry/dragdrop";
  import { initDeepLinks } from "$lib/entry/deeplink";
  import {
    initFollowDevice,
    publishFocusedPath,
  } from "$lib/presence/follow";
  import { canAppLock, getAppLockEnabled } from "$lib/android/lock";
  import { isAndroidWebView, routeBack, type BackHost } from "$lib/entry/backNav";
  import {
    device,
    primeDeviceMode,
    startDeviceMode,
  } from "$lib/layout/device.svelte";
  import { phoneNav } from "$lib/layout/phoneNav.svelte";
  import { backgroundApp } from "$lib/android/shell";
  import LockScreen from "$lib/android/LockScreen.svelte";
  import { pickFolder, remotePollSetPaused } from "$lib/ipc/client";
  import { servingWsClient } from "$lib/ipc/hosts";
  import {
    openTab,
    parseHostUri,
    parseSshUri,
    recentRepos,
    refreshStatus,
    restoreSession,
    retryHostTab,
    retryRemoteTab,
    startTabEvents,
    tabStore,
  } from "$lib/stores/tabs.svelte";
  import { opStore } from "$lib/stores/ops.svelte";
  import { retainClock } from "$lib/stores/clock.svelte";
  import { syncWindowTitle } from "$lib/stores/windowTitle.svelte";
  import { flushSplits, layouts } from "$lib/layout";
  import { startWidthMode, stopWidthMode } from "$lib/layout/widthMode.svelte";
  import { flushHistoryPrefs } from "$lib/stores/historyPrefs";
  import { flushWorkspaceSessions } from "$lib/stores/workspaceSession.svelte";
  import { issueSubscriptions } from "$lib/issues/subscriptions.svelte";
  import { appSettings } from "$lib/state/appSettings.svelte";
  import { syncGithubSettings } from "$lib/state/githubSync";
  import OverviewToggle from "$lib/overview/OverviewToggle.svelte";
  import MachineFilesToggle from "$lib/components/machines/MachineFilesToggle.svelte";
  import { machineFilesPrefs } from "$lib/stores/machineFilesPrefs.svelte";
  import CommandPaletteButton from "$lib/components/layout/CommandPaletteButton.svelte";
  import { overviewStore, wipeLegacyAgentKeys } from "$lib/overview/overviewStore.svelte";
  import {
    deviceInputFromProfile,
    normalizeRemoteDeviceColor,
    parsePollSecs,
    remoteDevices,
    startRemoteDeviceEvents,
    POLL_SECS_DEFAULT,
    POLL_SECS_MAX,
    POLL_SECS_MIN,
    PROMPT_TIMEOUT_MS,
    REMOTE_DEVICE_COLOR_PRESETS,
  } from "$lib/stores/remoteDevices.svelte";
  import { toast } from "$lib/toast";
  import Toaster from "$lib/components/Toaster.svelte";
  import RecoveryDialog from "$lib/components/RecoveryDialog.svelte";
  import { installRecoveryListener } from "$lib/recovery/recoveryStore.svelte";
  import TabStrip from "$lib/components/TabStrip.svelte";
  import StatusBar from "$lib/components/layout/StatusBar.svelte";
  import TitleBar from "$lib/components/layout/TitleBar.svelte";
  import AppBarMenu from "$lib/components/layout/AppBarMenu.svelte";
  import ThemeToggle from "$lib/components/ThemeToggle.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { formatRelativeTime } from "$lib/git/format";
  import iconBrand from "@ktibow/iconset-material-symbols/account-tree";
  import iconAdd from "@ktibow/iconset-material-symbols/add";
  import iconDevices from "@ktibow/iconset-material-symbols/devices";
  import iconEdit from "@ktibow/iconset-material-symbols/edit";
  import iconChevronDown from "@ktibow/iconset-material-symbols/expand-more";
  import iconSettings from "@ktibow/iconset-material-symbols/settings";
  import iconBack from "@ktibow/iconset-material-symbols/arrow-back-rounded";
  import iconMore from "@ktibow/iconset-material-symbols/more-vert";
  import iconFolderOpen from "@ktibow/iconset-material-symbols/folder-open";
  import iconSwap from "@ktibow/iconset-material-symbols/swap-horiz";
  import iconHome from "@ktibow/iconset-material-symbols/home-rounded";
  import iconTune from "@ktibow/iconset-material-symbols/tune";
  import iconClose from "@ktibow/iconset-material-symbols/close";
  import { showMenuAtElement, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import PhoneAppBar from "$lib/components/phone/PhoneAppBar.svelte";
  // Startup: the popout-only views below are dynamically imported inside
  // the popout branch — the main window never renders them, so their
  // module trees (history graph, file-history, popout panels) stay out of
  // the launch-critical graph.
  // M4 F1: panel popout query contract (?panel=diff|history&repo=<id>).
  import { parsePopoutQuery } from "$lib/layout/popout";
  // M4 F2: global keybind engine + palette execution entry point.
  import { startKeybinds, primaryModifierLabel } from "$lib/palette/keybinds";
  import { executeCommandById, isPaletteOpen, togglePalette } from "$lib/palette/palette.svelte";
  import { isSwitcherOpen } from "$lib/stores/switcher.svelte";
  import { contextMenu } from "$lib/components/menu/contextMenuStore.svelte";
  import { exportDestination } from "$lib/stores/exportDestination.svelte";
  import { isShortcutsOpen } from "$lib/components/help/shortcuts.svelte";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import AiHealthChip from "$lib/components/ai/AiHealthChip.svelte";
  import FloatingAssistant from "$lib/components/ai/FloatingAssistant.svelte";
  import UpdateChip from "$lib/components/UpdateChip.svelte";
  import PwaChip from "$lib/components/PwaChip.svelte";
  import { updater } from "$lib/stores/updater.svelte";
  import { hostDiscovery } from "$lib/stores/hostDiscovery.svelte";
  import type { DeviceProfile } from "$lib/ipc/types";
  import { closedDialog, openDialog, type DialogState } from "$lib/state/dialog";
  import type { SectionId } from "$lib/components/settings/SettingsDialog.svelte";
  import { describeError } from "$lib/errors";

  /**
   * Overlay lazy-mounting: the dialogs below mount on first need instead of
   * at launch, keeping the launch-critical module graph and live DOM small.
   * Each holds its own module-chunk promise; once an overlay has opened, it
   * stays mounted (bind:open just toggles), so close animations keep playing
   * and reopen is instant. Local Tauri chunks load in ~1-2 ms on first open,
   * so we intentionally avoid idle pre-warming (which previously parsed, JIT-
   * compiled, and mounted all 12+ dialogs right after boot).
   */

  /**
   * One lazy overlay: its chunk is imported on first `chunk()` call (open
   * signal) and cached, and `landed` stays true from then on so a closed
   * overlay stays mounted (close animations, instant reopen).
   *
   * `landed` flips from the chunk's resolution callback, never from inside
   * `chunk()` itself: the template calls `chunk()` in its `{#await}`
   * expression, and a state write there throws `state_unsafe_mutation`
   * (Svelte forbids writes during template evaluation).
   */
  const OVERLAY_UNMOUNT_DELAY_MS = 250;

  function lazyOverlay<T>(load: () => Promise<T>, isOpen?: () => boolean) {
    let promise: Promise<T> | null = null;
    let landed = $state(false);
    let mod = $state.raw<T | null>(null);
    let unmountTimer: ReturnType<typeof setTimeout> | null = null;

    if (isOpen) {
      $effect(() => {
        const openNow = isOpen();
        const shouldUnmount = appSettings.unmountClosedOverlays;
        if (openNow) {
          if (unmountTimer !== null) {
            clearTimeout(unmountTimer);
            unmountTimer = null;
          }
          if (mod !== null && !landed) {
            landed = true;
          }
          return;
        }
        if (!shouldUnmount) {
          if (unmountTimer !== null) {
            clearTimeout(unmountTimer);
            unmountTimer = null;
          }
          return;
        }
        if (landed && unmountTimer === null) {
          unmountTimer = setTimeout(() => {
            unmountTimer = null;
            if (!isOpen() && appSettings.unmountClosedOverlays) {
              landed = false;
            }
          }, OVERLAY_UNMOUNT_DELAY_MS);
        }
        return () => {
          if (unmountTimer !== null) {
            clearTimeout(unmountTimer);
            unmountTimer = null;
          }
        };
      });
    }

    return {
      chunk: (): Promise<T> => {
        if (!promise) {
          const next = load().then(
            (resolved) => {
              mod = resolved;
              landed = true;
              return resolved;
            },
            (err) => {
              if (promise === next) promise = null;
              throw err;
            },
          );
          promise = next;
        }
        return promise;
      },
      get landed(): boolean {
        return landed;
      },
      get module(): T | null {
        return mod;
      },
    };
  }

  const overviewOverlay = lazyOverlay(() => import("$lib/overview/OverviewView.svelte"));
  const machineFilesOverlay = lazyOverlay(
    () => import("$lib/components/machines/MachineFilesView.svelte"),
  );
  const switcherOverlay = lazyOverlay(
    () => import("$lib/components/QuickSwitcher.svelte"),
    () => isSwitcherOpen(),
  );
  const paletteOverlay = lazyOverlay(
    () => import("$lib/components/CommandPalette.svelte"),
    () => isPaletteOpen(),
  );
  const contextMenuOverlay = lazyOverlay(
    () => import("$lib/components/menu/ContextMenu.svelte"),
    () => contextMenu.open,
  );
  const cloneOverlay = lazyOverlay(
    () => import("$lib/components/CloneDialog.svelte"),
    () => cloneOpen,
  );
  const openFolderOverlay = lazyOverlay(
    () => import("$lib/components/OpenFolderDialog.svelte"),
    () => folderDialogOpen,
  );
  const exportDestinationOverlay = lazyOverlay(
    () => import("$lib/components/header/ExportDestinationDialog.svelte"),
    () => exportDestination.request !== null,
  );
  const addDeviceOverlay = lazyOverlay(
    () => import("$lib/components/AddDeviceDialog.svelte"),
    () => addDevice.open,
  );
  const hostKeyOverlay = lazyOverlay(
    () => import("$lib/components/HostKeyDialog.svelte"),
    () => Boolean(remoteDevices.hostkeyPending),
  );
  const deviceAuthOverlay = lazyOverlay(
    () => import("$lib/components/DeviceAuthDialog.svelte"),
    () => Boolean(remoteDevices.authPending),
  );
  const confirmOverlay = lazyOverlay(
    () => import("$lib/components/safety/ConfirmDialog.svelte"),
    () => removeDeviceOpen,
  );
  const hostSetupOverlay = lazyOverlay(
    () => import("$lib/components/hosts/HostSetupWizard.svelte"),
    () => hostSetupOpen,
  );
  const appearanceOverlay = lazyOverlay(
    () => import("$lib/components/AppearanceDialog.svelte"),
    () => appearanceOpen,
  );
  const settingsOverlay = lazyOverlay(
    () => import("$lib/components/settings/SettingsDialog.svelte"),
    () => settingsOpen,
  );
  const shortcutsOverlay = lazyOverlay(
    () => import("$lib/components/help/ShortcutsOverlay.svelte"),
    () => isShortcutsOpen(),
  );
  const aiResultOverlay = lazyOverlay(
    () => import("$lib/components/ai/AiResultDialog.svelte"),
    () => aiResultOpen,
  );
  // Overview device-section panels: only rendered inside the devices
  // section (detail browser / paired-hosts list), so they stay out of the
  // boot graph until that section first paints them.
  const deviceBrowserOverlay = lazyOverlay(
    () => import("$lib/components/DeviceBrowser.svelte"),
    () => deviceDetailId !== null,
  );
  const hostsPanelOverlay = lazyOverlay(
    () => import("$lib/components/HostsPanel.svelte"),
    () => !deviceDetail && showOverview,
  );
  // The phone shell's destination screens (Home, Machines, Settings and
  // the details pushed over them); lazy like the Overview it stands in
  // for, so desktop never loads it.
  const phoneShellOverlay = lazyOverlay(
    () => import("$lib/components/phone/PhoneShell.svelte"),
  );
  const repoSwitcherOverlay = lazyOverlay(
    () => import("$lib/components/phone/RepoSwitcherSheet.svelte"),
    () => repoSwitcherOpen,
  );

  /**
   * M4 F1 popout contract: a window opened with
   * `?panel=diff|history&repo=<repoId>` renders only that panel (with its
   * own store wiring) instead of the tab shell. Parsed once at startup.
   */
  const popout = parsePopoutQuery(
    typeof location !== "undefined" ? location.search : "",
  );
  if (popout !== null) {
    // Popouts render one panel and never restore the session — clear the
    // launch-hold flags so a popout-side `launching` reader can never
    // wedge (registry #13; `restoreSession` is main-window-only).
    tabStore.skipRestore();
  }

  // Customizer (shadcn style/base/theme/fonts/...): storage → DOM during
  // component init — before any paint — so a persisted appearance never
  // flashes the defaults. Must never break startup; failures log and move
  // on. (Menu/icon wiring follows in onMount below.)
  try {
    appearance.init();
  } catch (err) {
    console.error("[mygitui] appearance init failed:", err);
  }

  // Which shell renders — desktop or phone — must be known before the
  // first paint (a later flip would flash the other layout); onMount
  // keeps it current from here.
  primeDeviceMode();

  // Zero-tab landing (or persisted Overview over open tabs): kick the
  // Overview chunk during init so it loads before #app-splash dismisses and
  // never flashes blank. Popouts and restoring sessions skip this; tabs-open
  // sessions warm Overview on idle via overlayWarmers instead. The phone
  // shell has its own landing (no Overview dashboard), warmed the same way.
  const needsOverviewAtBoot =
    popout === null &&
    !tabStore.restoring &&
    (tabStore.tabs.length === 0 || overviewStore.enabled);
  if (needsOverviewAtBoot && !device.phone) {
    void overviewOverlay.chunk().catch(() => {});
  }
  if (popout === null && !tabStore.restoring && device.phone) {
    void phoneShellOverlay.chunk().catch(() => {});
  }
  // Same for a persisted-active Machine files screen (ADR 0011).
  if (popout === null && !tabStore.restoring && machineFilesPrefs.enabled) {
    void machineFilesOverlay.chunk().catch(() => {});
  }

  /** Clone-dialog visibility (Overview's "Clone repository…" button). */
  let cloneOpen = $state(false);

  /** Browser-bundle Host folder-picker visibility ("Add folder…"). */
  let folderDialogOpen = $state(false);
  /** Pending promise resolver for in-flight `pickFolderViaDialog`. */
  let folderPickResolve: ((path: string | null) => void) | null = null;

  /**
   * Browser-bundle `pickFolder` stand-in: opens the Host path dialog
   * and resolves with the picked folder (or `null` on cancel). The
   * modal dialog blocks competing openers, so one pending pick at a
   * time is sufficient.
   */
  function pickFolderViaDialog(): Promise<string | null> {
    return new Promise((resolve) => {
      folderPickResolve = resolve;
      folderDialogOpen = true;
    });
  }

  /** Settles a pending dialog pick (dialog callbacks + Android back). */
  function settleFolderPick(path: string | null): void {
    folderDialogOpen = false;
    folderPickResolve?.(path);
    folderPickResolve = null;
  }

  /** Platform-correct folder picker for every "open folder" caller. */
  async function pickFolderForUi(): Promise<string | null> {
    if (isTauri()) return pickFolder();
    if (servingWsClient()) return pickFolderViaDialog();
    return null;
  }

  /** Shared AI result dialog (M13, `ai-show-result`): headless AI runs
   * (palette commands, context-menu features without a home panel) present
   * their output here.
   */
  let aiResultOpen = $state(false);
  let aiResult = $state<{ title: string; text: string; meta?: string } | null>(null);

  /** Appearance customizer (opened by the palette / ThemeToggle menu). */
  let appearanceOpen = $state(false);

  /** Settings hub (opened by the palette / TabStrip gear / Ctrl+Comma / AI shortcuts). */
  let settingsOpen = $state(false);
  let settingsSection = $state<SectionId>("general");
  /**
   * Re-opens the Settings destination's section on the phone: the
   * destination keeps its own section state, so asking for the same
   * section again needs a fresh signal.
   */
  let settingsNonce = $state(0);

  /**
   * Opens the settings hub however the shell presents it: a dialog over
   * the desktop shell, the Settings destination on the phone.
   */
  function openSettings(section: SectionId = "general"): void {
    settingsSection = section;
    if (device.phone && popout === null) {
      // The phone shell only mounts outside a repository, so leaving
      // the repo (or Machine files) first is what puts Settings on
      // screen now — deferred would show nothing until Back.
      if (inRepo || showMachineFiles) tabStore.showRecentRepos();
      settingsNonce += 1;
      phoneNav.setTab("settings");
      return;
    }
    settingsOpen = true;
  }

  /** The phone's repository switcher sheet (the repo screen's title opens it). */
  let repoSwitcherOpen = $state(false);

  /** The repository screen's overflow menu (the phone has no title-bar controls). */
  function repoOverflowMenu(anchor: Element): void {
    const tab = tabStore.active;
    const entries: MenuEntry[] = [
      { id: "switch", label: "Switch repository", icon: iconSwap, run: () => (repoSwitcherOpen = true) },
      { id: "all", label: "All repositories", icon: iconHome, run: () => tabStore.showRecentRepos() },
      { separator: true },
      {
        id: "machine-files",
        label: "Machine files",
        icon: iconFolderOpen,
        run: () => machineFilesPrefs.setEnabled(true),
      },
      { id: "settings", label: "Settings", icon: iconTune, run: () => openSettings("general") },
    ];
    if (tab) {
      entries.push({ separator: true }, {
        id: "close",
        label: "Close repository",
        icon: iconClose,
        run: () => tabStore.closeTab(tab.id),
      });
    }
    showMenuAtElement(anchor, entries, { align: "end" });
  }

  // --- Remote devices (SSH) -------------------------------------------------

  /** The device whose detail view (browser + settings) the home shows. */
  let deviceDetailId = $state<string | null>(null);
  /**
   * Add/edit-device dialog — one state, the edited device travels with
   * open (null device = "add"), so no open/close site can hand-reset it.
   */
  let addDevice = $state<DialogState<{ device: DeviceProfile | null }>>(
    closedDialog(),
  );
  /** Delete-device confirmation: `removeDeviceId` is the machine asked about (the desktop
   * detail view's, or one the phone's detail screen named). */
  let removeDeviceOpen = $state(false);
  let removeDeviceId = $state<string | null>(null);
  /** Asks to delete a registered SSH machine (the desktop detail's button, the phone's event). */
  function askRemoveDevice(deviceId: string): void {
    removeDeviceId = deviceId;
    removeDeviceOpen = true;
  }
  /** Remote Host setup wizard: `hostSetupDeviceId` is the SSH Device it
   * was opened for, or null to let it ask first. */
  let hostSetupOpen = $state(false);
  let hostSetupDeviceId = $state<string | null>(null);
  /**
   * Draft of the detail view's poll-interval field (seconds; blank = the
   * global default — parsed through `parsePollSecs`, 2–300 clamped).
   */
  let pollDraft = $state("");
  /** True while the detail view's poll-interval save RPC is in flight. */
  let savingPoll = $state(false);
  /** Draft of the detail view's auto-connect-on-launch toggle. */
  let autoConnectDraft = $state(false);
  /**
   * Draft of the detail view's custom tab-bar icon color (`#rrggbb` for the
   * native color input; the stored `null` = theme default shows as the first
   * preset but is only saved once the user actually picks a color).
   */
  let colorDraft = $state("#38bdf8");
  /**
   * Sync-status detail rows (item 60): which device list rows are expanded
   * (deviceId → open). Per-row richer state: last status change, poll
   * interval, auth kind, open repo tabs, last connection error.
   */
  let expandedDeviceRows = $state<Record<string, boolean>>({});

  /** The focused device entry, or `null` when the list is shown. */
  const deviceDetail = $derived(
    deviceDetailId !== null ? remoteDevices.byId(deviceDetailId) : null,
  );

  // Follow profile changes (update responses, edit-dialog saves) so the
  // toggle never shows a stale value while the detail view is open.
  $effect(() => {
    autoConnectDraft = deviceDetail?.profile.auto_connect ?? false;
  });

  // Keep the detail color draft in step with the stored profile color.
  $effect(() => {
    colorDraft =
      normalizeRemoteDeviceColor(deviceDetail?.profile.color) ?? "#38bdf8";
  });

  /** Opens the remote Host setup wizard (install over SSH, Remote Access
   * on, daemon up, paired with this device). */
  function openHostSetup(deviceId: string | null): void {
    hostSetupDeviceId = deviceId;
    hostSetupOpen = true;
  }

  function openDeviceDetail(deviceId: string): void {
    deviceDetailId = deviceId;
    const secs = remoteDevices.byId(deviceId)?.profile.poll_secs;
    pollDraft = typeof secs === "number" ? String(secs) : "";
  }

  function openAddDevice(): void {
    addDevice = openDialog({ device: null });
  }

  function openEditDevice(device: DeviceProfile): void {
    addDevice = openDialog({ device });
  }

  /** Persists the detail view's poll-interval draft via device_update. */
  async function savePollInterval(): Promise<void> {
    const profile = deviceDetail?.profile;
    if (!profile || savingPoll) return;
    savingPoll = true;
    // Blank = the global default (null); otherwise clamped to 2–300 s —
    // the backend clamps the stored profile to the same range.
    const seconds = parsePollSecs(pollDraft);
    try {
      await remoteDevices.update({
        ...deviceInputFromProfile(profile),
        poll_secs: seconds,
      });
      toast(
        seconds === null
          ? `Poll interval for ${profile.name} reset to the global default`
          : `Poll interval for ${profile.name} set to ${seconds}s`,
        {
          kind: "success",
        },
      );
    } catch (err) {
      const message = describeError(err);
      toast(`Failed to update ${profile.name}: ${message}`, { kind: "error" });
    } finally {
      savingPoll = false;
    }
  }

  /** Persists the detail view's auto-connect toggle via device_update. */
  async function saveAutoConnect(enabled: boolean): Promise<void> {
    const profile = deviceDetail?.profile;
    if (!profile) return;
    try {
      await remoteDevices.update({
        ...deviceInputFromProfile(profile),
        auto_connect: enabled,
      });
      toast(
        enabled
          ? `${profile.name} will connect on launch`
          : `${profile.name} will not connect on launch`,
        { kind: "success" },
      );
    } catch (err) {
      // Revert the visual toggle — the backend kept the old value.
      autoConnectDraft = profile.auto_connect;
      const message = describeError(err);
      toast(`Failed to update ${profile.name}: ${message}`, { kind: "error" });
    }
  }

  /**
   * Persists the detail view's custom tab-bar icon color via device_update
   * (`null` resets to the theme tint). The tab strip reads the color from
   * the reactive registry, so open tabs recolor immediately.
   */
  async function saveDeviceColor(color: string | null): Promise<void> {
    const profile = deviceDetail?.profile;
    if (!profile) return;
    const normalized = normalizeRemoteDeviceColor(color);
    if (normalized === (profile.color ?? null)) return;
    try {
      await remoteDevices.update({
        ...deviceInputFromProfile(profile),
        color: normalized,
      });
      toast(
        normalized !== null
          ? `Tab icon color for ${profile.name} updated`
          : `Tab icon color for ${profile.name} reset to the theme default`,
        { kind: "success" },
      );
    } catch (err) {
      // Revert the draft — the backend kept the old stored color.
      colorDraft = normalizeRemoteDeviceColor(profile.color) ?? "#38bdf8";
      const message = describeError(err);
      toast(`Failed to update ${profile.name}: ${message}`, { kind: "error" });
    }
  }

  async function forgetHostKey(): Promise<void> {
    const profile = deviceDetail?.profile;
    if (!profile) return;
    const outcome = await remoteDevices.forgetHostKey(profile.id);
    if (outcome === "forgotten") {
      toast(`Host key for ${profile.name} forgotten — next connect re-prompts`);
    } else if (outcome === "none") {
      toast(`${profile.name} has no pinned host key`);
    }
    // "failed": the store already toasted the error — stay silent here.
  }

  async function removeDevice(): Promise<void> {
    const profile = removeDeviceId !== null ? remoteDevices.byId(removeDeviceId)?.profile : null;
    if (!profile) return;
    try {
      await remoteDevices.remove(profile.id);
      if (deviceDetailId === profile.id) deviceDetailId = null;
      toast(`Removed device ${profile.name}`);
    } catch (err) {
      const message = describeError(err);
      toast(`Failed to remove ${profile.name}: ${message}`, { kind: "error" });
    }
  }

  /** The focused repository tab, or `null` when nothing is open. */
  const active = $derived(tabStore.active);

  /** Tabs exist (workspace or the recents overlay above it). */
  const tabsOpen = $derived(tabStore.tabs.length > 0);

  /** App-lock gate (M5, Q64): true while the lock screen covers the UI. */
  let locked = $state(false);

  /**
   * Launch restore is still resolving the stored active tab: hold the launch
   * view instead of painting the Overview (or a non-active tab) first.
   */
  const launching = $derived(tabStore.restoring && tabStore.activeId === null);

  /**
   * The Overview: the zero-tabs landing, and (via the persisted store) the
   * header-toggle overlay over open tabs. Replaced the recents home.
   */
  const showOverview = $derived(
    overviewStore.enabled || (!tabsOpen && !machineFilesPrefs.enabled),
  );

  /**
   * The Machine files screen (ADR 0011): persisted-active top-level
   * screen, mutually exclusive with the Overview (enabling either
   * disables the other; tab activation leaves both via #leaveOverview).
   */
  const showMachineFiles = $derived(
    machineFilesPrefs.enabled && !overviewStore.enabled && !launching,
  );

  /**
   * The workspace (repo view + status bar) stays mounted while the Overview
   * shows over open tabs (keep-alive, task 0.1): hiding is CSS-only
   * (`display:none`) so terminals and dirty editor buffers survive an
   * Overview round-trip. Only a true tab close (`tabsOpen` -> false) or the
   * launch frame unmounts it — RepoView's unmount cleanup (terminal
   * dispose) is reserved for those.
   */
  const workspaceMounted = $derived(tabsOpen && !launching);

  /** The phone shell's repository screen: the workspace is what shows. */
  const inRepo = $derived(workspaceMounted && !showOverview && !showMachineFiles);

  /**
   * System back (the order is `backNav.ts`'s module doc): each read runs
   * only once no earlier concern consumed the press.
   */
  const backHost: BackHost = {
    isLocked: () => locked,
    detailDepth: () => phoneNav.stack.length,
    inRepo: () => inRepo,
    machineFilesVisible: () => showMachineFiles,
    // Leaving the repository reveals the screen it was opened from — a
    // pushed detail included, which stays on the stack under it.
    popDetail: () => {
      phoneNav.pop();
    },
    leaveRepo: () => {
      tabStore.showRecentRepos();
    },
    leaveMachineFiles: () => {
      // Mirror MachineFilesToggle-off: the toggle is not on this screen.
      machineFilesPrefs.setEnabled(false);
    },
    finish: () => {
      // A root destination: behind the launcher, where every Android
      // app's Back at its root goes (a browser tab stays put).
      void backgroundApp();
    },
  };

  function onBack(): void {
    routeBack(backHost);
  }

  // A phone-sized browser tab (the Host-served bundle, an installed
  // PWA) has no system-back event to subscribe to: a sentinel history
  // entry keeps Back in the page and routes `popstate` through the same
  // decision instead of letting the browser leave the app.
  $effect(() => {
    if (popout !== null || isTauri() || !device.phone) return;
    const sentinel = { mygituiBackSentinel: true };
    history.pushState(sentinel, "");
    const onPopState = () => {
      history.pushState(sentinel, "");
      onBack();
    };
    window.addEventListener("popstate", onPopState);
    return () => window.removeEventListener("popstate", onPopState);
  });

  /** Repository name shown while the last session reopens. */
  const restoreName = $derived(
    tabStore.restoreRoot ? repoName(tabStore.restoreRoot) : null,
  );

  // Dynamic window title: one effect reads the active tab (+ its status's
  // dirty marker) through the title store, which guards the Tauri call.
  $effect(() => {
    syncWindowTitle();
  });

  // GitHub feature switches: mirrored into the backend spawn gate (the IPC
  // client also rejects gated commands, this is defense-in-depth) and read
  // by the issues lane effect below so turning Issues off drops its pollers.
  $effect(() => {
    void appSettings.githubEnabled;
    void appSettings.githubPullRequests;
    void appSettings.githubActions;
    void appSettings.githubIssues;
    void appSettings.githubNotifications;
    void appSettings.githubStatusChips;
    syncGithubSettings();
  });

  // LAN Host discovery follows the "Find Hosts on this network" setting.
  // The store owns the rest (visibility pause, Android local-network
  // permission, retry); the main window alone drives it, since one browse
  // per app is enough and a popout closing must not stop it.
  $effect(() => {
    if (popout !== null) return;
    hostDiscovery.setWanted(appSettings.hostDiscoveryAuto);
  });

  // Issues polling has one application-owned coordinator. Track the open
  // repositories and focused tab so activation promotes one lane to 60 s;
  // the coordinator itself owns visibility/focus listeners and coalescing.
  $effect(() => {
    if (popout !== null) return;
    void appSettings.githubEnabled;
    void appSettings.githubIssues;
    const repoIds = tabStore.tabs.map((tab) => tab.id);
    const activeId = tabStore.activeId;
    untrack(() => {
      void repoIds.length;
      void activeId;
      issueSubscriptions.syncLanes();
      // Lanes created after startup (notably restored tabs) need an immediate
      // visible catch-up rather than waiting for their first interval.
      void issueSubscriptions.catchUp();
    });
  });

  // Follow-device publish (M6, Q22): when the active remote tab
  // changes, announce its checkout path on its Host Session so a
  // following Client can mirror navigation. Tracked read of activeId
  // only; tab fields are read untracked (same idiom as above).
  $effect(() => {
    if (popout !== null) return;
    void tabStore.activeId;
    untrack(() => {
      const tab = tabStore.active;
      const path = tab?.checkoutPath ?? tab?.root ?? null;
      if (tab?.sessionId && path) {
        publishFocusedPath(tab.sessionId, path, tab.hostId ?? undefined);
      }
    });
  });

  // -- focus refresh ---------------------------------------------------------
  //
  // The backend FS watcher gives up permanently after 3 restart attempts;
  // when it dies, `repo-changed` events stop and the UI would stay stale
  // forever. Re-run the tab store's coalesced status refresh (the same
  // `refreshStatus` path watcher events use) when the window regains focus
  // or becomes visible again. Debounced so rapid alt-tabs fire one cycle;
  // skipped while ops run — a mutation refreshes status on completion.

  /** Debounce window for focus-triggered refreshes. */
  const FOCUS_REFRESH_DEBOUNCE_MS = 1000;

  let focusRefreshTimer: ReturnType<typeof setTimeout> | null = null;

  function queueFocusRefresh(): void {
    if (focusRefreshTimer !== null) clearTimeout(focusRefreshTimer);
    focusRefreshTimer = setTimeout(() => {
      focusRefreshTimer = null;
      if (tabStore.tabs.some((tab) => opStore.busy(tab.id))) return;
      // The focused repo only: regaining focus says "this window's state may
      // be stale", not "re-scan every open repo". Background tabs refresh on
      // activation (setActive), so they are never stale when shown.
      const active = tabStore.active;
      if (active) void refreshStatus(active.id);
    }, FOCUS_REFRESH_DEBOUNCE_MS);
  }

  function onVisibilityRefresh(): void {
    if (document.visibilityState === "visible") queueFocusRefresh();
  }

  /**
   * Imports Android share-sheet files into the active repo tab
   * (M5): `files` are absolute paths in the app cache inbox (copied
   * by MainActivity from the shared content URIs). Cut semantics
   * move them into the checkout root (rename on conflict — shares
   * never silently overwrite) and clean the cache. With no open
   * repo the files stay cached and the toast says to share again
   * after opening one.
   */
  async function importSharedFiles(files: string[]): Promise<void> {
    const active = tabStore.active;
    if (!active) {
      toast("Open a repository tab first — shared files stay in the app cache meanwhile.", {
        kind: "error",
      });
      return;
    }
    const hostDest = parseHostUri(active.root);
    const sshDest = hostDest ? null : parseSshUri(active.root);
    const dest = hostDest
      ? { ref: { kind: "host" as const, hostId: hostDest.hostId }, dir: hostDest.path }
      : sshDest
        ? { ref: { kind: "device" as const, deviceId: sshDest.deviceId }, dir: sshDest.path }
        : { ref: { kind: "local" as const }, dir: active.root };
    const { machineFilesStore } = await import("$lib/stores/machineFiles.svelte");
    const res = await machineFilesStore.executeCopy({
      source: { kind: "local" },
      sourcePaths: files,
      dest: dest.ref,
      destDir: dest.dir,
      operation: "cut",
    });
    if (res.cancelled) {
      toast("Shared-file import cancelled", { kind: "info" });
    } else if (res.failed.length > 0) {
      toast(
        `Imported ${res.created.length} of ${files.length} shared files — ${res.failed.length} failed.`,
        { kind: "error" },
      );
    } else {
      toast(
        `Imported ${res.created.length} shared file${res.created.length === 1 ? "" : "s"} into ${active.name}`,
        { kind: "success" },
      );
    }
  }

  function repoName(path: string): string {
    const trimmed = path.replace(/[\\/]+$/, "");
    const segments = trimmed.split(/[\\/]/).filter(Boolean);
    return segments.length > 0 ? segments[segments.length - 1]! : path;
  }

  /** Tab-strip "+" / Overview "Add folder…": folder picker → open as tab. */
  async function openFromDisk(): Promise<void> {
    if (!isTauri() && !servingWsClient()) {
      toast(
        "Open a folder from the desktop app, or load this page from a mygitui Host.",
        { kind: "error" },
      );
      return;
    }
    const path = await pickFolderForUi();
    if (path) await openRepoTab(path);
  }

  async function openRepoTab(path: string): Promise<void> {
    try {
      await openTab(path);
    } catch (err) {
      const message = describeError(err);
      toast(`Failed to open ${path}: ${message}`, { kind: "error" });
    }
  }

  // Global failure-recovery listener: diagnosed IPC failures present their
  // toast actions / recovery dialog from one place (idempotent).
  installRecoveryListener();

  onMount(() => {
    const cleanups: Array<() => void> = [];
    let destroyed = false;
    cleanups.push(() => {
      destroyed = true;
    });

    // Fade out the index.html splash (#app-splash) once the app shell — plus
    // any cold-cache appearance CSS or zero-tab Overview chunk — has rendered.
    // Runs for the main window and popouts alike.
    const dismissSplash = () => {
      if (destroyed) return;
      // Mark this webview session booted before hiding the splash: any later
      // reload skips the full-screen overlay (index.html reads this flag).
      try {
        sessionStorage.setItem("mygitui.booted", "1");
      } catch {
        // Best-effort; the splash still fades out below.
      }
      const splash = document.getElementById("app-splash");
      if (splash) {
        splash.classList.add("app-splash--done");
        setTimeout(() => splash.remove(), 250);
      }
    };

    const bootGates: Promise<unknown>[] = [];
    if (!appearance.ready) {
      bootGates.push(appearance.whenReady());
    }
    if (needsOverviewAtBoot && !(device.phone ? phoneShellOverlay : overviewOverlay).landed) {
      bootGates.push(
        device.phone
          ? phoneShellOverlay.chunk().then(() => undefined)
          : overviewOverlay.chunk().then(() => undefined),
      );
    }
    if (bootGates.length === 0) {
      dismissSplash();
    } else {
      void Promise.allSettled(bootGates)
        .then(() => tick())
        .then(dismissSplash);
    }

    void initTheme().catch((err) =>
      console.error("[mygitui] theme init failed:", err),
    );

    // Customizer followers: menu surfaces + the icon set resolver. (The
    // config itself applied before paint; see the init above.)
    try {
      startMenuColor();
      startIconSets();
    } catch (err) {
      console.error("[mygitui] appearance init failed:", err);
    }

    startTabEvents();

    // One-time hygiene: the Agent mode this Overview replaced left its
    // storage behind (`mygitui.agent`, `mygitui.agent.<root>` sessions).
    wipeLegacyAgentKeys();

    // Remote devices: registry + prompt/status event wiring (idempotent),
    // plus pruning of prompts the backend already timed out (120 s). The
    // registry lands BEFORE any dial starts (restore / CLI arg below):
    // their device-status events must patch a loaded list, not race a
    // stale snapshot replace — that race used to pin "disconnected" on
    // launch until a reload. Opted-in devices then auto-connect.
    startRemoteDeviceEvents();
    // Follow-device subscribe (M6, Q22): mirror another Client's
    // focused repo while the pref is on (no-op without a WsClient).
    cleanups.push(
      initFollowDevice({
        openPath: (path) => void openRepoTab(path),
        currentPath: () => {
          const tab = tabStore.active;
          return tab?.checkoutPath ?? tab?.root ?? null;
        },
        openFile: (repoPath, file) => {
          const tab = tabStore.tabs.find(
            (t) => (t.checkoutPath ?? t.root) === repoPath,
          );
          if (tab) tabStore.requestOpenFile(tab.id, file);
        },
      }),
    );
    void remoteDevices.load().then(() => remoteDevices.autoConnectOnLaunch());
    // Rides the shared 30s clock bucket (hidden windows skip the scan;
    // PROMPT_TIMEOUT_MS / 4 = 30s cadence, unchanged).
    cleanups.push(
      retainClock(30_000, () => remoteDevices.pruneStale()),
    );

    // App lock (M5, Q64): returning to the foreground after
    // backgrounding re-gates the UI behind the biometric prompt when
    // the opt-in pref is on (Android only; `locked` renders below).
    if (!popout && canAppLock()) {
      let wasHidden = false;
      const onLockVisibility = () => {
        if (document.visibilityState === "hidden") {
          wasHidden = true;
        } else if (wasHidden) {
          wasHidden = false;
          if (getAppLockEnabled()) locked = true;
        }
      };
      document.addEventListener("visibilitychange", onLockVisibility);
      cleanups.push(() =>
        document.removeEventListener("visibilitychange", onLockVisibility),
      );
    }

    // System back. In the Android app a back press reaches the frontend
    // as the app plugin's `back-button` listener (Tauri's own `AppPlugin`
    // registers the OnBackPressedCallback that predictive back
    // dispatches to, and stops applying its default — WebView history
    // back, else the activity's own Back handling — as soon as a
    // listener exists). It is a plugin listener, not a global event:
    // `listen("back-button")` from the event API never receives it.
    // `routeBack` decides what the press does, topmost concern first.
    // Android only — desktop has no system back.
    if (!popout && isAndroidWebView(navigator.userAgent, isTauri())) {
      void onBackButtonPress(() => onBack())
        .then((listener) => cleanups.push(() => void listener.unregister()))
        .catch((err) =>
          console.error("[mygitui] back-button listener failed:", err),
        );
    }

    // Remote status polling is "paused when tab hidden": mirror the
    // document's visibility to the backend pollers (popouts render one
    // panel only and never own this wiring).
    if (!popout && isTauri()) {
      const onVisibility = () => {
        void remotePollSetPaused(document.visibilityState === "hidden");
      };
      document.addEventListener("visibilitychange", onVisibility);
      cleanups.push(() => {
        document.removeEventListener("visibilitychange", onVisibility);
        // Leaving the page must never leave the pollers paused.
        void remotePollSetPaused(false);
      });
    }

    // Layout + split-pref + history/workspace-session persistence run on a
    // 150 ms debounce; closing or reloading the window inside that window
    // would silently drop the last change (a pending timer dies with the
    // document). Flush on the way out — `pagehide` fires on both navigation
    // and app close, popouts included (their splitter ratios persist too).
    const flushPendingLayoutWrites = () => {
      layouts.flush();
      flushSplits();
      flushHistoryPrefs();
      flushWorkspaceSessions();
    };
    window.addEventListener("pagehide", flushPendingLayoutWrites);
    cleanups.push(() => {
      window.removeEventListener("pagehide", flushPendingLayoutWrites);
    });

    // Window width modes (plan §4.2): resolve once and mirror the window
    // width onto <html data-width-mode="…"> on resize — the `wm-*` Tailwind
    // variants key off it. Popouts track their own (often narrower) window.
    // Resize work is change-guarded (one attribute write per mode flip), so
    // no debounce is needed.
    startWidthMode();
    cleanups.push(stopWidthMode);

    // Same for the device class: the phone shell turns on and off with
    // the window's width and pointer (rotation, foldables).
    cleanups.push(startDeviceMode());

    // Relaunch polish: reopen the tabs (and the focused one) from the last
    // session. Runs before the CLI-arg/deep-link listeners below, so an
    // explicit `mygitui <path>` still wins the focus when it lands.
    if (!popout) {
      // Restore dials every stored remote tab's device; once it settles,
      // all launch dials have too — re-sync the statuses (the first load's
      // pre-dial snapshot may have pinned "disconnected").
      void restoreSession()
        .then(() => remoteDevices.load())
        .catch((err) =>
          console.warn("[mygitui] post-restore device sync failed:", err),
        );
      // Self-update: schedule the gated auto-check (settings from
      // localStorage; polls only when autoCheck and the last check is
      // ~12h stale, 15s after launch). Popouts never check.
      updater.init();
    }

    // Popout windows render one panel only — no shell-level listeners.
    if (popout) {
      return () => {
        for (const unlisten of cleanups) unlisten();
      };
    }

    // Main-window Issues subscriptions: the coordinator owns its visibility
    // and focus listeners, while the effect above owns lane reconciliation.
    issueSubscriptions.start();
    cleanups.push(() => issueSubscriptions.stop());

    // M4 F2: global keyboard shortcuts (Ctrl/Cmd+K palette et al).
    cleanups.push(startKeybinds((commandId) => {
      void executeCommandById(commandId);
    }));

    // Focus refresh (see the block above): watcher death fallback. Popouts
    // returned early — they render one panel and hold no tabs, so their
    // tabStore is empty and the cycle would be a no-op.
    window.addEventListener("focus", queueFocusRefresh);
    document.addEventListener("visibilitychange", onVisibilityRefresh);
    cleanups.push(() => {
      window.removeEventListener("focus", queueFocusRefresh);
      document.removeEventListener("visibilitychange", onVisibilityRefresh);
      if (focusRefreshTimer !== null) clearTimeout(focusRefreshTimer);
    });

    // Palette "Clone repository…" opens the dialog App owns (real today).
    cleanups.push(
      onUiEvent("open-clone-dialog", () => {
        cloneOpen = true;
      }),
    );

    // The palette command routes through the typed UI bus (commands.ts must
    // not import the palette store — that would be a registry cycle; the
    // event map in palette/events.ts is pure types, so no cycle there).
    cleanups.push(
      onUiEvent("toggle-command-palette", () => togglePalette()),
    );

    void listenDragDrop((paths) => {
      for (const path of paths) void openRepoTab(path);
    }).then((unlisten) => cleanups.push(unlisten));

    if (isTauri()) {
      void listen<string[]>("cli-args", (event) => {
        const args = Array.isArray(event.payload) ? event.payload : [];
        for (const arg of args) void openRepoTab(arg);
      })
        .then((unlisten) => cleanups.push(unlisten))
        .catch((err) =>
          console.error("[mygitui] cli-args listener failed:", err),
        );

      // ADR 0006: a remote Host streams mergetool base/ours/theirs/result
      // copies to this desktop Client; the staged bridge command runs
      // the locally configured tool and writes the result back.
      void listen<Record<string, unknown>>("mgp-editor-external-open", (event) => {
        const p = event.payload;
        void invoke("mgp_editor_open_staged", {
          host_id: p.hostId,
          session_id: p.sessionId,
          buffer_id: p.bufferId,
          path: p.path,
          files: p.files,
        }).catch((err) =>
          toast(describeError(err), { kind: "error" }),
        );
      })
        .then((unlisten) => cleanups.push(unlisten))
        .catch((err) =>
          console.error("[mygitui] mgp-editor listener failed:", err),
        );
      void listen<{ ok: boolean; error?: string | null }>("mgp-editor-done", (event) => {
        if (!event.payload.ok) {
          toast(
            describeError(event.payload.error ?? "mergetool write-back failed"),
            { kind: "error" },
          );
        }
      })
        .then((unlisten) => cleanups.push(unlisten))
        .catch((err) =>
          console.error("[mygitui] mgp-editor-done listener failed:", err),
        );
    }

    // M12: first-launch argv + mygitui://open deep links — same tab-open
    // path as the cli-args listener above (guarded against double-opens).
    // M5: Android pair/shortcut/share routes ride the same listener.
    void initDeepLinks(
      (path) => openRepoTab(path),
      {
        onPair: (url) => {
          // Stash for a not-yet-mounted pairing surface (lazy chunks);
          // the live event covers the already-mounted case.
          try {
            localStorage.setItem("mygitui.pending-pair-payload", url);
          } catch {}
          overviewStore.enable();
          // The phone's pairing sheet lives in its shell, which only
          // mounts outside a repository.
          if (device.phone && popout === null) tabStore.showRecentRepos();
          emitUiEvent("host-pair-payload", { url });
        },
        onShortcut: (name) => {
          if (name === "resume") {
            const last = recentRepos.list()[0]?.path;
            if (last) void openRepoTab(last);
          } else if (name === "ai") {
            emitUiEvent("assistant-toggle");
          } else {
            emitUiEvent("focus-panel", { panel: "terminal", repoId: tabStore.activeId });
          }
        },
        onShare: ({ text, files }) => {
          if (text) {
            emitUiEvent("assistant-toggle");
            toast("Shared text received — paste it into the assistant or a file.", {
              kind: "success",
            });
          }
          if (files.length > 0) {
            void importSharedFiles(files).catch((err) =>
              toast(`Shared-file import failed: ${describeError(err)}`, { kind: "error" }),
            );
          }
        },
      },
    );

    // M12: the AI health chip and AI configure buttons open settings in the AI section.
    cleanups.push(
      onUiEvent("open-ai-settings", () => {
        openSettings("ai");
      }),
    );

    // M13: headless AI runs (palette commands) present results here.
    cleanups.push(
      onUiEvent("ai-show-result", (detail) => {
        aiResult = detail;
        aiResultOpen = true;
      }),
    );

    cleanups.push(
      onUiEvent("open-appearance", () => {
        appearance.preloadComposer();
        appearanceOpen = true;
      }),
    );

    cleanups.push(
      onUiEvent("open-settings", (detail) => {
        openSettings((detail?.section as SectionId | undefined) ?? "general");
      }),
    );

    // The phone's detail screens ask the shell for the dialogs it owns
    // (edit-machine, delete confirmation, the Host setup wizard).
    cleanups.push(
      onUiEvent("open-edit-device", ({ deviceId }) => {
        const profile = remoteDevices.byId(deviceId)?.profile;
        if (profile) openEditDevice(profile);
      }),
    );
    cleanups.push(
      onUiEvent("remove-device", ({ deviceId }) => askRemoveDevice(deviceId)),
    );
    // The phone shell has no title-bar toggle for Machine files.
    cleanups.push(
      onUiEvent("open-machine-files", () => machineFilesPrefs.setEnabled(true)),
    );

    // Palette "Add device…" (App owns the dialog state).
    cleanups.push(
      onUiEvent("open-add-device", () => {
        openAddDevice();
      }),
    );

    // Remote Host setup wizard, from the palette, the Hosts panel, the
    // Machines settings or a device row.
    cleanups.push(
      onUiEvent("open-host-setup", (detail) => {
        openHostSetup(detail?.deviceId ?? null);
      }),
    );

    return () => {
      for (const unlisten of cleanups) unlisten();
    };
  });
</script>

<div class="app-shell flex h-full flex-col overflow-hidden bg-background text-foreground">
  {#if locked}
    <LockScreen onUnlocked={() => (locked = false)} />
  {/if}
  <!-- Custom window chrome (decorations are off on Windows/Linux; macOS
       overlays its traffic lights over this bar). First child so every
       view — popout, tab strip, launch, home — sits below it. Workstream A:
       the repo tab strip renders INSIDE the bar (one ~40px top row); with
       no workspace (popout/home/launch) the bar stays a plain title bar. -->
  {#snippet repoTabs()}
    <TabStrip openFolder={openFromDisk}>
      {#snippet trailing()}
        <!-- Status cluster (AI health dot + agent toggle) — the update
             chip self-hides while idle and shows only when there is
             update state, so it stays a visible attention badge. -->
        <UpdateChip compact />
        <!-- PWA install/update chip: browser-only, self-hiding. -->
        <PwaChip compact />
        <AiHealthChip compact />
        <CommandPaletteButton />
        <OverviewToggle />
        <MachineFilesToggle />
        <AppBarMenu onOpenSettings={() => openSettings("general")} />
      {/snippet}
    </TabStrip>
  {/snippet}
  {#if device.phone && popout === null}
    <!-- Phone shell: no title bar — the system owns the window. An app
         bar sits over the repository screen (title = switcher, up = back
         to the library) and over Machine files; the home and its
         destinations carry their own. Its up arrow runs the same step
         system Back takes (`backHost`). -->
    {#if !launching && !showOverview}
      {#if showMachineFiles}
        <PhoneAppBar title="Machine files" onBack={() => backHost.leaveMachineFiles()} />
      {:else if workspaceMounted && active}
        <PhoneAppBar
          title={active.name}
          backLabel="All repositories"
          onBack={() => backHost.leaveRepo()}
          onTitleClick={() => (repoSwitcherOpen = true)}
        >
          {#snippet actions()}
            <button
              class="grid size-12 place-items-center rounded-full border-0 bg-transparent text-foreground active:bg-muted"
              type="button"
              onclick={(event) => repoOverflowMenu(event.currentTarget)}
              aria-label="More options"
              aria-haspopup="menu"
            >
              <Icon icon={iconMore} size={24} />
            </button>
          {/snippet}
        </PhoneAppBar>
      {/if}
    {/if}
  {:else}
    <TitleBar tabs={!launching && tabsOpen ? repoTabs : undefined} />
  {/if}
  {#if popout}
    <!-- M4 F1 popout window: exactly one panel, own store wiring. -->
    <main class="popout-view flex min-h-0 flex-1 [&>*]:min-h-0 [&>*]:flex-1">
      {#if popout.panel === "history"}
        {#await import("$lib/components/panels/HistoryView.svelte") then HistoryViewModule}
          <HistoryViewModule.default repoId={popout.repoId} />
        {/await}
      {:else if popout.panel === "filehistory"}
        {#await import("$lib/components/panels/FileHistoryView.svelte") then FileHistoryViewModule}
          <FileHistoryViewModule.default
            repoId={popout.repoId}
            path={popout.path ?? ""}
          />
        {/await}
      {:else if popout.panel === "workflowrun"}
        {#await import("$lib/components/forge/WorkflowRunView.svelte") then WorkflowRunViewModule}
          <WorkflowRunViewModule.default
            repoId={popout.repoId}
            runId={popout.runId ?? 0}
          />
        {/await}
      {:else if popout.panel === "actionrun"}
        {#await import("$lib/components/actions/ActionRunView.svelte") then ActionRunViewModule}
          <ActionRunViewModule.default
            repoId={popout.repoId}
            runId={popout.actionRunId ?? ""}
          />
        {/await}
      {:else if popout.panel === "commitdetail"}
        {#await import("$lib/components/layout/PopoutCommitDetail.svelte") then PopoutCommitDetailModule}
          <PopoutCommitDetailModule.default
            repoId={popout.repoId}
            sha={popout.sha ?? ""}
          />
        {/await}
      {:else}
        {#await import("$lib/components/layout/PopoutDiff.svelte") then PopoutDiffModule}
          <PopoutDiffModule.default repoId={popout.repoId} />
        {/await}
      {/if}
    </main>
  {:else}

    {#if launching}
      <!-- Launch restore is still opening the stored repo: hold this frame
           instead of flashing the recents list (or a non-active tab). -->
      <main
        class="launch flex min-h-0 flex-1 flex-col items-center justify-center gap-[0.65rem] bg-[radial-gradient(circle_at_50%_-12%,color-mix(in_srgb,var(--primary)_8%,transparent),transparent_46%)] bg-background text-muted-foreground"
        aria-busy="true"
      >
        <span
          class="launch-mark mb-ui-35 grid size-[3.25rem] place-items-center rounded-[0.95rem] bg-primary/10 text-primary-ink shadow-sm"
          aria-hidden="true"
        >
          <Icon icon={iconBrand} size={26} />
        </span>
        <span class="launch-title text-sm font-medium text-foreground">
          Opening {restoreName ?? "your last workspace"}…
        </span>
        {#if tabStore.restoreRoot}
          <Hint label={tabStore.restoreRoot ?? ""} side="bottom">
            {#snippet child({ props })}
              <span
                class="launch-sub max-w-[min(32rem,80vw)] overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs opacity-75"
                {...props}
              >
                {tabStore.restoreRoot}
              </span>
            {/snippet}
          </Hint>
        {/if}
        <span
          class="launch-spinner mt-ui-35 size-[1.4rem] animate-spin rounded-full border-[2.5px] border-primary/25 border-t-primary"
          aria-hidden="true"
        ></span>
      </main>
    {:else}
      {#if workspaceMounted}
        <!-- Keep-alive (0.1): mounted-but-hidden while the Overview shows
             over open tabs, so RepoView's terminals/dirty buffers survive;
             `hidden` (display:none) only. -->
        <div class="flex min-h-0 min-w-0 flex-1 flex-col" class:hidden={showOverview || showMachineFiles}>
      {#if active?.openError}
        <!-- Remote tab whose device is unknown/offline (or whose path
             vanished): keep the tab, offer a Retry of the open. -->
        <main
          class="repo-offline flex min-h-0 flex-1 flex-col items-center justify-center gap-2.5 p-8 text-center text-muted-foreground"
        >
          <span
            class="offline-icon mb-ui-35 grid size-[3.25rem] place-items-center rounded-[0.95rem] bg-muted text-muted-foreground shadow-sm"
            aria-hidden="true"
          >
            <Icon icon={iconDevices} size={26} />
          </span>
          <h2 class="offline-title m-0 text-base font-medium text-foreground">
            {active?.name ?? ""} is not reachable
          </h2>
          <Hint label={active?.root ?? ""} side="bottom">
            {#snippet child({ props })}
              <span
                class="offline-path max-w-[min(32rem,80vw)] overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs opacity-75"
                {...props}>{active?.root ?? ""}</span
              >
            {/snippet}
          </Hint>
          <p
            class="offline-msg mb-2 max-w-[min(32rem,80vw)] text-ui-base [overflow-wrap:anywhere]"
            role="alert"
          >
            {active?.openError ?? ""}
          </p>
          <button
            class="add-btn pill-btn pill-btn-md pill-btn-primary"
            type="button"
            onclick={() => {
              if (!active) return;
              // Offline placeholders exist for both remote lanes, and
              // each re-opens its own way: the device retry ignores
              // `host://` roots (the button did nothing for Host tabs).
              const root = active.root;
              void (parseHostUri(root) ? retryHostTab(root) : retryRemoteTab(root));
            }}
          >
            <Icon icon={iconAdd} size={14} />
            Retry
          </button>
        </main>
      {:else}
        <main class="repo-view flex min-h-0 min-w-0 flex-1 overflow-hidden">
          {#if active}
            {#await import("$lib/components/panels/RepoView.svelte")}
              <div
                class="repo-loading grid flex-1 place-content-center justify-items-center gap-2.5 text-sm text-muted-foreground"
                aria-busy="true"
              >
                <span
                  class="launch-spinner size-[1.4rem] animate-spin rounded-full border-[2.5px] border-primary/25 border-t-primary"
                  aria-hidden="true"
                ></span>
                <span>Loading workspace…</span>
              </div>
            {:then RepoViewModule}
              <!-- `active?.` guards: Svelte prop getters are lazy and
                   re-evaluate during teardown; if a retarget/removal
                   flush lands mid-destroy, `active` can momentarily be
                   null and an unguarded `active.id` throws INSIDE the
                   flush, wedging the workspace (the host-switch black
                   screen). The `{#if active}` around this block means
                   the fallbacks never render. -->
              <RepoViewModule.default
                repoId={active?.id ?? ""}
                name={active?.name ?? ""}
                root={active?.root ?? ""}
                status={active?.status ?? null}
                deviceId={active?.deviceId ?? null}
                onActiveFileChange={(file) => {
                  const tab = tabStore.active;
                  if (!tab?.sessionId) return;
                  publishFocusedPath(
                    tab.sessionId,
                    tab.checkoutPath ?? tab.root,
                    tab.hostId ?? undefined,
                    file,
                  );
                }}
              />
            {:catch}
              <p
                class="repo-load-error m-auto text-destructive"
                role="alert"
              >
                The repository workspace could not be loaded. Restart the app to try again.
              </p>
            {/await}
          {/if}
        </main>
      {/if}
      <!-- VS Code-style bottom chrome: a fixed-height strip whose indicators
           appear/disappear inside it, so the workspace above never shifts
           (the old in-flow op strip twitched on every auto-fetch tick). -->
      <StatusBar />
        </div>
      {/if}
      {#if showMachineFiles}
      <!-- Machine files (ADR 0011): top-level dual-pane file manager
           across Machines. Mounted like the Overview (lazy chunk);
           unmounts when hidden — pane state persists in the store/prefs,
           editor buffers are session-scoped to this mount. -->
      <main class="machine-files-host flex min-h-0 min-w-0 flex-1 overflow-hidden">
        {#if machineFilesOverlay.module}
          {@const MachineFilesView = machineFilesOverlay.module.default}
          <MachineFilesView />
        {:else}
          {#await machineFilesOverlay.chunk() catch}
            <p
              class="repo-load-error m-auto text-destructive"
              role="alert"
            >
              Machine files could not be loaded. Reopen or restart the app to try again.
            </p>
          {/await}
        {/if}
      </main>
      {/if}
      {#if showOverview}
      <!-- The Overview: the zero-tabs landing, and the header-toggle overlay
           over open tabs (it replaced the old recents home — the remote
           devices section rides along as the children snippet). Unmounts when
           hidden so OverviewView tears down warmed sessions and Esc listeners. -->
      <main class="overview-host flex min-h-0 min-w-0 flex-1 overflow-hidden">
        {#if device.phone && popout === null}
          <!-- Phone: the shell with the bottom bar (Home, Machines,
               Settings) replaces the dashboard. Same lazy mounting. -->
          {#if phoneShellOverlay.module}
            {@const PhoneShell = phoneShellOverlay.module.default}
            <PhoneShell
              onOpenRepo={(path) => void openRepoTab(path)}
              onPickFolder={() => void pickFolderForUi()}
              settingsSection={settingsSection}
              settingsNonce={settingsNonce}
            />
          {:else}
            {#await phoneShellOverlay.chunk() catch}
              <p
                class="repo-load-error m-auto text-destructive"
                role="alert"
              >
                The library could not be loaded. Restart the app to try again.
              </p>
            {/await}
          {/if}
        {:else if overviewOverlay.module}
          {@const OverviewView = overviewOverlay.module.default}
          <OverviewView
            onOpenSettings={() => openSettings("general")}
            onClone={() => (cloneOpen = true)}
            onPickFolder={pickFolderForUi}
          >
          <!-- Remote devices (SSH): list + detail (browser + settings). -->
          <section
            class="devices w-full min-w-0"
            aria-labelledby="devices-heading"
          >
            <div class="recent-head mb-4 flex flex-wrap items-end justify-between gap-4">
              <div class="recent-title min-w-0">
                <h2 id="devices-heading" class="recent-heading m-0 text-[1.375rem] font-medium tracking-[-0.01em] text-foreground">
                  {deviceDetail ? "Device" : "Devices"}
                </h2>
                {#if !deviceDetail && (remoteDevices.devices?.length ?? 0) > 0}
                  <p class="recent-sub mb-0 mt-0.5 text-xs text-muted-foreground">
                    {remoteDevices.devices.length}
                    {remoteDevices.devices.length === 1 ? "machine" : "machines"}
                    registered
                  </p>
                {/if}
              </div>
              <div class="head-actions flex flex-none flex-wrap gap-2">
                {#if deviceDetail}
                  <button
                    class="back-btn pill-btn pill-btn-md pill-btn-secondary"
                    type="button"
                    onclick={() => (deviceDetailId = null)}
                  >
                    <Icon icon={iconBack} size={14} />
                    All devices
                  </button>
                {/if}
                <button class="clone-btn pill-btn pill-btn-md pill-btn-ghost" type="button" onclick={openAddDevice}>
                  <Icon icon={iconAdd} size={14} />
                  Add device…
                </button>
              </div>
            </div>

            {#if deviceDetail}
              <div class="device-detail flex flex-col gap-3 rounded-2xl border border-border bg-muted/40 px-[1.1rem] py-4">
                <div class="detail-head flex min-w-0 items-center gap-2.5">
                  <span
                    class="detail-icon grid size-9 flex-none place-items-center rounded-lg bg-primary/10 text-primary-ink"
                    aria-hidden="true"
                  >
                    <Icon icon={iconDevices} size={18} />
                  </span>
                  <span class="detail-main flex min-w-0 flex-1 flex-col gap-0.5">
                  <span
                    class="detail-name overflow-hidden text-ellipsis whitespace-nowrap text-sm font-semibold"
                    >{deviceDetail.profile.name}</span
                  >
                    <span
                      class="detail-host overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs text-muted-foreground"
                    >
                      {deviceDetail.profile.username}@{deviceDetail.profile.host}:{deviceDetail.profile.port}
                    </span>
                  </span>
                  <span
                    class="device-status inline-flex flex-none items-center gap-1.5 whitespace-nowrap rounded-full bg-muted px-2 py-px text-ui-micro {deviceDetail.status === 'connected'
                      ? 'text-foreground'
                      : 'text-muted-foreground'}"
                    data-status={deviceDetail.status}
                  >
                    <span
                      class="status-dot size-[0.45rem] flex-none rounded-full {deviceDetail.status === 'connected'
                        ? 'bg-primary'
                        : deviceDetail.status === 'connecting'
                          ? 'bg-primary/40'
                          : 'bg-muted-foreground/50'}"
                      aria-hidden="true"
                    ></span>
                    {deviceDetail.status}
                  </span>
                </div>

                <div class="detail-actions flex flex-wrap items-end gap-2">
                  {#if deviceDetail.status === "connected"}
                    <button
                      class="detail-btn pill-btn pill-btn-sm pill-btn-ghost"
                      type="button"
                      onclick={() => void remoteDevices.disconnect(deviceDetail.profile.id)}
                    >
                      Disconnect
                    </button>
                  {:else}
                    <button
                      class="detail-btn pill-btn pill-btn-sm pill-btn-ghost"
                      type="button"
                      disabled={deviceDetail.status === "connecting"}
                      onclick={() => void remoteDevices.connect(deviceDetail.profile.id)}
                    >
                      {deviceDetail.status === "connecting" ? "Connecting…" : "Connect"}
                    </button>
                  {/if}
                  <button
                    class="detail-btn pill-btn pill-btn-sm pill-btn-ghost"
                    type="button"
                    onclick={() => openEditDevice(deviceDetail.profile)}
                  >
                    <Icon icon={iconEdit} size={14} />
                    Edit…
                  </button>
                </div>

                <div
                  class="detail-settings flex flex-wrap items-end gap-2 border-t border-border pt-2"
                >
                  <label class="poll-field flex flex-col gap-0.5">
                    <span
                      class="field-label text-ui-micro text-muted-foreground"
                      >Poll interval (seconds)</span
                    >
                    <input
                      class="poll-input w-[5.5rem] rounded border border-border bg-card px-2 py-ui-35 text-ui-base text-foreground focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary"
                      type="number"
                      min={POLL_SECS_MIN}
                      max={POLL_SECS_MAX}
                      placeholder={`${POLL_SECS_DEFAULT} (default)`}
                      aria-label="Poll interval in seconds (blank = global default)"
                      bind:value={pollDraft}
                    />
                  </label>
                  <label class="check-field flex cursor-pointer items-center gap-1.5 pb-[0.3rem]">
                    <input
                      class="m-0 accent-primary"
                      type="checkbox"
                      bind:checked={autoConnectDraft}
                      onchange={() => void saveAutoConnect(autoConnectDraft)}
                      aria-label="Auto-connect on launch"
                    />
                    <span
                      class="field-label text-ui-micro text-muted-foreground"
                      >Auto-connect on launch</span
                    >
                  </label>
                  <span class="color-field flex flex-col gap-0.5">
                    <span
                      class="field-label text-ui-micro text-muted-foreground"
                      >Tab icon color</span
                    >
                    <span class="flex items-center gap-1 pb-[0.1rem]">
                      {#each REMOTE_DEVICE_COLOR_PRESETS as preset (preset)}
                        <button
                          class="color-swatch size-5 flex-none cursor-pointer rounded-full border border-border {deviceDetail.profile.color ===
                          preset
                            ? 'ring-2 ring-primary ring-offset-1 ring-offset-background'
                            : ''}"
                          type="button"
                          style={`background: ${preset}`}
                          aria-label={`Use ${preset} for ${deviceDetail.profile.name}'s tab icon`}
                          aria-pressed={deviceDetail.profile.color ===
                            preset}
                          onclick={() => {
                            colorDraft = preset;
                            void saveDeviceColor(preset);
                          }}
                        ></button>
                      {/each}
                      <input
                        class="ml-0.5 h-6 w-8 cursor-pointer rounded border border-border bg-transparent p-0.5"
                        type="color"
                        bind:value={colorDraft}
                        onchange={() =>
                          void saveDeviceColor(normalizeRemoteDeviceColor(colorDraft))}
                        aria-label={`Custom tab icon color for ${deviceDetail.profile.name}`}
                      />
                      {#if deviceDetail.profile.color !== null}
                        <button
                          class="cursor-pointer rounded px-1 py-0.5 text-ui-micro text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
                          type="button"
                          onclick={() => void saveDeviceColor(null)}
                        >
                          Default
                        </button>
                      {/if}
                    </span>
                  </span>
                  <button
                    class="detail-btn pill-btn pill-btn-sm pill-btn-ghost"
                    type="button"
                    disabled={savingPoll}
                    onclick={() => void savePollInterval()}
                  >
                    {savingPoll ? "Saving…" : "Save"}
                  </button>
                  <button
                    class="detail-btn pill-btn pill-btn-sm pill-btn-ghost"
                    type="button"
                    onclick={() => void forgetHostKey()}
                  >
                    Forget host key
                  </button>
                  <button
                    class="detail-btn danger pill-btn pill-btn-sm pill-btn-danger"
                    type="button"
                    onclick={() => askRemoveDevice(deviceDetail.profile.id)}
                  >
                    Delete device
                  </button>
                </div>

                {#await deviceBrowserOverlay.chunk() then DeviceBrowserModule}
                  <DeviceBrowserModule.default deviceId={deviceDetail.profile.id} />
                {/await}
              </div>
            {:else if remoteDevices.loadError && (remoteDevices.devices?.length ?? 0) === 0}
              <!-- device_list failed: never dress a backend hiccup up as
                   "no devices yet" — show the error with a Retry instead. -->
              <div
                class="devices-error m-0 flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-dashed border-border px-6 py-5"
              >
                <p
                  class="devices-error-msg m-0 min-w-0 flex-1 text-ui-base leading-normal text-destructive"
                  role="alert"
                >
                  Couldn't load the device list: {remoteDevices.loadError}
                </p>
                <button
                  class="add-btn pill-btn pill-btn-md pill-btn-primary"
                  type="button"
                  onclick={() => void remoteDevices.load()}
                >
                  <Icon icon={iconAdd} size={14} />
                  Retry
                </button>
              </div>
            {:else if (remoteDevices.devices?.length ?? 0) === 0}
              <p
                class="devices-empty m-0 rounded-2xl border border-dashed border-border px-6 py-5 text-ui-base leading-normal text-muted-foreground"
              >
                No devices yet. Register an SSH machine to browse and open its
                repositories as projects.
              </p>
            {:else}
              <ul class="repo-list m-0 flex list-none flex-col gap-1.5 p-0">
                {#each remoteDevices.devices ?? [] as device (device.profile.id)}
                  <li class="repo-row-wrapper group/row flex flex-wrap items-center gap-0.5 rounded-xl border border-transparent bg-muted/40 pr-ui-35 transition-colors hover:border-border hover:bg-muted/70 focus-within:border-border focus-within:bg-muted/70">
                    <button
                      class="repo-row flex min-w-0 flex-1 cursor-pointer items-center gap-3 rounded-xl border border-transparent bg-transparent px-3 py-[0.55rem] text-left text-foreground hover:border-transparent hover:bg-transparent focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary"
                      type="button"
                      onclick={() => openDeviceDetail(device.profile.id)}
                    >
                      <span class="repo-icon grid size-10 flex-none place-items-center rounded-[0.625rem] bg-primary/10 text-primary-ink" aria-hidden="true">
                        <Icon icon={iconDevices} size={20} />
                      </span>
                      <span class="repo-main flex min-w-0 flex-1 flex-col gap-0.5">
                        <span class="repo-title flex min-w-0 items-center gap-ui-3">
                          <span class="repo-name overflow-hidden text-ellipsis whitespace-nowrap text-sm font-semibold">{device.profile.name}</span>
                        </span>
                        <span class="repo-path max-w-full overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs text-muted-foreground">
                          {device.profile.username}@{device.profile.host}:{device.profile.port}
                        </span>
                      </span>
                      <span
                        class="device-status inline-flex flex-none items-center gap-1.5 whitespace-nowrap rounded-full bg-muted px-2 py-px text-ui-micro {device.status === 'connected'
                          ? 'text-foreground'
                          : 'text-muted-foreground'}"
                        data-status={device.status}
                      >
                        <span
                          class="status-dot size-[0.45rem] flex-none rounded-full {device.status === 'connected'
                            ? 'bg-primary'
                            : device.status === 'connecting'
                              ? 'bg-primary/40'
                              : 'bg-muted-foreground/50'}"
                          aria-hidden="true"
                        ></span>
                        {device.status}
                      </span>
                    </button>
                    <span class="row-actions flex flex-none items-center gap-0.5 opacity-75 transition-opacity group-hover/row:opacity-100 group-focus-within/row:opacity-100">
                      <Hint label={expandedDeviceRows[device.profile.id] ? "Hide sync details" : "Show sync details"}>
                        {#snippet child({ props })}
                          <button
                            class="row-action inline-flex size-7 cursor-pointer items-center justify-center rounded-lg border-0 bg-transparent p-0 text-muted-foreground transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary"
                            type="button"
                            {...props}
                            aria-label={`${expandedDeviceRows[device.profile.id] ? "Hide" : "Show"} sync details for ${device.profile.name}`}
                            aria-expanded={expandedDeviceRows[device.profile.id] ?? false}
                            onclick={() =>
                              (expandedDeviceRows = {
                                ...expandedDeviceRows,
                                [device.profile.id]: !(expandedDeviceRows[device.profile.id] ?? false),
                              })}
                          >
                            <span
                              class="inline-flex transition-transform {expandedDeviceRows[device.profile.id]
                                ? 'rotate-180'
                                : ''}"
                              aria-hidden="true"
                            >
                              <Icon icon={iconChevronDown} size={14} />
                            </span>
                          </button>
                        {/snippet}
                      </Hint>
                      <Hint label="Edit device">
                        {#snippet child({ props })}
                          <button
                            class="row-action inline-flex size-7 cursor-pointer items-center justify-center rounded-lg border-0 bg-transparent p-0 text-muted-foreground transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary"
                            type="button"
                            {...props}
                            aria-label={`Edit device ${device.profile.name}`}
                            onclick={() => openEditDevice(device.profile)}
                          >
                            <Icon icon={iconEdit} size={14} />
                          </button>
                        {/snippet}
                      </Hint>
                    </span>
                    {#if expandedDeviceRows[device.profile.id] ?? false}
                      <!-- Sync-status detail (item 60): richer per-device state
                           from what already flows (profile + device-status
                           events + open tabs) — no extra backend calls. -->
                      <div
                        class="device-details grid w-full grid-cols-[max-content_1fr] gap-x-3 gap-y-0.5 rounded-xl border border-border bg-card px-3 py-2 text-ui-micro"
                        data-testid={`device-details-${device.profile.id}`}
                      >
                        <span class="text-muted-foreground">connection</span>
                        <span class="text-foreground">
                          {device.status}
                          {#if remoteDevices.lastStatusAt[device.profile.id]}
                            · changed {formatRelativeTime(Math.floor(remoteDevices.lastStatusAt[device.profile.id] / 1000))}
                          {/if}
                        </span>
                        <span class="text-muted-foreground">poll</span>
                        <span class="text-foreground">
                          every {device.profile.poll_secs}s (per-device; 2–300 s, blank = 5s global default)
                        </span>
                        <span class="text-muted-foreground">auth</span>
                        <span class="text-foreground">
                          {device.profile.auth.kind === "key_file" ? "key file" : "password"}
                          {#if device.profile.auto_connect}· auto-connect on launch{/if}
                        </span>
                        <span class="text-muted-foreground">host daemon</span>
                        <span class="text-foreground">
                          SSH fallback (legacy)
                          <button
                            type="button"
                            class="ml-2 underline"
                            onclick={() => openHostSetup(device.profile.id)}
                          >
                            Set up as Host…
                          </button>
                        </span>
                        <span class="text-muted-foreground">open repos</span>
                        <span class="text-foreground tabular-nums">
                          {tabStore.tabs.filter((tab) => tab.deviceId === device.profile.id).length}
                        </span>
                        {#if remoteDevices.lastError[device.profile.id]}
                          <span class="text-muted-foreground">last error</span>
                          <span class="text-destructive">{remoteDevices.lastError[device.profile.id]}</span>
                        {/if}
                      </div>
                    {/if}
                  </li>
                {/each}
              </ul>
            {/if}
            <!-- Multi-machine paired Hosts (spec 01.4): daemon-backed
                 Sessions that survive disconnects/machine switches. -->
            {#if !deviceDetail}
              {#await hostsPanelOverlay.chunk() then HostsPanelModule}
                <HostsPanelModule.default />
              {/await}
            {/if}
          </section>
          </OverviewView>
        {:else}
          {#await overviewOverlay.chunk() catch}
            <p
              class="repo-load-error m-auto text-destructive"
              role="alert"
            >
              The overview could not be loaded. Reopen or restart the app to try again.
            </p>
          {/await}
        {/if}
      </main>
      {/if}
      <!-- Floating AI assistant (ADR 0012): app-level host, main window
           only (never in popouts). Hidden on the Machine files screen. -->
      <FloatingAssistant {showOverview} {showMachineFiles} />
    {/if}
  {/if}
</div>

<Toaster />
<RecoveryDialog />

<!-- Lazy-mounted overlays (see the lazy-mounting note in the script): each
     mounts on its first open signal and stays mounted afterwards. -->
{#if isSwitcherOpen() || switcherOverlay.landed}
  {#await switcherOverlay.chunk() then QuickSwitcherModule}
    <QuickSwitcherModule.default />
  {/await}
{/if}
{#if isPaletteOpen() || paletteOverlay.landed}
  {#await paletteOverlay.chunk() then CommandPaletteModule}
    <CommandPaletteModule.default />
  {/await}
{/if}
{#if cloneOpen || cloneOverlay.landed}
  {#await cloneOverlay.chunk() then CloneDialogModule}
    <CloneDialogModule.default bind:open={cloneOpen} />
  {/await}
{/if}
{#if folderDialogOpen || openFolderOverlay.landed}
  {#await openFolderOverlay.chunk() then OpenFolderModule}
    <OpenFolderModule.default
      bind:open={folderDialogOpen}
      onOpen={(path) => settleFolderPick(path)}
      onCancel={() => settleFolderPick(null)}
    />
  {/await}
{/if}
{#if exportDestination.request !== null || exportDestinationOverlay.landed}
  {#await exportDestinationOverlay.chunk() then ExportDestinationModule}
    <ExportDestinationModule.default />
  {/await}
{/if}
{#if contextMenu.open || contextMenuOverlay.landed}
  {#await contextMenuOverlay.chunk() then ContextMenuModule}
    <ContextMenuModule.default />
  {/await}
{/if}

<!-- Remote devices: add/edit dialog + the connect-prompt dialogs (driven
     by the remote-devices store's pending queues, AuthDialog-style). -->
{#if addDevice.open || addDeviceOverlay.landed}
  {#await addDeviceOverlay.chunk() then AddDeviceDialogModule}
    <AddDeviceDialogModule.default
      bind:open={
        () => addDevice.open,
        (v) => {
          if (!v) addDevice = closedDialog();
        }
      }
      edit={addDevice.open ? addDevice.device : null}
    />
  {/await}
{/if}
{#if remoteDevices.hostkeyPending || hostKeyOverlay.landed}
  {#await hostKeyOverlay.chunk() then HostKeyDialogModule}
    <HostKeyDialogModule.default />
  {/await}
{/if}
{#if remoteDevices.authPending || deviceAuthOverlay.landed}
  {#await deviceAuthOverlay.chunk() then DeviceAuthDialogModule}
    <DeviceAuthDialogModule.default />
  {/await}
{/if}

{#if removeDeviceOpen || confirmOverlay.landed}
  {#await confirmOverlay.chunk() then ConfirmDialogModule}
    <ConfirmDialogModule.default
      bind:open={removeDeviceOpen}
      title={`Delete device ${removeDeviceId !== null ? (remoteDevices.byId(removeDeviceId)?.profile.name ?? "") : ""}?`}
      message="The device, its stored secrets and its pinned host key are removed. Projects you opened from it stay in the recent list as ssh:// entries."
      confirmLabel="Delete device"
      danger
      onConfirm={() => void removeDevice()}
    />
  {/await}
{/if}

<!-- Remote Host setup wizard (Hosts panel, Machines settings, device rows, palette). -->
{#if hostSetupOpen || hostSetupOverlay.landed}
  {#await hostSetupOverlay.chunk() then HostSetupWizardModule}
    <HostSetupWizardModule.default bind:open={hostSetupOpen} deviceId={hostSetupDeviceId} />
  {/await}
{/if}

<!-- M13: shared AI result dialog (headless runs land here). -->
{#if aiResultOpen || aiResultOverlay.landed}
  {#await aiResultOverlay.chunk() then AiResultDialogModule}
    <AiResultDialogModule.default
      bind:open={aiResultOpen}
      title={aiResult?.title ?? "AI result"}
      text={aiResult?.text ?? ""}
      meta={aiResult?.meta ?? null}
    />
  {/await}
{/if}

<!-- Appearance customizer (opened by the palette; see $lib/theme). -->
{#if appearanceOpen || appearanceOverlay.landed}
  {#await appearanceOverlay.chunk() then AppearanceDialogModule}
    <AppearanceDialogModule.default bind:open={appearanceOpen} />
  {/await}
{/if}

<!-- Settings hub (opened by the palette / TabStrip gear / Ctrl+Comma / AI shortcuts). The
     phone presents settings as a shell destination instead. -->
{#if !device.phone && (settingsOpen || settingsOverlay.landed)}
  {#await settingsOverlay.chunk() then SettingsDialogModule}
    <SettingsDialogModule.default
      bind:open={settingsOpen}
      initialSection={settingsSection}
    />
  {/await}
{/if}

<!-- `?` shortcuts cheatsheet (palette command help.shortcuts; store-driven). -->
{#if isShortcutsOpen() || shortcutsOverlay.landed}
  {#await shortcutsOverlay.chunk() then ShortcutsOverlayModule}
    <ShortcutsOverlayModule.default />
  {/await}
{/if}

<!-- Phone: the repository switcher sheet (the repo screen's title). -->
{#if repoSwitcherOpen || repoSwitcherOverlay.landed}
  {#await repoSwitcherOverlay.chunk() then RepoSwitcherModule}
    <RepoSwitcherModule.default bind:open={repoSwitcherOpen} />
  {/await}
{/if}

