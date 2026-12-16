<script lang="ts">
  /**
   * Multi-Checkout operations wizard (Checkout alignment + sibling modes):
   * probe → configure → Review (confirm 1) → Start (confirm 2) → live run →
   * report/history. Nothing mutates before both confirmations and the
   * Safety-bundle phase inside the engine. See
   * docs/spec/overview-checkout-alignment.md.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Progress } from "$lib/components/ui/progress/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { exportText, pickFolder, pickSaveFile } from "$lib/ipc/client";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";
  import { hostUri, sshUri } from "$lib/stores/tabs.svelte";
  import {
    ALIGNMENT_MODE_LABELS,
    STRATEGY_LABELS,
    buildPlanItems,
    canStartRun,
    defaultFacets,
    defaultRunSettings,
    destructiveSummaryLines,
    mintRunId,
    planLimitations,
    probeCheckouts,
    rollbackItem,
    runAlignmentPlan,
    shortSha,
    type AlignmentCheckoutRef,
    type AlignmentDeps,
    type AlignmentFacets,
    type AlignmentGroupInput,
    type AlignmentMode,
    type AlignmentPlan,
    type AlignmentRunHandle,
    type CheckoutProbe,
    type DirtyMode,
    type PlanItem,
    type RunSettings,
    type Strategy,
  } from "./checkoutAlignment";
  import { getDefaultAlignmentDeps } from "./checkoutAlignmentLane";
  import {
    ALIGNMENT_SETTINGS_KEY,
    alignmentRunToMarkdown,
    alignmentRunsBytes,
    deleteAlignmentRun,
    loadAlignmentRuns,
    saveAlignmentRun,
  } from "./alignmentRuns";
  import type { AlignmentAuditRecord } from "./checkoutAlignment";

  let {
    open = $bindable(false),
    mode,
    groups,
    initialSourceByGroup = {},
    cloneHosts = [],
    deps: depsProp = undefined,
    onSettledRoot = undefined,
  }: {
    open?: boolean;
    mode: AlignmentMode;
    groups: AlignmentGroupInput[];
    initialSourceByGroup?: Record<string, string>;
    /** Clone-missing destination lanes: paired Hosts, legacy Devices, local. */
    cloneHosts?: Array<{ id: string; label: string; kind: "host" | "device" | "local" }>;
    deps?: AlignmentDeps;
    onSettledRoot?: (root: string) => void | Promise<void>;
  } = $props();

  const deps = $derived<AlignmentDeps>(depsProp ?? getDefaultAlignmentDeps());

  type Phase = "probe" | "configure" | "review" | "confirm" | "running" | "report" | "history";
  let phase = $state<Phase>("probe");
  let probeStarted = false;
  let probes = $state(new Map<string, CheckoutProbe>());
  let probeDone = $state(0);
  let probeTotal = $state(0);
  let probeError = $state<string | null>(null);

  let sourceByGroup = $state<Record<string, string>>({});
  let settings = $state<RunSettings>({ ...defaultRunSettings(), ...loadSavedSettings() });
  let facets = $state<AlignmentFacets>(defaultFacets());
  let dirtyGlobal = $state<DirtyMode>("stash-reapply");
  let plan = $state<AlignmentPlan | null>(null);
  let ack = $state(false);
  let limitationsAck = $state(false);
  let expandedItemId = $state<string | null>(null);
  let paused = $state(false);
  let handle: AlignmentRunHandle | null = null;
  let audit = $state<AlignmentAuditRecord | null>(null);
  let history = $state<AuditRecordView[]>(loadAlignmentRuns() as AuditRecordView[]);
  let rollbackMessages = $state<Record<string, string>>({});
  let reportCopyMessages = $state<Record<string, string>>({});
  let addedCloneTargets = $state<AlignmentCheckoutRef[]>([]);
  let cloneHostByGroup = $state<Record<string, string>>({});
  let cloneDestByGroup = $state<Record<string, string>>({});

  type AuditRecordView = AlignmentAuditRecord;

  function loadSavedSettings(): Partial<RunSettings> {
    try {
      const raw = globalThis.localStorage?.getItem(ALIGNMENT_SETTINGS_KEY);
      if (!raw) return {};
      const parsed = JSON.parse(raw) as Record<string, unknown>;
      const out: Partial<RunSettings> = {};
      if (typeof parsed.secureBundleDir === "string") out.secureBundleDir = parsed.secureBundleDir;
      if (typeof parsed.concurrency === "number") out.concurrency = parsed.concurrency;
      if (typeof parsed.bundleByDefault === "boolean") out.bundleByDefault = parsed.bundleByDefault;
      if (typeof parsed.stopOnFailure === "boolean") out.stopOnFailure = parsed.stopOnFailure;
      if (typeof parsed.leaveReportOnTarget === "boolean") out.leaveReportOnTarget = parsed.leaveReportOnTarget;
      return out;
    } catch {
      return {};
    }
  }

  $effect(() => {
    if (!open) {
      probeStarted = false;
      handle?.cancel();
      handle = null;
      return;
    }
    if (probeStarted) return;
    probeStarted = true;
    phase = "probe";
    ack = false;
    audit = null;
    paused = false;
    sourceByGroup = { ...initialSourceByGroup };
    addedCloneTargets = [];
    void startProbe();
  });

  async function startProbe(): Promise<void> {
    probeError = null;
    probeDone = 0;
    const refs = effectiveGroups().flatMap((g) => g.checkouts);
    probeTotal = refs.length;
    try {
      probes = await probeCheckouts(refs, deps, {
        fetchBeforePlan: settings.fetchBeforePlan,
        onProgress: (done, total) => {
          probeDone = done;
          probeTotal = total;
        },
      });
      rebuildPlan();
      phase = "configure";
    } catch (err) {
      probeError = describeError(err);
    }
  }

  function effectiveGroups(): AlignmentGroupInput[] {
    return groupsWithAdded();
  }

  function groupsWithAdded(): AlignmentGroupInput[] {
    return groups.map((g) => ({
      ...g,
      checkouts: [
        ...g.checkouts,
        ...addedCloneTargets.filter((t) => addedGroupOf(t) === g.groupId),
      ],
    }));
  }

  const addedGroupMap = new Map<string, string>();
  function addedGroupOf(ref: AlignmentCheckoutRef): string {
    return addedGroupMap.get(ref.root) ?? "";
  }

  function rebuildPlan(): void {
    const effective = groupsWithAdded();
    const items = buildPlanItems(effective, sourceByGroup, probes, mode, {
      facets,
      dirtyMode: dirtyGlobal,
      bundleByDefault: settings.bundleByDefault,
    });
    // Clone-missing added targets do not exist yet: they are runnable
    // despite a "not a repo" probe.
    for (const item of items) {
      if (mode === "clone-missing" && addedGroupMap.has(item.target.root)) {
        item.status = "queued";
        item.selected = true;
        item.blockedReason = undefined;
        item.message = "Destination does not exist yet — will clone";
      }
    }
    const next: AlignmentPlan = {
      runId: mintRunId(),
      mode,
      createdAt: Date.now(),
      settings,
      items,
      confirmations: {},
    };
    next.limitations = planLimitations(next);
    plan = next;
    limitationsAck = false;
    expandedItemId = null;
  }

  function onSourceChange(groupId: string, root: string): void {
    sourceByGroup = { ...sourceByGroup, [groupId]: root };
    rebuildPlan();
  }

  function applyFacetsToAll(): void {
    if (!plan) return;
    for (const item of plan.items) item.facets = { ...facets };
    plan.items = [...plan.items];
    plan.limitations = planLimitations(plan);
    limitationsAck = false;
  }

  function applyDirtyToAll(): void {
    if (!plan) return;
    for (const item of plan.items) item.dirtyMode = dirtyGlobal;
    plan.items = [...plan.items];
  }

  function applyBundleDefault(): void {
    if (!plan) return;
    for (const item of plan.items) item.bundle = settings.bundleByDefault;
    plan.items = [...plan.items];
  }

  async function pickSecureDir(): Promise<void> {
    const picked = await pickFolder("Choose the secure bundle location");
    if (picked) {
      settings.secureBundleDir = picked;
      persistSettings();
    }
  }

  function persistSettings(): void {
    try {
      globalThis.localStorage?.setItem(
        ALIGNMENT_SETTINGS_KEY,
        JSON.stringify({
          secureBundleDir: settings.secureBundleDir,
          concurrency: settings.concurrency,
          bundleByDefault: settings.bundleByDefault,
          stopOnFailure: settings.stopOnFailure,
          leaveReportOnTarget: settings.leaveReportOnTarget,
        }),
      );
    } catch {
      // Storage unavailable: settings apply for this session only.
    }
  }

  function addCloneTarget(groupId: string): void {
    const encoded =
      cloneHostByGroup[groupId] ??
      (cloneHosts[0] ? `${cloneHosts[0].kind}:${cloneHosts[0].id}` : "");
    const target = cloneHosts.find((h) => `${h.kind}:${h.id}` === encoded);
    const destination = (cloneDestByGroup[groupId] ?? "").trim();
    if (!target || destination === "") return;
    const root =
      target.kind === "host"
        ? hostUri(target.id, destination)
        : target.kind === "device"
          ? sshUri(target.id, destination)
          : destination;
    // Dedupe: a destination that already is a Checkout of this
    // Repository (or an already-added clone target) would duplicate the
    // plan item root and crash the keyed lists (QA-ALIGN-18).
    const group = groupsWithAdded().find((g) => g.groupId === groupId);
    if (
      group?.checkouts.some((c) => c.root === root) ||
      addedCloneTargets.some((t) => t.root === root)
    ) {
      toast(`${target.label} already has a Checkout at ${destination} — pick another destination.`);
      return;
    }
    const label = `${target.label} (new)`;
    addedGroupMap.set(root, groupId);
    addedCloneTargets = [
      ...addedCloneTargets,
      { root, label, path: destination, repoId: null },
    ];
    settings.cloneDestinations = { ...settings.cloneDestinations, [root]: destination };
    void (async () => {
      const probe = await probeCheckouts(addedCloneTargets.slice(-1), deps, {
        fetchBeforePlan: false,
      });
      for (const [k, v] of probe) probes.set(k, v);
      probes = new Map(probes);
      rebuildPlan();
    })();
  }

  const destructiveLines = $derived(plan ? destructiveSummaryLines(plan) : []);
  const runnableItems = $derived(
    plan ? plan.items.filter((i) => i.selected && i.status !== "blocked") : [],
  );
  const settledCount = $derived(
    plan
      ? plan.items.filter((i) =>
          ["done", "skipped", "blocked", "failed", "needs-attention", "cancelled", "verify-failed"].includes(i.status),
        ).length
      : 0,
  );
  const runPct = $derived(plan && plan.items.length > 0 ? Math.round((settledCount / plan.items.length) * 100) : 0);
  const startGate = $derived(
    plan
      ? canStartRun({
          ...plan,
          confirmations: {
            ...plan.confirmations,
            startAt: plan.confirmations.startAt ?? (ack ? 1 : undefined),
          },
          limitationsAcked: limitationsAck,
        })
      : null,
  );
  const hasDirtyTarget = $derived(
    plan?.items.some(
      (i) =>
        i.selected &&
        i.probe?.snapshot &&
        i.probe.snapshot.counts.staged +
          i.probe.snapshot.counts.unstaged +
          i.probe.snapshot.counts.untracked +
          i.probe.snapshot.counts.conflicts >
          0,
    ) ?? false,
  );
  const needsSourcePicker = $derived(
    mode === "align-source" || mode === "clone-missing" || mode === "publish-converge" || mode === "tag-sync",
  );

  const FACET_DEFS: Array<{ key: keyof AlignmentFacets; label: string; hint: string }> = [
    { key: "branch", label: "Checked-out branch", hint: "Switch/create the source branch on targets" },
    { key: "head", label: "HEAD commit", hint: "Exact source oid via the chosen strategy" },
    { key: "detachInstead", label: "Detach instead of branch", hint: "Checkout the source oid detached" },
    { key: "pushSource", label: "Push source first", hint: "Push the Source Checkout when it is ahead" },
    { key: "pushSourceLease", label: "Push source with lease", hint: "Force-with-lease for the source push" },
    { key: "commitDirtySource", label: "Commit dirty source", hint: "Commit source worktree changes before aligning" },
    { key: "transferSourceStashes", label: "Transfer source stashes", hint: "Store source stash entries on targets (never applied)" },
    { key: "submodules", label: "Submodules", hint: "Init/update submodules after HEAD moves" },
    { key: "submoduleSourceHeads", label: "Submodule source HEADs", hint: "Warn when source submodule HEADs differ from recorded pointers" },
    { key: "tagsFetch", label: "Fetch tags", hint: "Fetch tags with the target fetch" },
    { key: "tagsAlign", label: "Align tags", hint: "Push source tags to the remote so targets can fetch them" },
    { key: "tagsDelete", label: "Delete extra tags", hint: "Destructive: delete target tags absent on the source" },
    { key: "otherBranches", label: "Other local branches", hint: "Create source branches missing on targets" },
    { key: "otherBranchesDelete", label: "Delete target-only branches", hint: "Destructive: delete local branches absent on the source" },
    { key: "remotesAdd", label: "Add missing remotes", hint: "Copy source remotes the target lacks" },
    { key: "remotesOverwrite", label: "Overwrite remote URLs", hint: "Destructive: rewrite existing remote URLs from the source" },
    { key: "envRelay", label: "Relay env files", hint: "Copy ignored .env* files from source (capped)" },
    { key: "envOverwrite", label: "Overwrite env files", hint: "Replace existing env files on targets" },
    { key: "preserveOnReset", label: "Preservation branch on reset", hint: "Keep pre-reset HEAD on mygitui-preserve/…" },
    { key: "stashSnapshotInBundle", label: "Stashes in Safety bundle", hint: "Include refs/stash in the bundle (all-refs bundle)" },
  ];

  function enterReview(): void {
    if (!plan) return;
    plan.confirmations = { ...plan.confirmations, reviewAt: Date.now() };
    ack = false;
    phase = "confirm";
  }

  async function startRun(): Promise<void> {
    if (!plan) return;
    plan.confirmations = { ...plan.confirmations, startAt: Date.now() };
    plan.limitationsAcked =
      limitationsAck || (plan.limitations?.length ?? 0) === 0;
    const gate = canStartRun(plan);
    if (!gate.ok) {
      toast(gate.reason ?? "Cannot start", { kind: "error" });
      return;
    }
    phase = "running";
    handle = runAlignmentPlan(plan, deps, {
      onItemUpdate: () => {
        if (plan) plan.items = [...plan.items];
      },
      onRepoSettled: (root) => onSettledRoot?.(root),
    });
    const record = await handle.promise;
    audit = record;
    history = saveAlignmentRun(record) as AuditRecordView[];
    if (plan.settings.leaveReportOnTarget && deps.leaveReportCopy) {
      const markdown = alignmentRunToMarkdown(record);
      const seen = new Set<string>();
      for (const item of plan.items) {
        if (seen.has(item.target.root)) continue;
        seen.add(item.target.root);
        const dest = `${item.target.path}/.git/mygitui-align/${record.runId}.md`;
        try {
          await deps.leaveReportCopy(item.target, dest, markdown);
          reportCopyMessages = { ...reportCopyMessages, [item.id]: `Report copy: ${dest}` };
        } catch (err) {
          reportCopyMessages = {
            ...reportCopyMessages,
            [item.id]: `Report copy failed: ${describeError(err)}`,
          };
        }
      }
    }
    phase = "report";
    const failed = record.items.filter((i) => i.status === "failed" || i.status === "verify-failed").length;
    toast(
      `${ALIGNMENT_MODE_LABELS[mode]}: ${record.items.length} item(s), ${failed} failed`,
      { kind: failed > 0 ? "error" : "success" },
    );
  }

  async function doRollback(item: PlanItem): Promise<void> {
    try {
      const msg = await rollbackItem(item, deps);
      rollbackMessages = { ...rollbackMessages, [item.id]: msg };
      toast(msg);
      await onSettledRoot?.(item.target.root);
    } catch (err) {
      toast(`Rollback failed: ${describeError(err)}`, { kind: "error" });
    }
  }

  async function exportRecord(record: AlignmentAuditRecord, kind: "json" | "md"): Promise<void> {
    const dest = await pickSaveFile(
      `Export alignment run (${kind === "json" ? "JSON" : "Markdown"})`,
      `${record.runId}.${kind}`,
      [{ name: kind === "json" ? "JSON" : "Markdown", extensions: [kind] }],
    );
    if (!dest) return;
    await exportText(
      dest,
      kind === "json" ? JSON.stringify(record, null, 2) : alignmentRunToMarkdown(record),
    );
    toast(`Exported to ${dest}`, { kind: "success" });
  }

  function removeHistoryRecord(runId: string): void {
    history = deleteAlignmentRun(runId) as AuditRecordView[];
  }

  /**
   * Steps to render for a report item. The live `plan.items` step records
   * are mutated by the engine through its own references, bypassing the
   * $state proxies, so their outcomes can render stale ("info" forever);
   * the persisted audit record holds the final outcome clones.
   */
  function reportSteps(item: PlanItem): PlanItem["steps"] {
    return audit?.items.find((a) => a.id === item.id)?.steps ?? item.steps;
  }

  function statusPill(status: PlanItem["status"]): string {
    switch (status) {
      case "running":
        return "bg-blue-500/15 text-blue-600 dark:text-blue-400";
      case "done":
        return "bg-emerald-500/15 text-emerald-600 dark:text-emerald-400";
      case "failed":
      case "verify-failed":
        return "bg-destructive/15 text-destructive";
      case "needs-attention":
        return "bg-amber-500/15 text-amber-600 dark:text-amber-400";
      case "blocked":
        return "bg-destructive/10 text-destructive";
      default:
        return "bg-muted text-muted-foreground";
    }
  }

  function dirtyText(item: PlanItem): string {
    const c = item.probe?.snapshot?.counts;
    if (!c) return "—";
    const parts: string[] = [];
    if (c.staged) parts.push(`+${c.staged} staged`);
    if (c.unstaged) parts.push(`~${c.unstaged}`);
    if (c.untracked) parts.push(`?${c.untracked}`);
    if (c.conflicts) parts.push(`!${c.conflicts} conflicts`);
    return parts.length ? parts.join(" · ") : "clean";
  }
