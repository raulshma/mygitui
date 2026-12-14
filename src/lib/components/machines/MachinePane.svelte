<script lang="ts">
  /**
   * One Machine-files pane (ADR 0011): machine picker, path bar,
   * back/forward/up, search, listing (virtualized), selection,
   * keyboard model, internal/external drag-and-drop, context menus,
   * and the per-pane dialogs (rename/create prompt, delete confirm,
   * conflict preflight, compress, properties). Transfer execution,
   * verification, and queueing live in `machineFilesStore`.
   */
  import { onMount } from "svelte";
  import VirtualList from "$lib/components/layout/VirtualList.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { fileIconForPath, fileIconColorForPath } from "$lib/components/icons/fileIcons";
  import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import { showMenuAt, showMenuAtElement, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import PromptDialog from "$lib/components/safety/PromptDialog.svelte";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import MachinePropertiesDialog from "./MachinePropertiesDialog.svelte";
  import {
    machineFilesStore,
    type MachineCopyResult,
  } from "$lib/stores/machineFiles.svelte";
  import { machineFilesPrefs, type MachinePaneSide } from "$lib/stores/machineFilesPrefs.svelte";
  import {
    machineArchiveList,
    machineCreate,
    machineRename,
    machineStat,
    walkMachineFiles,
  } from "$lib/machines/client";
  import {
    machineBasename,
    machineDirname,
    machineJoin,
    machineKey,
    machinePathSegments,
    machineRefForTab,
    sameMachine,
    type MachineEntry,
    type MachineRef,
  } from "$lib/machines/types";
  import { pathsFromDataTransfer } from "$lib/entry/dragdrop";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { fileTransferStore, formatTransferBytes } from "$lib/stores/fileTransfer.svelte";
  import { closedDialog, openDialog, type DialogState } from "$lib/state/dialog";
  import { onUiEvent } from "$lib/palette/events";
  import type { ConflictPolicy } from "$lib/ipc/types";
  import { toast } from "$lib/toast";

  type OpenMode = "open" | "preview" | "edit";

  let {
    side,
    onOpenFile,
  }: {
    side: MachinePaneSide;
    onOpenFile: (ref: MachineRef, entry: MachineEntry, mode: OpenMode) => void | Promise<void>;
  } = $props();

  const pane = $derived(machineFilesStore.pane(side));
  // svelte-ignore state_referenced_locally -- pane side is fixed per instance
  const otherSide: MachinePaneSide = side === "left" ? "right" : "left";
  const readonlyPane = $derived(machineFilesStore.isReadonly(pane.ref));
  const machineLabel = $derived(machineFilesStore.machineLabel(pane.ref));

  const iconBack = $derived(appIcon("arrow-back-rounded")!);
  const iconForward = $derived(appIcon("chevron-right")!);
  const iconUp = $derived(appIcon("arrow-upward")!);
  const iconSearch = $derived(appIcon("search")!);
  const iconStar = $derived(appIcon("star")!);
  const iconStarOutline = $derived(appIcon("star-outline")!);
  const iconHistory = $derived(appIcon("history")!);
  const iconFolder = $derived(appIcon("folder")!);
  const iconNewFolder = $derived(appIcon("create-new-folder")!);
  const iconMore = $derived(appIcon("more-horiz")!);
  const iconHidden = $derived(appIcon("visibility-off")!);
  const iconChevron = $derived(appIcon("chevron-down")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconLink = $derived(appIcon("link")!);
  const iconLock = $derived(appIcon("lock")!);
  const iconHome = $derived(appIcon("home-rounded")!);

  /** Menu icons are optional in MenuEntry; normalize null away. */
  function menuIcon(name: string) {
    return appIcon(name) ?? undefined;
  }

  interface VirtualListApi {
    scrollToIndex(index: number, align?: "nearest" | "center"): void;
    viewportSize(): number;
    viewportScrollTop(): number;
    element(): HTMLDivElement | null;
  }
  let listApi = $state<VirtualListApi | undefined>(undefined);

  // svelte-ignore state_referenced_locally -- synced from pane.path by effect below
  let pathText = $state(pane.path);
  let searchOpen = $state(false);
  let searchText = $state("");
  let dragInto = $state(false);
  let dropRowPath = $state<string | null>(null);

  $effect(() => {
    if (pathText !== pane.path) pathText = pane.path;
  });

  // -- Checkout awareness (checkpoint deletes + .git protection) ---------------

  interface CheckoutMatch {
    root: string;
    repoId: string | null;
  }

  function checkoutRootsFor(ref: MachineRef): CheckoutMatch[] {
    const out: CheckoutMatch[] = [];
    for (const tab of tabStore.tabs) {
      const tabRef = machineRefForTab(tab);
      if (!sameMachine(tabRef, ref)) continue;
      const root = tab.checkoutPath ?? (tab.deviceId || tab.hostId ? null : tab.root);
      if (root) out.push({ root, repoId: tab.openError ? null : tab.id });
    }
    if (ref.kind === "host") {
      const entry = hostCheckouts.entries[ref.hostId];
      for (const c of entry?.checkouts ?? []) out.push({ root: c.path, repoId: null });
    }
    return out;
  }

  function checkoutMatch(ref: MachineRef, path: string): CheckoutMatch | null {
    for (const { root, repoId } of checkoutRootsFor(ref)) {
      if (path === root || path.startsWith(`${root}/`) || path.startsWith(`${root}\\`)) {
        return { root, repoId };
      }
    }
    return null;
  }

  function isProtectedGitPath(ref: MachineRef, path: string): boolean {
    const match = checkoutMatch(ref, path);
    if (!match) return false;
    const rel = path.slice(match.root.length + 1).replace(/\\/g, "/");
    return rel === ".git" || rel.startsWith(".git/");
  }

  function repoDeleteFor(ref: MachineRef, path: string): { repoId: string; relPath: string } | null {
    const match = checkoutMatch(ref, path);
    if (!match?.repoId) return null;
    const relPath = path.slice(match.root.length + 1).replace(/\\/g, "/");
    if (!relPath) return null;
    return { repoId: match.repoId, relPath };
  }

  function guardMutate(paths: string[]): boolean {
    if (readonlyPane) {
      toast("Observer on this Host — this pane is read-only.", { kind: "error" });
      return false;
    }
    const protectedPath = paths.find((p) => isProtectedGitPath(pane.ref, p));
    if (protectedPath) {
      toast(`Refusing to modify ${protectedPath} — Checkout internals are protected.`, {
        kind: "error",
      });
      return false;
    }
    // Deleting a Checkout root (or any ancestor of one) from here
    // would bypass checkpoint protection entirely: refuse and point
    // at the repository tab instead.
    const roots = checkoutRootsFor(pane.ref);
    const containing = paths.find((p) =>
      roots.some(
        (r) => p === r.root || r.root.startsWith(`${p}/`) || r.root.startsWith(`${p}\\`),
      ),
    );
    if (containing) {
      toast(
        `"${containing}" contains a Checkout — deleting it from here would bypass checkpoint protection. Delete its contents from its repository tab instead.`,
        { kind: "error" },
      );
      return false;
    }
    return true;
  }

  /** Recursive byte total for the delete confirmation (null when unknown). */
  async function totalSizeOf(paths: string[]): Promise<number | null> {
    let total = 0;
    for (const p of paths) {
      const entry = entryByPath(p);
      if (!entry) return null;
      if (entry.kind === "dir") {
        const files = await walkMachineFiles(pane.ref, p).catch(() => null);
        if (files === null) return null;
        for (const f of files) {
          const st = await machineStat(pane.ref, f).catch(() => null);
          total += st?.size ?? 0;
        }
      } else if (entry.size !== null) {
        total += entry.size;
      }
    }
    return total;
  }

  // -- Dialog state --------------------------------------------------------------

  let prompt = $state<
    DialogState<{
      title: string;
      message: string;
      placeholder: string;
      initial: string;
      confirmLabel: string;
      onSubmit: (value: string) => void | Promise<void>;
    }>
  >(closedDialog());

  let confirm = $state<
    DialogState<{
      title: string;
      message: string;
      confirmLabel?: string;
      danger?: boolean;
      onConfirm: () => void | Promise<void>;
    }>
  >(closedDialog());

  interface ConflictRequest {
    kind: "copy" | "extract";
    source: MachineRef;
    sourcePaths: string[];
    archivePath?: string;
    dest: MachineRef;
    destDir: string;
    operation: "copy" | "cut";
    conflicts: Array<{ path: string; name: string }>;
  }
  let conflictRequest = $state<ConflictRequest | null>(null);
  let conflictDecisions = $state<Record<string, ConflictPolicy>>({});

  let propertiesOpen = $state(false);
  let propertiesEntry = $state<MachineEntry | null>(null);

  let compressOpen = $state(false);
  let compressFormat = $state<"zip" | "tar" | "tar.gz">("zip");
  let compressName = $state("");

  // -- Basics ----------------------------------------------------------------------

  function entryByPath(path: string): MachineEntry | undefined {
    return pane.entries.find((e) => e.path === path) ?? pane.allEntries.find((e) => e.path === path);
  }

  function activeEntry(): MachineEntry | undefined {
    if (pane.anchorPath) {
      const e = entryByPath(pane.anchorPath);
      if (e) return e;
    }
    if (pane.selection.length > 0) {
      const e = entryByPath(pane.selection[0]!);
      if (e) return e;
    }
    return pane.entries[0];
  }

  async function openEntry(entry: MachineEntry, mode: OpenMode = "open"): Promise<void> {
    if (mode === "open" && (entry.kind === "dir" || entry.kind === "symlink")) {
      try {
        await machineFilesStore.navigate(side, pane.ref, entry.path);
        return;
      } catch {
        // Symlink to a file (or broken): fall through to file opening.
      }
      if (entry.kind === "dir") return;
    }
    await onOpenFile(pane.ref, entry, mode);
  }

  function reportResult(result: MachineCopyResult, verb: string): void {
    const parts: string[] = [];
    if (result.created.length > 0) parts.push(`${result.created.length} done`);
    if (result.skipped.length > 0) parts.push(`${result.skipped.length} skipped`);
    if (result.failed.length > 0) parts.push(`${result.failed.length} failed`);
    if (result.cancelled) parts.push("cancelled");
    const summary = `${verb}: ${parts.join(" · ") || "nothing to do"}`;
    if (result.failed.length > 0) {
      toast(summary, { kind: "error" });
      for (const f of result.failed.slice(0, 3)) toast(f.error, { kind: "error" });
    } else {
      toast(summary);
    }
  }

  async function runTransfer(args: {
    source: MachineRef;
    sourcePaths: string[];
    dest: MachineRef;
    destDir: string;
    operation: "copy" | "cut";
  }): Promise<void> {
    if (args.dest.kind === "host" && machineFilesStore.isReadonly(args.dest)) {
      toast("Observer on that Host — destination is read-only.", { kind: "error" });
      return;
    }
    if (sameMachine(args.source, args.dest)) {
      const destDirClean = args.destDir.replace(/[\\/]+$/, "");
      const allHere = args.sourcePaths.every(
        (p) => machineDirname(p) === destDirClean || machineDirname(p) === args.destDir,
      );
      if (allHere && args.sourcePaths.length > 0) {
        toast("Items are already in this folder.");
        return;
      }
    }
    let plan: { destDir: string; conflicts: Array<{ path: string; name: string }> };
    try {
      plan = await machineFilesStore.planCopy(args.sourcePaths, args.dest, args.destDir);
    } catch (err) {
      toast(String(err), { kind: "error" });
      return;
    }
    if (plan.conflicts.length > 0) {
      conflictRequest = { kind: "copy", ...args, destDir: plan.destDir, conflicts: plan.conflicts };
      conflictDecisions = Object.fromEntries(plan.conflicts.map((c) => [c.path, "rename" as ConflictPolicy]));
      return;
    }
    try {
      await executeCopyRequest({ ...args, destDir: plan.destDir }, new Map());
    } catch (err) {
      // The store records per-entry failures itself; this is the last
      // line of defence so a transfer can never surface as an
      // unhandled rejection in the pane's fire-and-forget callers.
      toast(`Transfer failed: ${String(err)}`, { kind: "error" });
    }
  }

  async function executeCopyRequest(
    req: Omit<ConflictRequest, "kind" | "conflicts">,
    decisions: Map<string, ConflictPolicy>,
  ): Promise<void> {
    const verb = req.operation === "cut" ? "Moved" : "Copied";
    const result =
      req.operation === "cut" && sameMachine(req.source, req.dest)
        ? await machineFilesStore.moveEntries({
            source: req.source,
            sourcePaths: req.sourcePaths,
            dest: req.dest,
            destDir: req.destDir,
            decisions,
          })
        : await machineFilesStore.executeCopy({
            source: req.source,
            sourcePaths: req.sourcePaths,
            dest: req.dest,
            destDir: req.destDir,
            operation: req.operation,
            decisions,
          });
    reportResult(result, verb);
    if (req.operation === "cut" && machineFilesStore.clipboard) {
      const failedPaths = new Set(result.failed.map((f) => f.path));
      const remaining = machineFilesStore.clipboard.entries.filter((e) => failedPaths.has(e.path));
      machineFilesStore.clipboard =
        remaining.length > 0 ? { ...machineFilesStore.clipboard, entries: remaining } : null;
    }
  }

  function applyAllDecisions(policy: ConflictPolicy): void {
    if (!conflictRequest) return;
    conflictDecisions = Object.fromEntries(
      conflictRequest.conflicts.map((c) => [c.path, policy]),
    );
  }

  async function confirmConflicts(): Promise<void> {
    const req = conflictRequest;
    conflictRequest = null;
    if (!req) return;
    const decisions = new Map<string, ConflictPolicy>(
      Object.entries(conflictDecisions) as Array<[string, ConflictPolicy]>,
    );
    if (req.kind === "extract") {
      const result = await machineFilesStore.extract({
        ref: req.dest,
        archivePath: req.archivePath!,
        destDir: req.destDir,
        topPolicies: decisions,
      });
      reportResult(result, "Extracted");
      return;
    }
    try {
      await executeCopyRequest(req, decisions);
    } catch (err) {
      toast(`Transfer failed: ${String(err)}`, { kind: "error" });
    }
  }

  async function pasteInto(destDir?: string): Promise<void> {
    const resolved = await machineFilesStore.resolvePaste();
    if (!resolved) {
      toast("Clipboard is empty — copy something first.");
      return;
    }
    const targetDir = destDir ?? pane.path;
    if (resolved.kind === "os") {
      await runTransfer({
        source: { kind: "local" },
        sourcePaths: resolved.paths,
        dest: pane.ref,
        destDir: targetDir,
        operation: "copy",
      });
    } else {
      await runTransfer({
        source: resolved.clipboard.source,
        sourcePaths: resolved.clipboard.entries.map((e) => e.path),
        dest: pane.ref,
        destDir: targetDir,
        operation: resolved.clipboard.operation,
      });
    }
  }

  async function copyToOther(operation: "copy" | "cut"): Promise<void> {
    const entries = machineFilesStore.selectedEntries(side);
    if (entries.length === 0) {
      toast("Select something first.");
      return;
    }
    const other = machineFilesStore.pane(otherSide);
    await runTransfer({
      source: pane.ref,
      sourcePaths: entries.map((e) => e.path),
      dest: other.ref,
      destDir: other.path,
      operation,
    });
  }

  // -- Rename / create / delete -----------------------------------------------------

  function validateName(name: string): string | null {
    const trimmed = name.trim();
    if (!trimmed || trimmed === "." || trimmed === "..") return "Enter a valid name.";
    const windowsStyle = pane.path.includes("\\");
    if (trimmed.includes("/") || (windowsStyle && trimmed.includes("\\"))) {
      return "Names cannot contain path separators.";
    }
    return null;
  }

  function startRename(entry: MachineEntry): void {
    if (!guardMutate([entry.path])) return;
    prompt = openDialog({
      title: `Rename ${entry.name}`,
      message: entry.path,
      placeholder: "",
      initial: entry.name,
      confirmLabel: "Rename",
      onSubmit: async (value: string) => {
        const problem = validateName(value);
        if (problem) {
          toast(problem, { kind: "error" });
          return;
        }
        const name = value.trim();
        if (name === entry.name) return;
        try {
          await machineRename(pane.ref, entry.path, machineJoin(machineDirname(entry.path), name), false);
          machineFilesStore.selectPath(side, machineJoin(machineDirname(entry.path), name), "set");
          await machineFilesStore.loadPane(side);
        } catch (err) {
          toast(String(err), { kind: "error" });
        }
      },
    });
  }

  function createDirForNew(): string {
    const selected = pane.anchorPath ? entryByPath(pane.anchorPath) : undefined;
    return selected?.kind === "dir" ? selected.path : pane.path;
  }

  function startCreate(kind: "file" | "dir"): void {
    if (readonlyPane) {
      toast("Observer on this Host — this pane is read-only.", { kind: "error" });
      return;
    }
    const dir = createDirForNew();
    prompt = openDialog({
      title: kind === "file" ? "New file" : "New folder",
      message: `In ${dir}`,
      placeholder: kind === "file" ? "name.txt" : "folder-name",
      initial: "",
      confirmLabel: "Create",
      onSubmit: async (value: string) => {
        const problem = validateName(value);
        if (problem) {
          toast(problem, { kind: "error" });
          return;
        }
        const target = machineJoin(dir, value.trim());
        try {
          await machineCreate(pane.ref, target, kind);
          await machineFilesStore.loadPane(side);
          machineFilesStore.selectPath(side, target, "set");
          if (kind === "file") {
            const created = entryByPath(target);
            if (created) await onOpenFile(pane.ref, created, "edit");
          }
        } catch (err) {
          toast(String(err), { kind: "error" });
        }
      },
    });
  }

  function startDelete(paths: string[]): void {
    if (paths.length === 0 || !guardMutate(paths)) return;
    const first = paths[0]!;
    const insideCheckout = checkoutMatch(pane.ref, first) !== null;
    const names = paths.map((p) => machineBasename(p)).join(", ");
    void (async () => {
      const size = insideCheckout ? null : await totalSizeOf(paths);
      const sizeText =
        size === null ? "" : ` Total size: ${formatTransferBytes(size)}.`;
      confirm = openDialog({
        title: paths.length === 1 ? `Delete ${names}?` : `Delete ${paths.length} items?`,
        message: insideCheckout
          ? `\`${names}\` will be deleted. A checkpoint is created first, so this is undoable from the Undo panel.`
          : `${machineLabel}: permanently delete ${paths.join(", ")}.${sizeText} There is no undo outside a Checkout.`,
        confirmLabel: "Delete",
        danger: true,
        onConfirm: async () => {
          const result = await machineFilesStore.deleteEntries(pane.ref, paths, (p) =>
            repoDeleteFor(pane.ref, p),
          );
          if (result.failed.length > 0) {
            toast(
              `Deleted ${result.deleted.length}, ${result.failed.length} failed: ${result.failed[0]!.error}`,
              { kind: "error" },
            );
          } else {
            toast(`Deleted ${result.deleted.length} item${result.deleted.length === 1 ? "" : "s"}`);
          }
        },
      });
    })();
  }

  // -- Archive ------------------------------------------------------------------------

  const ARCHIVE_RE = /\.(zip|tar|tar\.gz|tgz)$/i;

  function startCompress(): void {
    const entries = machineFilesStore.selectedEntries(side);
    if (entries.length === 0 || !guardMutate(entries.map((e) => e.path))) return;
    const first = entries[0]!;
    compressFormat = "zip";
    compressName =
      entries.length === 1
        ? first.kind === "dir"
          ? `${first.name}.zip`
          : `${first.name}.zip`
        : `${first.name} archive.zip`;
    compressOpen = true;
  }

  async function submitCompress(): Promise<void> {
    const entries = machineFilesStore.selectedEntries(side);
    const name = compressName.trim();
    compressOpen = false;
    if (!name || entries.length === 0) return;
    const destDir = pane.path;
    const destPath = machineJoin(destDir, name);
    const listing = await machineFilesStore
      .loadPane(side)
      .then(() => pane.allEntries)
      .catch(() => pane.allEntries);
    const exists = listing.some((e) => e.name === name);
    const run = async (policy: ConflictPolicy) => {
      const result = await machineFilesStore.compress({
        ref: pane.ref,
        paths: entries.map((e) => e.path),
        destDir,
        archiveName: name,
        format: compressFormat,
        policy,
      });
      if (result.failed.length > 0) {
        toast(result.failed[0]!.error, { kind: "error" });
      } else {
        toast(`Created ${machineBasename(result.created)}`);
      }
    };
    if (exists) {
      confirm = openDialog({
        title: `${name} already exists`,
        message: `Replace the existing archive in ${destDir}?\n\n${destPath}`,
        confirmLabel: "Replace",
        danger: true,
        onConfirm: () => run("overwrite"),
      });
    } else {
      await run("rename");
    }
  }

  async function startExtract(entry: MachineEntry): Promise<void> {
    if (!guardMutate([entry.path])) return;
    try {
      const { nextMachineTransferId } = await import("$lib/stores/machineFiles.svelte");
      const listing = await machineArchiveList(pane.ref, entry.path, nextMachineTransferId());
      const tops = new Map<string, boolean>();
      for (const m of listing) {
        const top = m.name.split("/")[0] ?? m.name;
        const isTopDir = m.isDir && !m.name.includes("/", 1);
        tops.set(top, (tops.get(top) ?? false) || isTopDir);
      }
      const destDir = pane.path;
      const plan = await machineFilesStore.planCopy(
        [...tops.keys()].map((t) => machineJoin(destDir, t)),
        pane.ref,
        destDir,
      );
      const conflicts = plan.conflicts.map((c) => ({ path: c.path, name: c.name }));
      if (conflicts.length > 0) {
        conflictRequest = {
          kind: "extract",
          source: pane.ref,
          sourcePaths: [entry.path],
          archivePath: entry.path,
          dest: pane.ref,
          destDir: plan.destDir,
          operation: "copy",
          conflicts,
        };
        conflictDecisions = Object.fromEntries(
          conflicts.map((c) => [c.path, "rename" as ConflictPolicy]),
        );
        return;
      }
      const result = await machineFilesStore.extract({
        ref: pane.ref,
        archivePath: entry.path,
        destDir: plan.destDir,
      });
      reportResult(result, "Extracted");
    } catch (err) {
      toast(String(err), { kind: "error" });
    }
  }

  // -- Context menus ---------------------------------------------------------------------

  function rowMenu(event: MouseEvent, entry: MachineEntry): void {
    event.preventDefault();
    event.stopPropagation();
    machineFilesStore.activeSide = side;
    if (!pane.selection.includes(entry.path)) {
      machineFilesStore.selectPath(side, entry.path, "set");
    }
    const mutating = !readonlyPane && !isProtectedGitPath(pane.ref, entry.path);
    const entries: MenuEntry[] = [
      { id: "open", label: entry.kind === "dir" ? "Open folder" : "Open", icon: menuIcon("folder-open"), run: () => void openEntry(entry) },
      { id: "preview", label: "Preview (F3)", icon: menuIcon("file-open"), run: () => void openEntry(entry, "preview") },
      ...(entry.kind !== "dir"
        ? [{ id: "edit", label: "Edit (F4)", icon: menuIcon("edit"), run: () => void openEntry(entry, "edit") } as MenuEntry]
        : []),
      { separator: true },
      { id: "copy", label: "Copy", run: () => void machineFilesStore.copySelection(side, "copy") },
      { id: "cut", label: "Cut", disabled: !mutating, run: () => void machineFilesStore.copySelection(side, "cut") },
      { id: "rename", label: "Rename (F2)", icon: menuIcon("edit"), disabled: !mutating, run: () => startRename(entry) },
      { separator: true },
      ...(ARCHIVE_RE.test(entry.name)
        ? [{ id: "extract", label: "Extract here", icon: menuIcon("unarchive"), disabled: !mutating, run: () => void startExtract(entry) } as MenuEntry]
        : []),
      { id: "compress", label: "Compress…", icon: menuIcon("archive"), disabled: !mutating, run: () => startCompress() },
      { separator: true },
      { id: "properties", label: "Properties", icon: menuIcon("info"), run: () => { propertiesEntry = entry; propertiesOpen = true; } },
      { id: "delete", label: "Delete…", icon: menuIcon("delete"), danger: true, disabled: !mutating, run: () => startDelete(machineFilesStore.selectedEntries(side).map((e) => e.path)) },
    ];
    showMenuAt(event, entries);
  }

  function areaMenu(event: MouseEvent): void {
    event.preventDefault();
    machineFilesStore.activeSide = side;
    const entries: MenuEntry[] = [
      { id: "paste", label: "Paste", disabled: readonlyPane, run: () => void pasteInto() },
      { separator: true },
      { id: "new-folder", label: "New folder", icon: menuIcon("create-new-folder"), disabled: readonlyPane, run: () => startCreate("dir") },
      { id: "new-file", label: "New file", icon: menuIcon("post-add"), disabled: readonlyPane, run: () => startCreate("file") },
      { separator: true },
      { id: "select-all", label: "Select all", run: () => machineFilesStore.selectAllVisible(side) },
      { id: "refresh", label: "Refresh", icon: menuIcon("refresh"), run: () => void machineFilesStore.loadPane(side) },
    ];
    showMenuAt(event, entries);
  }

  function machinePickerMenu(anchor: HTMLElement): void {
    const entries: MenuEntry[] = machineFilesStore.machines.map((m) => ({
      id: machineKey(m.ref),
      label: (sameMachine(m.ref, pane.ref) ? "● " : "") + m.label,
      disabled: !m.online,
      run: () => {
        const last = machineFilesPrefs.lastPathFor(m.ref);
        void machineFilesStore.navigate(side, m.ref, last);
      },
    }));
    if (entries.length === 0) entries.push({ id: "none", label: "No machines known yet", disabled: true, run: () => {} } as MenuEntry);
    showMenuAtElement(anchor, entries);
  }

  function bookmarksMenu(anchor: HTMLElement): void {
    const key = machineKey(pane.ref);
    const mine = machineFilesPrefs.bookmarks.filter((b) => machineKey(b.machine) === key);
    const recents = machineFilesPrefs.recentsFor(pane.ref);
    const entries: MenuEntry[] = [
      {
        id: "toggle-bookmark",
        label: machineFilesPrefs.isBookmarked(pane.ref, pane.path) ? "Remove bookmark for this folder" : "Bookmark this folder",
        icon: menuIcon("star"),
        run: () => void machineFilesPrefs.toggleBookmark(pane.ref, pane.path),
      },
    ];
    for (const b of mine) {
      entries.push({ id: `bm:${b.path}`, label: `★ ${b.label}`, run: () => void machineFilesStore.navigate(side, pane.ref, b.path) });
    }
    if (recents.length > 0) entries.push({ separator: true });
    for (const r of recents.slice(0, 10)) {
      entries.push({ id: `rc:${r.path}`, label: r.path, run: () => void machineFilesStore.navigate(side, pane.ref, r.path) });
    }
    if (recents.length > 0) {
      entries.push({ separator: true }, { id: "clear-recents", label: "Clear recents", run: () => machineFilesPrefs.clearRecents(pane.ref) });
    }
    showMenuAtElement(anchor, entries);
  }

  // -- Keyboard ---------------------------------------------------------------------------

  function moveCursor(delta: number, extend: boolean): void {
    const paths = pane.entries.map((e) => e.path);
    if (paths.length === 0) return;
    const current = pane.anchorPath ? paths.indexOf(pane.anchorPath) : 0;
    const base = current === -1 ? 0 : current;
    const nextIdx = Math.min(paths.length - 1, Math.max(0, base + delta));
    const target = paths[nextIdx]!;
    if (extend) machineFilesStore.selectPath(side, target, "range");
    else machineFilesStore.selectPath(side, target, "set");
    listApi?.scrollToIndex(nextIdx);
  }

  async function openActive(mode: OpenMode): Promise<void> {
    const entry = activeEntry();
    if (entry) await openEntry(entry, mode);
  }

  function onListKeydown(event: KeyboardEvent): void {
    const target = event.target as HTMLElement | null;
    if (target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.tagName === "SELECT" || target.isContentEditable)) {
      if (event.key !== "Escape") return;
    }
    machineFilesStore.activeSide = side;
    const primary = event.ctrlKey || event.metaKey;
    const key = event.key;
    if (primary && !event.altKey) {
      const k = key.toLowerCase();
      if (k === "a") { event.preventDefault(); machineFilesStore.selectAllVisible(side); return; }
      if (k === "c") { event.preventDefault(); void machineFilesStore.copySelection(side, "copy"); return; }
      if (k === "x") { event.preventDefault(); void machineFilesStore.copySelection(side, "cut"); return; }
      if (k === "v") { event.preventDefault(); void pasteInto(); return; }
    }
    switch (key) {
      case "ArrowDown": event.preventDefault(); moveCursor(1, event.shiftKey); break;
      case "ArrowUp": event.preventDefault(); moveCursor(-1, event.shiftKey); break;
      case "Home": event.preventDefault(); moveCursor(-pane.entries.length, event.shiftKey); break;
      case "End": event.preventDefault(); moveCursor(pane.entries.length, event.shiftKey); break;
      case "PageDown": {
        event.preventDefault();
        const page = Math.max(1, Math.floor((listApi?.viewportSize() ?? 480) / 28));
        moveCursor(page, event.shiftKey);
        break;
      }
      case "PageUp": {
        event.preventDefault();
        const page = Math.max(1, Math.floor((listApi?.viewportSize() ?? 480) / 28));
        moveCursor(-page, event.shiftKey);
        break;
      }
      case "Enter": {
        const entry = activeEntry();
        if (entry) { event.preventDefault(); void openEntry(entry); }
        break;
      }
      case "F2": {
        const entry = activeEntry();
        if (entry) { event.preventDefault(); startRename(entry); }
        break;
      }
      case "F3": event.preventDefault(); void openActive("preview"); break;
      case "F4": event.preventDefault(); void openActive("edit"); break;
      case "F5": event.preventDefault(); void copyToOther("copy"); break;
      case "F6": event.preventDefault(); void copyToOther("cut"); break;
      case "F7": event.preventDefault(); startCreate("dir"); break;
      case "Delete": {
        event.preventDefault();
        startDelete(machineFilesStore.selectedEntries(side).map((e) => e.path));
        break;
      }
      case "ArrowLeft":
        if (event.altKey) { event.preventDefault(); void machineFilesStore.goBack(side); }
        break;
      case "ArrowRight":
        if (event.altKey) { event.preventDefault(); void machineFilesStore.goForward(side); }
        break;
      case "ArrowUp":
        if (event.altKey) { event.preventDefault(); void machineFilesStore.goParent(side); }
        break;
      case "Escape":
        if (pane.searchResults !== null || pane.searchQuery) {
          machineFilesStore.clearSearch(side);
          searchText = "";
          searchOpen = false;
        } else {
          machineFilesStore.clearSelection(side);
        }
        break;
    }
  }

  // Global machine commands (palette/keybinds) route here when this
  // pane is the active side.
  onMount(() => {
    return onUiEvent("machine-pane-action", ({ action }) => {
      if (machineFilesStore.activeSide !== side) return;
      switch (action) {
        case "rename": {
          const e = activeEntry();
          if (e) startRename(e);
          break;
        }
        case "preview": void openActive("preview"); break;
        case "edit": void openActive("edit"); break;
        case "copy-to-other": void copyToOther("copy"); break;
        case "move-to-other": void copyToOther("cut"); break;
        case "new-folder": startCreate("dir"); break;
        case "delete": startDelete(machineFilesStore.selectedEntries(side).map((e) => e.path)); break;
      }
    });
  });

  // -- Drag and drop ---------------------------------------------------------------------

  const CUSTOM_DRAG_TYPE = "application/x-mygitui-machine-paths";

  function onRowDragStart(event: DragEvent, entry: MachineEntry): void {
    if (readonlyPane) return;
    // Compute the payload WITHOUT mutating selection first, and defer
    // the selection write past dragstart: synchronously re-rendering
    // the virtual list (which replaces the drag-source row node)
    // inside dragstart aborts the native drag in WebKitGTK — and has
    // been observed taking the whole webview down. The drag carries
    // the entry's path either way; the visual selection catches up a
    // tick later.
    const paths = pane.selection.includes(entry.path)
      ? machineFilesStore.selectedEntries(side).map((e) => e.path)
      : [entry.path];
    event.dataTransfer?.setData(CUSTOM_DRAG_TYPE, JSON.stringify({ ref: pane.ref, paths }));
    if (event.dataTransfer) event.dataTransfer.effectAllowed = "all";
    if (!pane.selection.includes(entry.path)) {
      setTimeout(() => machineFilesStore.selectPath(side, entry.path, "set"), 0);
    }
  }

  function dropIntent(event: DragEvent, source: MachineRef): "copy" | "cut" {
    const flip = event.ctrlKey || event.metaKey;
    const same = sameMachine(source, pane.ref);
    if (same) return flip ? "copy" : "cut";
    return flip ? "cut" : "copy";
  }

  function onPaneDragOver(event: DragEvent): void {
    const types = event.dataTransfer?.types ?? [];
    if (types.includes(CUSTOM_DRAG_TYPE) || types.includes("Files")) {
      event.preventDefault();
      if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
      dragInto = true;
    }
  }

  async function onPaneDrop(event: DragEvent, destDir?: string): Promise<void> {
    dragInto = false;
    dropRowPath = null;
    const custom = event.dataTransfer?.getData(CUSTOM_DRAG_TYPE);
    const targetDir = destDir ?? pane.path;
    if (custom) {
      event.preventDefault();
      let payload: { ref: MachineRef; paths: string[] };
      try {
        payload = JSON.parse(custom) as { ref: MachineRef; paths: string[] };
      } catch {
        toast("Ignored a malformed drop.", { kind: "error" });
        return;
      }
      if (
        !payload ||
        typeof payload.ref !== "object" ||
        payload.ref === null ||
        !Array.isArray(payload.paths) ||
        payload.paths.length === 0 ||
        payload.paths.some((p) => typeof p !== "string")
      ) {
        toast("Ignored a malformed drop.", { kind: "error" });
        return;
      }
      if (readonlyPane) {
        toast("Observer on this Host — this pane is read-only.", { kind: "error" });
        return;
      }
      const operation = dropIntent(event, payload.ref);
      await runTransfer({
        source: payload.ref,
        sourcePaths: payload.paths,
        dest: pane.ref,
        destDir: targetDir,
        operation,
      });
      return;
    }
    const paths = pathsFromDataTransfer(event.dataTransfer);
    if (paths.length > 0) {
      event.preventDefault();
      await runTransfer({
        source: { kind: "local" },
        sourcePaths: paths,
        dest: pane.ref,
        destDir: targetDir,
        operation: "copy",
      });
    }
  }

  // -- Derived footer values ----------------------------------------------------------------

  const selectedSize = $derived(
    machineFilesStore
      .selectedEntries(side)
      .reduce((sum, e) => sum + (e.size ?? 0), 0),
  );
  const bookmarked = $derived(machineFilesPrefs.isBookmarked(pane.ref, pane.path));
</script>

<div
  class="machine-pane flex min-h-0 min-w-0 flex-1 flex-col {machineFilesStore.activeSide === side ? '' : 'opacity-90'}"
  data-machine-pane={side}
  onfocusin={() => (machineFilesStore.activeSide = side)}
>
  <!-- Header: machine picker, nav, path bar, actions -->
  <div class="flex flex-none items-center gap-1 border-b border-border px-2 py-1.5">
    <Button
      type="button"
      variant="ghost"
      size="sm"
      class="flex-none font-medium"
      title="Switch machine"
      onclick={(e) => machinePickerMenu(e.currentTarget as HTMLElement)}
    >
      <span class="max-w-36 truncate">{machineLabel}</span>
      <Icon icon={iconChevron} size={13} />
    </Button>
    <Button type="button" variant="ghost" size="icon-xs" title="Back (Alt+←)" disabled={pane.back.length === 0} onclick={() => void machineFilesStore.goBack(side)}>
      <Icon icon={iconBack} size={15} />
    </Button>
    <Button type="button" variant="ghost" size="icon-xs" title="Forward (Alt+→)" disabled={pane.forward.length === 0} onclick={() => void machineFilesStore.goForward(side)}>
      <Icon icon={iconForward} size={15} />
    </Button>
    <Button type="button" variant="ghost" size="icon-xs" title="Parent folder (Alt+↑)" onclick={() => void machineFilesStore.goParent(side)}>
      <Icon icon={iconUp} size={15} />
    </Button>
    <form
      class="min-w-0 flex-1"
      onsubmit={(e) => {
        e.preventDefault();
        void machineFilesStore.navigate(side, pane.ref, pathText.trim());
      }}
    >
      <input
        class="h-7 w-full rounded border border-border bg-background px-2 font-mono text-ui-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
        bind:value={pathText}
        aria-label="Path on this machine"
        spellcheck="false"
      />
    </form>
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      title={bookmarked ? "Remove bookmark" : "Bookmark this folder"}
      aria-pressed={bookmarked}
      onclick={() => void machineFilesPrefs.toggleBookmark(pane.ref, pane.path)}
    >
      <Icon icon={bookmarked ? iconStar : iconStarOutline} size={15} />
    </Button>
    <Button type="button" variant="ghost" size="icon-xs" title="Bookmarks and recents" onclick={(e) => bookmarksMenu(e.currentTarget as HTMLElement)}>
      <Icon icon={iconHistory} size={15} />
    </Button>
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      title="Search this folder recursively"
      aria-pressed={searchOpen}
      onclick={() => {
        searchOpen = !searchOpen;
        if (!searchOpen) {
          searchText = "";
          machineFilesStore.clearSearch(side);
        }
      }}
    >
      <Icon icon={iconSearch} size={15} />
    </Button>
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      title={pane.showHidden ? "Hide hidden files" : "Show hidden files"}
      aria-pressed={pane.showHidden}
      onclick={() => machineFilesStore.setShowHidden(side, !pane.showHidden)}
    >
      <Icon icon={iconHidden} size={15} />
    </Button>
    <Button type="button" variant="ghost" size="icon-xs" title="New folder (F7)" disabled={readonlyPane} onclick={() => startCreate("dir")}>
      <Icon icon={iconNewFolder} size={15} />
    </Button>
    <Button type="button" variant="ghost" size="icon-xs" title="Refresh" onclick={() => void machineFilesStore.loadPane(side)}>
      <Icon icon={iconRefresh} size={15} />
    </Button>
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      title="More actions"
      onclick={(e) => {
        const anchor = e.currentTarget as HTMLElement;
        showMenuAtElement(anchor, [
          { id: "new-file", label: "New file", icon: menuIcon("post-add"), disabled: readonlyPane, run: () => startCreate("file") },
          { id: "paste", label: "Paste", disabled: readonlyPane, run: () => void pasteInto() },
          { separator: true },
          { id: "select-all", label: "Select all", run: () => machineFilesStore.selectAllVisible(side) },
          { id: "copy-other", label: "Copy to other pane (F5)", run: () => void copyToOther("copy") },
          { id: "move-other", label: "Move to other pane (F6)", disabled: readonlyPane, run: () => void copyToOther("cut") },
        ]);
      }}
    >
      <Icon icon={iconMore} size={15} />
    </Button>
  </div>

  <!-- Breadcrumb trail: Home + every path prefix (filesystem root
       included) is a jump target, so the whole system is browsable by
       clicking — not only by typing an absolute path. -->
  <div
    class="flex flex-none items-center gap-0.5 overflow-x-auto border-b border-border px-2 py-1 text-ui-sm"
    aria-label="Path breadcrumbs"
  >
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      class="flex-none"
      title="Home folder"
      onclick={() => void machineFilesStore.navigate(side, pane.ref, "")}
    >
      <Icon icon={iconHome} size={14} />
    </Button>
    {#each machinePathSegments(pane.path) as seg (seg.path)}
      <span class="flex-none text-muted-foreground" aria-hidden="true">›</span>
      <button
        type="button"
        class="flex-none rounded px-1 py-0.5 font-medium whitespace-nowrap hover:bg-accent"
        title={seg.path}
        onclick={() => void machineFilesStore.navigate(side, pane.ref, seg.path)}
      >
        {seg.label}
      </button>
    {/each}
  </div>

  {#if searchOpen}
    <form
      class="flex flex-none items-center gap-2 border-b border-border px-2 py-1.5"
      onsubmit={(e) => {
        e.preventDefault();
        void machineFilesStore.search(side, searchText);
      }}
    >
      <Icon icon={iconSearch} size={14} />
      <input
        class="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 text-ui-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
        bind:value={searchText}
        placeholder="Search names under this folder…"
        aria-label="Search this folder"
      />
      {#if pane.searching}
        <Spinner class="size-3.5" />
        <span class="text-ui-micro text-muted-foreground">Searching…</span>
      {:else if pane.searchResults !== null}
        <span class="text-ui-micro text-muted-foreground">{pane.searchResults.length} results</span>
      {/if}
      <Button type="submit" size="xs" variant="ghost">Search</Button>
      <Button
        type="button"
        size="xs"
        variant="ghost"
        onclick={() => {
          searchText = "";
          searchOpen = false;
          machineFilesStore.clearSearch(side);
        }}
      >
        Clear
      </Button>
    </form>
  {/if}

  {#if readonlyPane}
    <div class="flex flex-none items-center gap-1.5 border-b border-border bg-muted/50 px-2 py-1 text-ui-micro text-muted-foreground">
      <Icon icon={iconLock} size={12} />
      Observer on {machineLabel} — this pane is read-only.
    </div>
  {/if}

  <!-- Column headers (sort) -->
  <div class="flex flex-none items-center gap-2 border-b border-border px-2 py-1 text-ui-micro text-muted-foreground select-none">
    <button type="button" class="min-w-0 flex-1 text-left font-medium hover:text-foreground" onclick={() => machineFilesStore.setSort(side, "name")}>
      Name {pane.sortKey === "name" ? (pane.sortDesc ? "↓" : "↑") : ""}
    </button>
    <button type="button" class="w-20 flex-none text-right font-medium hover:text-foreground" onclick={() => machineFilesStore.setSort(side, "size")}>
      Size {pane.sortKey === "size" ? (pane.sortDesc ? "↓" : "↑") : ""}
    </button>
    <button type="button" class="hidden w-36 flex-none text-left font-medium hover:text-foreground xl:block" onclick={() => machineFilesStore.setSort(side, "modified")}>
      Modified {pane.sortKey === "modified" ? (pane.sortDesc ? "↓" : "↑") : ""}
    </button>
    <span class="hidden w-12 flex-none text-left font-medium lg:block">Mode</span>
  </div>

  <!-- Listing -->
  <div
    class="flex min-h-0 flex-1 flex-col {dragInto ? 'bg-primary/5 outline outline-1 outline-primary/40' : ''}"
    ondragover={onPaneDragOver}
    ondragleave={() => (dragInto = false)}
    ondrop={(e) => void onPaneDrop(e)}
    oncontextmenu={areaMenu}
    role="presentation"
  >
    {#if pane.error && !pane.loaded}
      <div class="flex flex-1 flex-col items-center justify-center gap-2 p-6 text-center" role="alert">
        <p class="max-w-md text-ui-sm text-destructive [overflow-wrap:anywhere]">{pane.error}</p>
        <Button type="button" size="sm" variant="outline" onclick={() => void machineFilesStore.loadPane(side)}>
          <Icon icon={iconRefresh} size={14} /> Retry
        </Button>
      </div>
    {:else}
      <VirtualList
        bind:this={listApi}
        items={pane.entries}
        rowHeight={28}
        overscan={12}
        scrollerClass="min-h-0 flex-1 select-none overflow-auto outline-none focus-visible:shadow-[inset_0_0_0_2px_var(--ring)]"
        scrollerProps={{
          role: "listbox",
          "aria-label": `Files on ${machineLabel}`,
          "aria-multiselectable": true,
          tabindex: 0,
          onkeydown: onListKeydown,
          oncontextmenu: areaMenu,
        }}
        itemKey={(item: MachineEntry) => item.path}
      >
        {#snippet row(entry: MachineEntry, index: number)}
          {@const selected = pane.selection.includes(entry.path)}
          {@const isProtected = isProtectedGitPath(pane.ref, entry.path)}
          <!-- svelte-ignore a11y_interactive_supports_focus -->
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <div
            class="flex h-7 items-center gap-2 px-2 text-ui-sm {selected ? 'bg-accent text-accent-foreground' : 'hover:bg-accent/50'} {dropRowPath === entry.path ? 'outline outline-1 outline-primary' : ''}"
            role="option"
            aria-selected={selected}
            id={`mf-row-${side}-${index}`}
            draggable={!readonlyPane}
            title={entry.path}
            onclick={(e) => {
              machineFilesStore.activeSide = side;
              if (e.shiftKey) machineFilesStore.selectPath(side, entry.path, "range");
              else if (e.ctrlKey || e.metaKey) machineFilesStore.selectPath(side, entry.path, "toggle");
              else machineFilesStore.selectPath(side, entry.path, "set");
              // Keyboard model lives on the scroller: move focus there
              // so F5/arrows/ctrl+C act on this pane right after a click.
              listApi?.element()?.focus();
            }}
            ondblclick={() => void openEntry(entry)}
            oncontextmenu={(e) => rowMenu(e, entry)}
            ondragstart={(e) => onRowDragStart(e, entry)}
            ondragover={(e) => {
              if (entry.kind === "dir" || entry.kind === "symlink") {
                e.preventDefault();
                e.stopPropagation();
                dropRowPath = entry.path;
              }
            }}
            ondragleave={() => {
              if (dropRowPath === entry.path) dropRowPath = null;
            }}
            ondrop={(e) => {
              e.stopPropagation();
              void onPaneDrop(e, entry.kind === "dir" || entry.kind === "symlink" ? entry.path : undefined);
            }}
          >
            {#if entry.kind === "dir"}
              <span class="flex-none" style={`color:${fileIconColorForPath(entry.path, fileIconPreferences.theme)}`}>
                <Icon icon={iconFolder} size={15} />
              </span>
            {:else if entry.kind === "symlink"}
              <span class="flex-none text-muted-foreground"><Icon icon={iconLink} size={14} /></span>
            {:else}
              <span class="flex-none" style={`color:${fileIconColorForPath(entry.path, fileIconPreferences.theme)}`}>
                <Icon icon={fileIconForPath(entry.path, fileIconPreferences.theme)} size={15} />
              </span>
            {/if}
            <span class="min-w-0 flex-1 truncate">{entry.name}</span>
            {#if isProtected}
              <Icon icon={iconLock} size={12} />
            {/if}
            <span class="w-20 flex-none text-right font-mono text-ui-micro text-muted-foreground">
              {entry.size !== null ? formatTransferBytes(entry.size) : ""}
            </span>
            <span class="hidden w-36 flex-none text-ui-micro text-muted-foreground xl:block">
              {entry.modified_ms !== null ? new Date(entry.modified_ms).toLocaleString() : ""}
            </span>
            <span class="hidden w-12 flex-none font-mono text-ui-micro text-muted-foreground lg:block">
              {entry.mode !== null ? entry.mode.toString(8).padStart(3, "0") : ""}
            </span>
          </div>
        {/snippet}
        {#snippet empty()}
          <div class="flex h-full flex-col items-center justify-center gap-1.5 p-6 text-center text-muted-foreground" role="status">
            {#if pane.loading}
              <p class="inline-flex items-center gap-1.5 text-ui-sm"><Spinner class="size-4" /> Reading folder…</p>
            {:else if pane.searchResults !== null}
              <p class="text-ui-sm">No matches.</p>
            {:else}
              <p class="text-ui-sm">Empty folder.</p>
            {/if}
          </div>
        {/snippet}
      </VirtualList>
    {/if}
  </div>

  <!-- Footer -->
  <div class="flex flex-none items-center gap-2 border-t border-border px-2 py-1 text-ui-micro text-muted-foreground">
    <span>{pane.entries.length} items</span>
    {#if pane.truncated}
      <span title="The folder listing was truncated at the backend cap">· listing truncated</span>
    {/if}
    {#if pane.selection.length > 0}
      <span>· {pane.selection.length} selected ({formatTransferBytes(selectedSize)})</span>
    {/if}
    {#if pane.error}
      <span class="truncate text-destructive" title={pane.error}>· {pane.error}</span>
    {/if}
    <span class="flex-1"></span>
    <span class="truncate font-mono">{pane.path || "…"}</span>
  </div>

  <!-- Dialogs -->
  <PromptDialog
    bind:open={() => prompt.open, (v) => { if (!v) prompt = closedDialog(); }}
    title={prompt.open ? prompt.title : ""}
    message={prompt.open ? prompt.message : ""}
    placeholder={prompt.open ? prompt.placeholder : ""}
    initial={prompt.open ? prompt.initial : ""}
    confirmLabel={prompt.open ? prompt.confirmLabel : "OK"}
    onSubmit={(value) => { if (prompt.open) void prompt.onSubmit(value); }}
  />
  <ConfirmDialog
    bind:open={() => confirm.open, (v) => { if (!v) confirm = closedDialog(); }}
    title={confirm.open ? confirm.title : ""}
    message={confirm.open ? confirm.message : ""}
    confirmLabel={confirm.open ? (confirm.confirmLabel ?? "Delete") : "Delete"}
    danger={confirm.open ? (confirm.danger ?? true) : true}
    onConfirm={() => { if (confirm.open) void confirm.onConfirm(); }}
  />

  <DialogShell
    bind:open={() => conflictRequest !== null, (v) => { if (!v) conflictRequest = null; }}
    labelledBy="mf-conflict-title"
    width="34rem"
    onCancel={() => (conflictRequest = null)}
  >
    {#snippet children()}
      <div class="sdlg-body">
        <h2 id="mf-conflict-title" class="sdlg-title">
          {conflictRequest?.kind === "extract" ? "Extract conflicts" : "Destination conflicts"}
        </h2>
        <p class="mt-1 text-ui-sm text-muted-foreground">
          These names already exist at the destination. Choose per item, or apply one choice to all.
        </p>
        <div class="mt-2 flex gap-1.5">
          <Button type="button" variant="ghost" size="xs" onclick={() => applyAllDecisions("rename")}>All: Rename</Button>
          <Button type="button" variant="ghost" size="xs" onclick={() => applyAllDecisions("overwrite")}>All: Overwrite</Button>
          <Button type="button" variant="ghost" size="xs" onclick={() => applyAllDecisions("skip")}>All: Skip</Button>
        </div>
        <ul class="mt-2 max-h-64 list-none space-y-1.5 overflow-y-auto">
          {#each conflictRequest?.conflicts ?? [] as c (c.path)}
            <li class="flex items-center gap-2 text-ui-sm">
              <span class="min-w-0 flex-1 truncate" title={c.path}>{c.name}</span>
              <select
                class="flex-none rounded border border-border bg-background px-1.5 py-1 text-ui-sm"
                value={conflictDecisions[c.path] ?? "rename"}
                onchange={(e) => {
                  conflictDecisions = {
                    ...conflictDecisions,
                    [c.path]: (e.target as HTMLSelectElement).value as ConflictPolicy,
                  };
                }}
                aria-label={`Conflict policy for ${c.name}`}
              >
                <option value="rename">Rename</option>
                <option value="overwrite">Overwrite</option>
                <option value="skip">Skip</option>
              </select>
            </li>
          {/each}
        </ul>
      </div>
    {/snippet}
    {#snippet actions()}
      <Button type="button" variant="ghost" size="sm" onclick={() => (conflictRequest = null)}>Cancel</Button>
      <Button type="button" size="sm" onclick={() => void confirmConflicts()}>Start transfer</Button>
    {/snippet}
  </DialogShell>

  <DialogShell
    bind:open={compressOpen}
    labelledBy="mf-compress-title"
    width="26rem"
    onCancel={() => (compressOpen = false)}
    onsubmit={() => void submitCompress()}
  >
    {#snippet children()}
      <div class="sdlg-body">
        <h2 id="mf-compress-title" class="sdlg-title">Compress selection</h2>
        <label class="mt-3 block text-ui-sm">
          <span class="text-muted-foreground">Archive name</span>
          <input
            class="mt-1 h-8 w-full rounded border border-border bg-background px-2 outline-none focus-visible:ring-2 focus-visible:ring-ring"
            bind:value={compressName}
            data-autofocus
          />
        </label>
        <label class="mt-3 block text-ui-sm">
          <span class="text-muted-foreground">Format</span>
          <select class="mt-1 h-8 w-full rounded border border-border bg-background px-1.5" bind:value={compressFormat}>
            <option value="zip">ZIP</option>
            <option value="tar">tar</option>
            <option value="tar.gz">tar.gz</option>
          </select>
        </label>
        <p class="mt-2 text-ui-micro text-muted-foreground">
          Created in {pane.path} on {machineLabel}.
        </p>
      </div>
    {/snippet}
    {#snippet actions()}
      <Button type="button" variant="ghost" size="sm" onclick={() => (compressOpen = false)}>Cancel</Button>
      <Button type="submit" size="sm">Compress</Button>
    {/snippet}
  </DialogShell>

  <MachinePropertiesDialog
    bind:open={propertiesOpen}
    ref={pane.ref}
    entry={propertiesEntry}
    onMutated={() => void machineFilesStore.loadPane(side)}
  />
</div>