</script>

<DialogShell
  bind:open
  labelledBy="alignment-wizard-title"
  width="min(76rem, 95vw)"
  onCancel={() => {
    if (phase !== "running") open = false;
  }}
>
  <h2 id="alignment-wizard-title" class="sdlg-title text-base">
    {ALIGNMENT_MODE_LABELS[mode]}
  </h2>
  <p class="sdlg-message text-xs">
    {#if phase === "probe"}
      Checking every Source and Target Checkout (read-only)…
    {:else if phase === "running"}
      Running — Safety bundles are taken before any target is mutated.
    {:else if phase === "report"}
      Finished. The audit record is persisted on this Client.
    {:else if phase === "history"}
      Persisted Alignment runs on this Client.
    {:else}
      Configure, then confirm twice. Nothing mutates before both confirmations.
    {/if}
  </p>

  {#if phase === "probe"}
    <div class="flex flex-col gap-2">
      <Progress value={probeTotal ? Math.round((probeDone / probeTotal) * 100) : 0} max={100} class="h-1.5" />
      <span class="text-ui-micro text-muted-foreground">Probed {probeDone} of {probeTotal} Checkouts…</span>
      {#if probeError}
        <span class="text-ui-micro text-destructive">{probeError}</span>
      {/if}
    </div>
  {:else if phase === "history"}
    <div class="flex max-h-[55vh] flex-col gap-1.5 overflow-y-auto pr-1">
      {#if history.length === 0}
        <p class="text-ui-micro text-muted-foreground">No persisted runs yet.</p>
      {:else}
        <p class="text-ui-micro text-muted-foreground">
          Stored audit: {(alignmentRunsBytes() / 1024).toFixed(1)} KiB on this Client.
        </p>
        {#each history as record (record.runId)}
          <div class="flex items-center gap-2 rounded-md border border-border/60 bg-muted/20 px-2.5 py-1.5 text-ui-micro">
            <span class="font-mono font-medium text-foreground">{record.runId}</span>
            <span class="text-muted-foreground">{ALIGNMENT_MODE_LABELS[record.mode]}</span>
            <span class="text-muted-foreground">{record.items.length} item(s)</span>
            <span class="ml-auto flex gap-1">
              <Button variant="ghost" size="sm" type="button" class="h-6 px-2 text-ui-micro" onclick={() => void exportRecord(record, "md")}>Markdown</Button>
              <Button variant="ghost" size="sm" type="button" class="h-6 px-2 text-ui-micro" onclick={() => void exportRecord(record, "json")}>JSON</Button>
              <Button variant="ghost" size="sm" type="button" class="h-6 px-2 text-ui-micro" onclick={() => removeHistoryRecord(record.runId)}>Delete</Button>
            </span>
          </div>
        {/each}
      {/if}
    </div>
  {:else if plan}
    {#if phase === "configure"}
      <div class="flex max-h-[62vh] flex-col gap-3 overflow-y-auto pr-1">
        <!-- Source pickers (per Repository) -->
        {#if needsSourcePicker}
          <div class="flex flex-col gap-1.5">
            <span class="text-ui-micro font-semibold tracking-wide text-muted-foreground uppercase">Source Checkout per Repository</span>
            {#each groupsWithAdded() as group (group.groupId)}
              <label class="flex items-center gap-2 text-xs">
                <span class="w-36 flex-none truncate font-medium">{group.repositoryName}</span>
                <select
                  class="min-w-0 flex-1 rounded-md border border-border bg-background px-2 py-1 text-xs"
                  value={sourceByGroup[group.groupId] ?? group.checkouts[0]?.root ?? ""}
                  onchange={(e) => onSourceChange(group.groupId, (e.target as HTMLSelectElement).value)}
                >
                  {#each group.checkouts as checkout (checkout.root)}
                    <option value={checkout.root}>
                      Align to · {checkout.label} · {checkout.path}
                    </option>
                  {/each}
                </select>
              </label>
              {#if mode === "clone-missing" && cloneHosts.length > 0}
                <div class="ml-36 flex items-center gap-1.5 text-ui-micro">
                  <select
                    class="rounded-md border border-border bg-background px-1.5 py-1 text-xs"
                    value={cloneHostByGroup[group.groupId] ?? (cloneHosts[0] ? `${cloneHosts[0].kind}:${cloneHosts[0].id}` : "")}
                    onchange={(e) => (cloneHostByGroup = { ...cloneHostByGroup, [group.groupId]: (e.target as HTMLSelectElement).value })}
                  >
                    {#each cloneHosts as host (`${host.kind}:${host.id}`)}
                      <option value={`${host.kind}:${host.id}`}>
                        {host.kind === "host" ? "Host" : host.kind === "device" ? "Device" : "Local"} · {host.label}
                      </option>
                    {/each}
                  </select>
                  <Input
                    class="h-7 flex-1 font-mono text-xs"
                    placeholder="Destination path on that machine"
                    value={cloneDestByGroup[group.groupId] ?? ""}
                    oninput={(e) => (cloneDestByGroup = { ...cloneDestByGroup, [group.groupId]: (e.target as HTMLInputElement).value })}
                  />
                  <Button variant="outline" size="sm" type="button" class="h-7 px-2 text-ui-micro" onclick={() => addCloneTarget(group.groupId)}>
                    + Clone target
                  </Button>
                </div>
              {/if}
            {/each}
            <p class="text-ui-micro text-muted-foreground">
              Different Repositories may align from different machines — pick each Repository's own Source Checkout.
            </p>
          </div>
        {/if}

        <!-- Run-wide controls -->
        <div class="grid grid-cols-1 gap-2 rounded-md border border-border/60 bg-muted/20 p-2.5 sm:grid-cols-2">
          <label class="flex flex-col gap-1 text-xs">
            <span class="font-medium">Secure bundle location (Client folder)</span>
            <span class="flex gap-1.5">
              <Input class="h-7 flex-1 font-mono text-xs" placeholder="Choose a folder…" bind:value={settings.secureBundleDir} onblur={persistSettings} />
              <Button variant="outline" size="sm" type="button" class="h-7 px-2 text-ui-micro" onclick={() => void pickSecureDir()}>Choose…</Button>
            </span>
            <span class="text-ui-micro text-muted-foreground">Safety bundles are verified here before any mutation. Refs only — not the worktree.</span>
          </label>
          <div class="flex flex-col gap-1.5 text-xs">
            <label class="inline-flex cursor-pointer items-center gap-2">
              <Checkbox checked={settings.bundleByDefault} onCheckedChange={(n) => { settings.bundleByDefault = n === true; persistSettings(); applyBundleDefault(); }} />
              <span>Safety bundle before mutating (default on)</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-2">
              <Checkbox checked={settings.fetchBeforePlan} onCheckedChange={(n) => (settings.fetchBeforePlan = n === true)} />
              <span>Fetch during checks</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-2">
              <Checkbox checked={settings.stopOnFailure} onCheckedChange={(n) => { settings.stopOnFailure = n === true; persistSettings(); }} />
              <span>Stop on first failure</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-2">
              <Checkbox checked={settings.leaveReportOnTarget} onCheckedChange={(n) => { settings.leaveReportOnTarget = n === true; persistSettings(); }} />
              <span>Leave report copy on each target</span>
            </label>
            <label class="flex items-center gap-2">
              <span class="w-28">Concurrency</span>
              <Input type="number" min="1" max="5" class="h-7 w-16 text-xs" bind:value={settings.concurrency} onblur={persistSettings} />
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <Checkbox checked={settings.sequential} onCheckedChange={(n) => (settings.sequential = n === true)} />
                <span>Sequential</span>
              </label>
            </label>
          </div>
          {#if mode === "align-source" || mode === "publish-converge"}
            <label class="flex flex-col gap-1 text-xs">
              <span class="font-medium">Unreachable source HEAD</span>
              <select class="rounded-md border border-border bg-background px-2 py-1 text-xs" bind:value={settings.transport}>
                <option value="bundle-relay">Bundle relay from source</option>
                <option value="push-source">Push source, then fetch</option>
                <option value="skip">Skip target</option>
              </select>
            </label>
          {/if}
          {#if mode === "publish-converge"}
            <label class="flex flex-col gap-1 text-xs">
              <span class="font-medium">Converge to</span>
              <select class="rounded-md border border-border bg-background px-2 py-1 text-xs" bind:value={settings.convergeTo}>
                <option value="remote">Each Checkout's remote</option>
                <option value="source">Per-Repository Source Checkout</option>
              </select>
            </label>
          {/if}
          {#if mode === "branch-ops"}
            <label class="flex flex-col gap-1 text-xs">
              <span class="font-medium">Branch (switch, or create at source HEAD)</span>
              <Input class="h-7 font-mono text-xs" placeholder="e.g. dev/v0.13.0" bind:value={settings.branchName} />
            </label>
          {/if}
          {#if mode === "fleet-stash"}
            <label class="flex flex-col gap-1 text-xs">
              <span class="font-medium">Stash operation</span>
              <span class="flex gap-1.5">
                <select class="flex-1 rounded-md border border-border bg-background px-2 py-1 text-xs" bind:value={settings.stashOp}>
                  <option value="stash-all">Stash all dirty</option>
                  <option value="apply">Apply entry</option>
                  <option value="pop">Pop entry</option>
                  <option value="drop">Drop entry (bundle first)</option>
                </select>
                <Input type="number" min="0" class="h-7 w-16 text-xs" bind:value={settings.stashIndex} />
              </span>
            </label>
          {/if}
          {#if mode === "maintenance"}
            <label class="flex flex-col gap-1 text-xs">
              <span class="font-medium">Maintenance operation</span>
              <select class="rounded-md border border-border bg-background px-2 py-1 text-xs" bind:value={settings.maintenanceOp}>
                <option value="gc">GC</option>
                <option value="prune">Prune unreachable objects</option>
                <option value="pack_refs">Pack refs</option>
                <option value="commit_graph">Commit graph</option>
                <option value="fsck">Verify objects (fsck)</option>
              </select>
            </label>
          {/if}
          {#if mode === "clone-missing"}
            <label class="inline-flex cursor-pointer items-center gap-2 text-xs">
              <Checkbox checked={settings.cloneThenAlign} onCheckedChange={(n) => (settings.cloneThenAlign = n === true)} />
              <span>Then align fresh clones (recorded in audit)</span>
            </label>
          {/if}
        </div>

        {#if plan.limitations && plan.limitations.length > 0}
          <p class="rounded-md border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-xs">
            {plan.limitations.length} plan limitation(s) detected for this configuration — they will be
            listed for acknowledgement at the confirm step.
          </p>
        {/if}

        <!-- Facets -->
        {#if mode === "align-source" || mode === "publish-converge" || mode === "tag-sync"}
          <div class="flex flex-col gap-1.5">
            <span class="text-ui-micro font-semibold tracking-wide text-muted-foreground uppercase">State facets (apply to all targets)</span>
            <div class="grid grid-cols-1 gap-x-4 gap-y-1 sm:grid-cols-2">
              {#each FACET_DEFS as def (def.key)}
                <label class="inline-flex cursor-pointer items-start gap-2 text-xs" title={def.hint}>
                  <Checkbox
                    checked={facets[def.key]}
                    onCheckedChange={(n) => {
                      facets = { ...facets, [def.key]: n === true };
                      applyFacetsToAll();
                    }}
                  />
                  <span>{def.label}</span>
                </label>
              {/each}
            </div>
            {#if facets.commitDirtySource}
              <Input class="h-7 font-mono text-xs" placeholder="Source commit message (default: mygitui: source wip…)" bind:value={settings.sourceCommitMessage} />
            {/if}
          </div>
        {/if}

        {#if hasDirtyTarget}
          <div class="flex flex-wrap items-center gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-xs">
            <span class="font-medium">Dirty targets detected.</span>
            <select
              class="rounded-md border border-border bg-background px-2 py-1 text-xs"
              value={dirtyGlobal}
              onchange={(e) => {
                dirtyGlobal = (e.target as HTMLSelectElement).value as DirtyMode;
                applyDirtyToAll();
              }}
            >
              <option value="stash-reapply">Stash &amp; reapply after</option>
              <option value="stash-only">Stash only (keep)</option>
              <option value="commit-preserve">Commit &amp; preserve, then align</option>
              <option value="abort">Skip dirty targets</option>
            </select>
            <span class="text-muted-foreground">applies to all dirty targets (per-item override below)</span>
          </div>
        {/if}

        <!-- Plan table -->
        <div class="flex flex-col gap-1">
          <span class="text-ui-micro font-semibold tracking-wide text-muted-foreground uppercase">
            Plan — {runnableItems.length} runnable · {plan.items.filter((i) => i.status === "blocked").length} blocked
          </span>
          <div class="overflow-x-auto rounded-md border border-border/60">
            <table class="w-full text-left text-xs">
              <thead>
                <tr class="border-b border-border/60 bg-muted/30 text-ui-micro text-muted-foreground">
                  <th class="px-2 py-1.5 font-medium">Run</th>
                  <th class="px-2 py-1.5 font-medium">Repository → Target</th>
                  <th class="px-2 py-1.5 font-medium">Before</th>
                  <th class="px-2 py-1.5 font-medium">Relation</th>
                  <th class="px-2 py-1.5 font-medium">Strategy</th>
                  <th class="px-2 py-1.5 font-medium">Dirty</th>
                  <th class="px-2 py-1.5 font-medium">Bundle</th>
                </tr>
              </thead>
              <tbody>
                {#each plan.items as item (item.id)}
                  <tr class="border-b border-border/40 align-top last:border-0">
                    <td class="px-2 py-1.5">
                      <Checkbox
                        checked={item.selected && item.status !== "blocked"}
                        disabled={item.status === "blocked"}
                        onCheckedChange={(n) => {
                          item.selected = n === true;
                          plan!.items = [...plan!.items];
                        }}
                      />
                    </td>
                    <td class="px-2 py-1.5">
                      <div class="font-medium">{item.repositoryName}</div>
                      <div class="text-ui-micro text-muted-foreground">
                        → {item.target.label} · {item.target.path}
                        {#if item.source}· from {item.source.label}{/if}
                      </div>
                      {#if item.blockedReason}
                        <div class="text-ui-micro text-destructive">{item.blockedReason}</div>
                      {/if}
                      {#each item.warnings as warning (warning)}
                        <div class="text-ui-micro text-amber-600 dark:text-amber-400">{warning}</div>
                      {/each}
                      <button
                        type="button"
                        class="mt-0.5 cursor-pointer text-ui-micro text-primary-ink underline"
                        onclick={() => (expandedItemId = expandedItemId === item.id ? null : item.id)}
                      >
                        {expandedItemId === item.id ? "Hide facets" : "Facets for this target…"}
                      </button>
                    </td>
                    <td class="px-2 py-1.5 whitespace-nowrap">
                      {#if item.probe?.snapshot}
                        {item.probe.snapshot.branch ?? "(detached)"} @ {item.probe.snapshot.head ? shortSha(item.probe.snapshot.head) : "—"}
                        <div class="text-ui-micro text-muted-foreground">{dirtyText(item)}</div>
                      {:else}
                        <span class="text-muted-foreground">not probed</span>
                      {/if}
                    </td>
                    <td class="px-2 py-1.5 whitespace-nowrap">
                      {item.relation === "unreachable" ? "pending fetch" : item.relation}
                    </td>
                    <td class="px-2 py-1.5">
                      <select
                        class="rounded-md border border-border bg-background px-1.5 py-1 text-xs"
                        value={item.strategy}
                        disabled={item.status === "blocked"}
                        onchange={(e) => {
                          item.strategy = (e.target as HTMLSelectElement).value as Strategy;
                          plan!.items = [...plan!.items];
                        }}
                      >
                        {#each Object.entries(STRATEGY_LABELS) as [value, label] (value)}
                          <option {value}>{label}</option>
                        {/each}
                      </select>
                    </td>
                    <td class="px-2 py-1.5">
                      <select
                        class="rounded-md border border-border bg-background px-1.5 py-1 text-xs"
                        value={item.dirtyMode}
                        disabled={item.status === "blocked"}
                        onchange={(e) => {
                          item.dirtyMode = (e.target as HTMLSelectElement).value as DirtyMode;
                          plan!.items = [...plan!.items];
                        }}
                      >
                        <option value="stash-reapply">Stash &amp; reapply</option>
                        <option value="stash-only">Stash only</option>
                        <option value="commit-preserve">Commit &amp; preserve</option>
                        <option value="abort">Skip dirty</option>
                      </select>
                      <label class="mt-1 flex items-center gap-1.5 text-ui-micro">
                        <Checkbox
                          checked={item.dirtyOptions.includeUntracked}
                          onCheckedChange={(n) => {
                            item.dirtyOptions = { ...item.dirtyOptions, includeUntracked: n === true };
                            plan!.items = [...plan!.items];
                          }}
                        />
                        <span>+ untracked</span>
                      </label>
                      <label class="flex items-center gap-1.5 text-ui-micro">
                        <Checkbox
                          checked={item.dirtyOptions.archiveDirty}
                          onCheckedChange={(n) => {
                            item.dirtyOptions = { ...item.dirtyOptions, archiveDirty: n === true };
                            plan!.items = [...plan!.items];
                          }}
                        />
                        <span>archive dirty</span>
                      </label>
                    </td>
                    <td class="px-2 py-1.5">
                      <Checkbox
                        checked={item.bundle}
                        disabled={item.status === "blocked"}
                        onCheckedChange={(n) => {
                          item.bundle = n === true;
                          plan!.items = [...plan!.items];
                        }}
                      />
                    </td>
                  </tr>
                  {#if expandedItemId === item.id}
                    <tr>
                      <td colspan="7" class="bg-muted/20 px-3 py-2">
                        <div class="mb-1.5 flex items-center gap-2">
                          <span class="text-ui-micro font-semibold">
                            Facets for {item.repositoryName} → {item.target.label}
                          </span>
                          <Button
                            variant="outline"
                            size="sm"
                            type="button"
                            class="ml-auto h-6 px-2 text-ui-micro"
                            onclick={() => {
                              for (const other of plan!.items) other.facets = { ...item.facets };
                              plan!.items = [...plan!.items];
                            }}
                          >
                            Apply these facets to all targets
                          </Button>
                        </div>
                        <div class="grid grid-cols-1 gap-x-4 gap-y-1 sm:grid-cols-2 lg:grid-cols-3">
                          {#each FACET_DEFS as def (def.key)}
                            <label class="inline-flex cursor-pointer items-start gap-2 text-xs" title={def.hint}>
                              <Checkbox
                                checked={item.facets[def.key]}
                                onCheckedChange={(n) => {
                                  item.facets = { ...item.facets, [def.key]: n === true };
                                  plan!.items = [...plan!.items];
                                  if (plan) plan.limitations = planLimitations(plan);
                                }}
                              />
                              <span>{def.label}</span>
                            </label>
                          {/each}
                        </div>
                      </td>
                    </tr>
                  {/if}
                {/each}
              </tbody>
            </table>
          </div>
        </div>
      </div>
    {:else if phase === "confirm"}
      <div class="flex max-h-[62vh] flex-col gap-2 overflow-y-auto pr-1 text-xs">
        <p>
          <strong>{runnableItems.length}</strong> target(s) will run. Safety bundles
          (if enabled) are created and verified before any target mutates.
        </p>
        {#if destructiveLines.length > 0}
          <div class="rounded-md border border-destructive/40 bg-destructive/5 px-2.5 py-2">
            <div class="mb-1 font-semibold text-destructive">Destructive operations in this run</div>
            <ul class="m-0 flex list-disc flex-col gap-0.5 pl-4">
              {#each destructiveLines as line (line)}
                <li>{line}</li>
              {/each}
            </ul>
          </div>
        {:else}
          <p class="text-muted-foreground">No reset/delete/overwrite operations in this run.</p>
        {/if}
        {#if plan.limitations && plan.limitations.length > 0}
          <div class="rounded-md border border-amber-500/40 bg-amber-500/10 px-2.5 py-2">
            <div class="mb-1 font-semibold text-amber-700 dark:text-amber-400">
              Plan limitations — detected for this run ({plan.limitations.length})
            </div>
            <ul class="m-0 flex list-none flex-col gap-1.5 p-0">
              {#each plan.limitations as notice (notice.id)}
                <li>
                  <span class="font-medium">{notice.title}.</span>
                  <span class="text-muted-foreground">{notice.detail}</span>
                  <span class="text-ui-micro text-muted-foreground">Affected: {notice.items.join(", ")}</span>
                </li>
              {/each}
            </ul>
            <label class="mt-2 inline-flex cursor-pointer items-start gap-2">
              <Checkbox checked={limitationsAck} onCheckedChange={(n) => (limitationsAck = n === true)} />
              <span>I understand these limitations will apply to this run.</span>
            </label>
          </div>
        {/if}
        <p class="text-muted-foreground">
          Secure bundle location: <span class="font-mono">{settings.secureBundleDir || "(none — bundles disabled)"}</span>
          · Run id: <span class="font-mono">{plan.runId}</span>
        </p>
        <label class="inline-flex cursor-pointer items-start gap-2">
          <Checkbox checked={ack} onCheckedChange={(n) => (ack = n === true)} />
          <span>
            {#if destructiveLines.length > 0}
              I understand the destructive operations listed above will run against the named Checkouts{plan.items.some((i) => i.selected && i.bundle === false && i.strategy.startsWith("reset")) ? ", including resets with NO Safety bundle" : ""}.
            {:else}
              I understand this run will mutate the selected Checkouts as configured in the plan.
            {/if}
          </span>
        </label>
      </div>
    {:else if phase === "running" || phase === "report"}
      <div class="flex max-h-[62vh] flex-col gap-2 overflow-y-auto pr-1">
        <Progress value={runPct} max={100} class="h-1.5" />
        <div class="flex flex-wrap items-center gap-2 text-ui-micro text-muted-foreground">
          <span>{settledCount}/{plan.items.length} settled</span>
          {#if phase === "running"}
            <span class="ml-auto flex gap-1.5">
              <Button variant="outline" size="sm" type="button" class="h-6 px-2 text-ui-micro" onclick={() => { if (paused) { handle?.resume(); paused = false; } else { handle?.pause(); paused = true; } }}>
                {paused ? "Resume" : "Pause"}
              </Button>
              <Button variant="outline" size="sm" type="button" class="h-6 px-2 text-ui-micro" onclick={() => handle?.cancel()}>Cancel</Button>
            </span>
          {/if}
        </div>
        <ul class="m-0 flex list-none flex-col gap-1 p-0">
          {#each plan.items as item (item.id)}
            <li class="rounded-md border border-border/50 bg-card/70 px-2.5 py-1.5 text-xs">
              <div class="flex items-center gap-2">
                {#if item.status === "running"}<Spinner class="size-3.5" />{/if}
                <span class="font-medium">{item.repositoryName}</span>
                <span class="text-muted-foreground">→ {item.target.label}</span>
                <span class="rounded-full px-2 py-0.5 text-ui-micro font-medium {statusPill(item.status)}">{item.status}</span>
                <span class="min-w-0 flex-1 truncate text-muted-foreground" title={item.message}>
                  {item.currentStep && item.status === "running" ? `${item.currentStep} — ` : ""}{item.message}
                </span>
              </div>
              {#if item.bundlePath}
                <div class="mt-0.5 truncate font-mono text-ui-micro text-muted-foreground" title={item.bundlePath}>
                  bundle: {item.bundlePath}{item.bundleVerified ? " (verified)" : ""}
                </div>
              {/if}
              {#if rollbackMessages[item.id]}
                <div class="mt-0.5 text-ui-micro text-muted-foreground">{rollbackMessages[item.id]}</div>
              {/if}
              {#if reportCopyMessages[item.id]}
                <div class="mt-0.5 truncate font-mono text-ui-micro text-muted-foreground" title={reportCopyMessages[item.id]}>
                  {reportCopyMessages[item.id]}
                </div>
              {/if}
              {#if phase === "report" && mode !== "health-check" && mode !== "fleet-bundle" && mode !== "clone-missing" && item.before && item.after && (item.status === "done" || item.status === "failed" || item.status === "verify-failed")}
                <div class="mt-1">
                  <Button variant="outline" size="sm" type="button" class="h-6 px-2 text-ui-micro" onclick={() => void doRollback(item)}>
                    Roll back this target
                  </Button>
                </div>
              {/if}
              {#if (phase === "report" ? reportSteps(item) : item.steps).length > 0}
                <details class="mt-1">
                  <summary class="cursor-pointer text-ui-micro text-muted-foreground">Steps ({(phase === "report" ? reportSteps(item) : item.steps).length})</summary>
                  <ul class="m-0 mt-1 flex list-none flex-col gap-0.5 p-0 font-mono text-[11px]">
                    {#each phase === "report" ? reportSteps(item) : item.steps as step (step.action + step.startedAt)}
                      <li>
                        <span class={step.outcome === "failed" ? "text-destructive" : "text-muted-foreground"}>
                          [{step.phase}] {step.action} — {step.outcome}{step.detail ? `: ${step.detail}` : ""}
                        </span>
                      </li>
                    {/each}
                  </ul>
                </details>
              {/if}
            </li>
          {/each}
        </ul>
      </div>
    {/if}
  {/if}

  {#snippet actions()}
    {#if phase === "probe"}
      <Button variant="outline" size="sm" type="button" onclick={() => (open = false)}>Cancel</Button>
    {:else if phase === "configure"}
      <Button variant="ghost" size="sm" type="button" onclick={() => { history = loadAlignmentRuns() as AuditRecordView[]; phase = "history"; }}>
        Run history…
      </Button>
      <span class="flex-1"></span>
      <Button variant="outline" size="sm" type="button" onclick={() => (open = false)}>Cancel</Button>
      <Button
        variant="default"
        size="sm"
        type="button"
        disabled={runnableItems.length === 0}
        onclick={enterReview}
      >
        Review run… ({runnableItems.length})
      </Button>
    {:else if phase === "history"}
      <Button variant="outline" size="sm" type="button" onclick={() => (phase = plan ? "configure" : "probe")}>Back</Button>
      <Button variant="default" size="sm" type="button" onclick={() => (open = false)}>Close</Button>
    {:else if phase === "confirm"}
      <Button variant="outline" size="sm" type="button" onclick={() => (phase = "configure")}>Back</Button>
      <Button variant="destructive" size="sm" type="button" disabled={!ack || ((plan?.limitations?.length ?? 0) > 0 && !limitationsAck) || !(startGate?.ok ?? false)} onclick={() => void startRun()}>
        Start {ALIGNMENT_MODE_LABELS[mode]} run
      </Button>
    {:else if phase === "running"}
      <Button variant="outline" size="sm" type="button" onclick={() => handle?.cancel()}>Cancel run</Button>
    {:else if phase === "report"}
      {#if audit}
        <Button variant="outline" size="sm" type="button" onclick={() => void exportRecord(audit!, "md")}>Export Markdown</Button>
        <Button variant="outline" size="sm" type="button" onclick={() => void exportRecord(audit!, "json")}>Export JSON</Button>
      {/if}
      <Button variant="default" size="sm" type="button" onclick={() => (open = false)}>Done</Button>
    {/if}
  {/snippet}
</DialogShell>
