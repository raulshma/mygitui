<script lang="ts">
  /**
   * QuickTargetsChip — the footer quick-targets menu: a persistent chip in
   * the StatusBar extras cluster opening an adapted mini-mode dialog over
   * mygitui's machine targets (the composition pattern of adb_helper's
   * mini mode, reimplemented on mygitui seams — see `quickTargetsModel`):
   *
   *   - slim header: selected target + status, Refresh (rescan), an
   *     expand-to-Devices button, close;
   *   - notice strip: the selected Device's last connection failure;
   *   - target card (mini's daemon card): Local Host daemon start,
   *     paired-Host Sessions (refresh / open checkout / close live
   *     session), legacy-Device connect/disconnect + forget host key —
   *     each state-gated with the honest caption for its state;
   *   - target list (mini's device list): tap to select the card target;
   *   - pair/add card (mini's connect+pair rows): direct-TCP Host pairing
   *     (address+port → fingerprint → 6-digit code) and Add SSH Device;
   *   - last-operation footer (mini's command-history strip): the active
   *     repo's newest completed op, click-through to the recent-ops
   *     popover; plus "Hide for this repository" (per-repo chip hide).
   *
   * Perf contract: NO polling of its own. Data comes from the existing
   * stores (device registry/status events, the 15 s Host-resources lane)
   * plus one-shot fetches when the popover OPENs (hosts list + Local Host
   * status + device registry refresh) or on explicit Refresh/actions —
   * the cadence/forge popover precedent. Popover exclusivity is owned by
   * the StatusBar; this component owns outside-click/Escape + focus
   * restore (HostStatusChip idiom).
   */
  import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
  import { hostResources } from "$lib/stores/hostResources.svelte";
  import { opHistoryFor, kindLabel } from "$lib/stores/ops.svelte";
  import { openHostTab } from "$lib/stores/tabs.svelte";
  import { appSettings } from "$lib/state/appSettings.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import { overviewStore } from "$lib/overview/overviewStore.svelte";
  import { formatRelativeTime } from "$lib/git/format";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";
  import {
    hostCloseSession,
    hostEnsureLocal,
    hostLocalStatus,
    hostPairBeginTcp,
    hostPairConfirmTcp,
    hostSessions,
    hostsList,
    type HostLocalStatus,
    type HostSessionsResult,
    type PairedHost,
  } from "$lib/ipc/hosts";
  import {
    buildQuickTargets,
    defaultQuickTargetId,
    quickTargetCountsLabel,
    quickTargetsChipLabel,
    LOCAL_TARGET_ID,
    type QuickTarget,
  } from "./quickTargetsModel";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { floating } from "$lib/components/overlay/floating";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";

  let {
    open = $bindable(false),
    repoId = null,
    repoRoot = null,
    activeDeviceId = null,
    activeHostId = null,
    localHostId = null,
    localLabel = "Local Host",
  }: {
    /** Popover open state (StatusBar enforces one-at-a-time). */
    open?: boolean;
    /** Active tab id (last-operation footer); `null` with no repo open. */
    repoId?: string | null;
    /** Active tab root path (per-repo hide); `null` with no repo open. */
    repoRoot?: string | null;
    /** Active tab's legacy Device id, if any (default selection). */
    activeDeviceId?: string | null;
    /** Active tab's paired-Host id, if any (default selection). */
    activeHostId?: string | null;
    /** Local Host id (default-selection resolution). */
    localHostId?: string | null;
    /** Local Host display label. */
    localLabel?: string;
  } = $props();

  const iconDevices = $derived(appIcon("devices")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconClose = $derived(appIcon("close")!);
  const iconAlert = $derived(appIcon("triangle-alert")!);

  // -- targets data (one-shot fetches; stores own the live lanes) -----------

  let hosts = $state<PairedHost[]>([]);
  let localStatus = $state<HostLocalStatus | null>(null);
  let loaded = $state(false);
  let loading = $state(false);
  let loadError = $state<string | null>(null);
  let selectedId = $state<string>(LOCAL_TARGET_ID);
  let busy = $state(false);

  const localRegistered = $derived((localStatus?.fingerprint ?? "").length > 0);

  const built = $derived(
    buildQuickTargets({
      local: loaded
        ? {
            label: localLabel,
            registered: localRegistered,
            detail: localRegistered
              ? `${(localStatus?.fingerprint ?? "").slice(0, 16)}… · autostart ${localStatus?.autostart ?? ""}`
              : "Daemon not initialised yet",
          }
        : null,
      hosts,
      devices: remoteDevices.devices,
    }),
  );
  const targets = $derived(built.targets);
  const counts = $derived(built.counts);
  const chipLabel = $derived(quickTargetsChipLabel(counts));
  const selected: QuickTarget | null = $derived(
    targets.find((t) => t.id === selectedId) ?? targets[0] ?? null,
  );

  async function refreshTargets(applyDefaultSelection: boolean): Promise<void> {
    loading = true;
    try {
      const [hostsResult, localResult] = await Promise.allSettled([
        hostsList(),
        hostLocalStatus(),
        remoteDevices.load(),
      ]);
      if (hostsResult.status === "fulfilled") {
        hosts = hostsResult.value.hosts;
      }
      if (localResult.status === "fulfilled") {
        localStatus = localResult.value;
      }
      const failed = [hostsResult, localResult].find((r) => r.status === "rejected");
      loadError =
        failed?.status === "rejected" ? describeError(failed.reason) : null;
      loaded = true;
      if (applyDefaultSelection) {
        const fresh = buildQuickTargets({
          local: {
            label: localLabel,
            registered: localRegistered,
            detail: "",
          },
          hosts,
          devices: remoteDevices.devices,
        });
        selectedId = defaultQuickTargetId({
          activeDeviceId,
          activeHostId,
          localHostId,
          targets: fresh.targets,
        });
      }
    } finally {
      loading = false;
    }
  }

  // -- selected-target slices -------------------------------------------------

  const selectedDevice = $derived.by(() => {
    if (selected?.kind !== "device" || selected.refId === null) return null;
    return remoteDevices.byId(selected.refId);
  });
  const selectedDeviceError = $derived(
    selected?.kind === "device" && selected.refId !== null
      ? (remoteDevices.lastError[selected.refId] ?? null)
      : null,
  );

  /** True when the selected target is the active tab's own Host/Device. */
  const selectedIsActiveTab = $derived.by(() => {
    if (selected === null) return false;
    if (selected.kind === "device") return selected.refId === activeDeviceId;
    if (selected.kind === "host") {
      return (
        activeDeviceId === null &&
        activeHostId !== null &&
        activeHostId !== localHostId &&
        selected.refId === activeHostId
      );
    }
    return activeDeviceId === null && (activeHostId === null || activeHostId === localHostId);
  });

  // -- Host sessions (fetched on select / refresh only) -----------------------

  let sessionsByHost = $state<Record<string, HostSessionsResult>>({});
  let sessionsError = $state<string | null>(null);
  let sessionsBusy = $state(false);

  const selectedSessions = $derived(
    selected?.kind === "host" && selected.refId !== null
      ? (sessionsByHost[selected.refId] ?? null)
      : null,
  );

  async function refreshSessions(hostId: string): Promise<void> {
    sessionsBusy = true;
    sessionsError = null;
    try {
      const data = await hostSessions(hostId);
      sessionsByHost = { ...sessionsByHost, [hostId]: data };
    } catch (err) {
      sessionsError = describeError(err);
    } finally {
      sessionsBusy = false;
    }
  }

  // Fetch a host's sessions the first time it is selected (cached after).
  $effect(() => {
    if (!open || selected?.kind !== "host" || selected.refId === null) return;
    if (sessionsByHost[selected.refId] === undefined && !sessionsBusy) {
      void refreshSessions(selected.refId);
    }
  });

  async function closeSession(hostId: string, sessionId: string): Promise<void> {
    busy = true;
    try {
      await hostCloseSession(hostId, sessionId, false);
      await refreshSessions(hostId);
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function openCheckout(hostId: string, path: string): Promise<void> {
    busy = true;
    try {
      const tab = await openHostTab(hostId, path);
      if (tab.openError !== null) {
        toast(tab.openError, { kind: "error" });
        return;
      }
      open = false;
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  // -- Local Host daemon -------------------------------------------------------

  async function startLocalDaemon(): Promise<void> {
    busy = true;
    try {
      const result = await hostEnsureLocal(true);
      toast(`Local Host daemon running (${result.host.fingerprint.slice(0, 9)}…).`, {
        kind: "success",
      });
      hostResources.ensureLocalHost();
      await refreshTargets(false);
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  // -- legacy Device lifecycle --------------------------------------------------

  async function toggleDeviceConnection(deviceId: string): Promise<void> {
    if (remoteDevices.statusOf(deviceId) === "connected") {
      await remoteDevices.disconnect(deviceId);
    } else {
      await remoteDevices.connect(deviceId);
    }
  }

  async function forgetDeviceKey(deviceId: string): Promise<void> {
    const outcome = await remoteDevices.forgetHostKey(deviceId);
    if (outcome === "forgotten") {
      toast("Host key forgotten — the next connection pins a new one.", { kind: "success" });
    } else if (outcome === "none") {
      toast("No pinned host key for this device.", { kind: "info" });
    }
  }

  // -- Host pairing (direct TCP; same calls as HostsPanel) ----------------------

  let pairAddress = $state("");
  let pairPort = $state("9410");
  let pairFingerprint = $state("");
  let pairCode = $state("");
  let pairTlsPin = $state<string | null>(null);
  let pairStep = $state<"idle" | "await-code" | "done">("idle");

  async function startPairing(): Promise<void> {
    busy = true;
    try {
      const started = await hostPairBeginTcp(pairAddress, Number(pairPort) || undefined);
      pairFingerprint = started.fingerprint;
      pairTlsPin = started.tls_pin;
      pairStep = "await-code";
      toast(
        `Host ${started.display_name} (${started.fingerprint.slice(0, 9)}…) — read the 6-digit code on the Host and enter it below.`,
      );
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function confirmPairing(): Promise<void> {
    busy = true;
    try {
      await hostPairConfirmTcp({
        address: pairAddress,
        port: Number(pairPort) || undefined,
        code: pairCode,
        expectedFingerprint: pairFingerprint,
        tlsPin: pairTlsPin ?? undefined,
      });
      pairStep = "done";
      toast("Paired. The Host record is pinned on this Client.", { kind: "success" });
      await refreshTargets(false);
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  // -- navigation / footer -------------------------------------------------------

  function openDevicesView(): void {
    open = false;
    overviewStore.enable();
  }

  function openAddDevice(): void {
    open = false;
    emitUiEvent("open-add-device");
  }

  function hideForThisRepo(): void {
    if (repoRoot === null) return;
    open = false;
    appSettings.setQuickTargetHidden(repoRoot, true);
    toast(
      "Quick targets menu hidden for this repository — unhide it in Settings → Performance.",
      { kind: "info" },
    );
  }

  const lastOp = $derived(repoId !== null ? (opHistoryFor(repoId)[0] ?? null) : null);
  const lastOpText = $derived(
    lastOp === null
      ? "No operations yet — results appear here."
      : `$ ${kindLabel(lastOp.kind)} · ${lastOp.outcome} · ${formatRelativeTime(Math.round(lastOp.finished_at / 1000))}`,
  );

  function openLastOp(): void {
    if (repoId === null || lastOp === null) return;
    open = false;
    emitUiEvent("op-history-open", { repoId });
  }

  // -- popover open/close (HostStatusChip idiom) ---------------------------------

  let anchorEl = $state<HTMLElement | null>(null);
  let popEl = $state<HTMLElement | null>(null);

  function toggle(event: MouseEvent): void {
    const trigger = event.currentTarget as HTMLElement;
    if (open) {
      open = false;
      anchorEl?.focus();
    } else {
      anchorEl = trigger;
      open = true;
    }
  }

  $effect(() => {
    if (!open) return;
    // Opening re-resolves the target list (one-shot) and re-defaults the
    // selection to the active tab's target — the Stores' live lanes carry
    // updates from there, so nothing polls while the popover sits open.
    void refreshTargets(true);
    const onPointerDown = (event: PointerEvent): void => {
      const t = event.target as Node | null;
      if (popEl?.contains(t) || anchorEl?.contains(t)) return;
      open = false;
    };
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === "Escape") {
        event.stopPropagation();
        open = false;
        anchorEl?.focus();
      }
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown, true);
    };
  });

  function dotClass(status: QuickTarget["status"]): string {
    switch (status) {
      case "connected":
        return "bg-emerald-500";
      case "connecting":
        return "bg-amber-500";
      case "disconnected":
        return "bg-muted-foreground/50";
      case "unknown":
        return "bg-muted-foreground/30 ring-1 ring-muted-foreground/40";
    }
  }

  const chipAria = $derived(
    `Quick targets — ${quickTargetCountsLabel(counts)} — click to open`,
  );
</script>

<span class="sb-qt relative inline-flex flex-none items-center">
  <button
    class="sb-qt-chip inline-flex h-full flex-none items-center gap-ui-2 rounded-full px-ui-2 tabular-nums text-muted-foreground transition-colors duration-[120ms] hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
    type="button"
    aria-label={chipAria}
    aria-haspopup="dialog"
    aria-expanded={open}
    data-qt-count={chipLabel}
    onclick={toggle}
  >
    <span class="inline-flex flex-none items-center" aria-hidden="true">
      <Icon icon={iconDevices} size={12} />
    </span>
    <span class="sb-qt-label flex-none wm-narrow:hidden">Hosts</span>
    {#if chipLabel}
      <span class="sb-qt-count flex-none">{chipLabel}</span>
    {/if}
  </button>

  {#if open}
    <div
      bind:this={popEl}
      class="sb-qt-popover fixed z-60 flex max-h-[min(82vh,44rem)] w-96 max-w-[calc(100vw-1rem)] flex-col gap-2 overflow-y-auto rounded-lg border border-border bg-popover p-3 text-ui-base text-popover-foreground shadow-md"
      role="dialog"
      aria-label="Quick targets"
      use:floating={{ anchor: anchorEl ?? undefined, above: true, alignEnd: true, gap: 6 }}
    >
      <!-- Header: selected target + status left; rescan / expand / close right. -->
      <div class="flex items-center gap-2">
        {#if selected !== null}
          <span
            class="size-1.5 flex-none rounded-full {dotClass(selected.status)}"
            aria-hidden="true"
          ></span>
          <span class="min-w-0 flex-1 truncate text-ui-meta font-semibold">
            {selected.label}
            <span class="font-normal text-muted-foreground">· {selected.statusWord}</span>
          </span>
        {:else}
          <span class="min-w-0 flex-1 truncate text-ui-meta font-semibold">Quick targets</span>
        {/if}
        <button
          class="inline-flex size-6 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary disabled:opacity-50"
          type="button"
          aria-label="Refresh targets"
          disabled={loading || busy}
          onclick={() => void refreshTargets(false)}
        >
          <Icon icon={iconRefresh} size={12} />
        </button>
        <button
          class="cursor-pointer rounded-sm border border-border px-1.5 py-px text-ui-meta hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          type="button"
          aria-label="Open Devices view"
          onclick={openDevicesView}
        >
          Devices
        </button>
        <button
          class="inline-flex size-5 cursor-pointer items-center justify-center rounded-sm p-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          type="button"
          aria-label="Close quick targets"
          onclick={() => {
            open = false;
            anchorEl?.focus();
          }}
        >
          <Icon icon={iconClose} size={12} />
        </button>
      </div>

      {#if loadError !== null}
        <div
          class="flex items-center gap-2 rounded-md border border-destructive/30 bg-destructive/10 px-2 py-1.5"
          role="alert"
        >
          <p class="min-w-0 flex-1 text-ui-micro text-destructive">
            Couldn't load targets: {loadError}
          </p>
          <Button
            size="xs"
            variant="outline"
            class="flex-none"
            disabled={loading}
            onclick={() => void refreshTargets(false)}>Retry</Button
          >
        </div>
      {/if}

      {#if selectedDeviceError !== null}
        <!-- Notice strip (mini's daemon notice): the selected Device's
             last connection failure, verbatim from the store. -->
        <div
          class="flex items-start gap-1.5 rounded-md border border-amber-500/40 bg-amber-500/10 px-2 py-1.5"
          role="status"
        >
          <span class="mt-px inline-flex flex-none text-amber-600 dark:text-amber-400" aria-hidden="true">
            <Icon icon={iconAlert} size={12} />
          </span>
          <p class="min-w-0 flex-1 text-ui-micro leading-[1.4] text-muted-foreground">
            {selectedDeviceError}
          </p>
        </div>
      {/if}

      <!-- Target card (mini's daemon card): state + state-gated actions. -->
      {#if selected !== null}
        <section
          class="flex flex-col gap-1.5 rounded-lg border border-border bg-card px-2.5 py-2"
          aria-label={`Selected target ${selected.label}`}
        >
          <div class="flex items-baseline justify-between gap-2">
            <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
              {selected.kind === "local"
                ? "Local Host"
                : selected.kind === "host"
                  ? "Paired Host"
                  : "Device"}
            </span>
            <span
              class="min-w-0 truncate font-mono text-ui-micro text-muted-foreground"
              title={selected.detail}
            >
              {selected.detail}
            </span>
          </div>

          {#if selected.kind === "local"}
            <p
              class="m-0 font-mono text-ui-meta {localRegistered
                ? 'text-primary-ink'
                : 'text-amber-600 dark:text-amber-400'}"
                role="status"
            >
              {localRegistered
                ? `Daemon registered · autostart ${localStatus?.autostart ?? ""}`
                : "Stopped — Start daemon registers autostart and launches the Local Host"}
            </p>
            <div class="flex flex-wrap items-center gap-1.5">
              <Button
                size="xs"
                disabled={busy || loading}
                onclick={() => void startLocalDaemon()}
              >
                {localRegistered ? "Ensure daemon running" : "Start daemon"}
              </Button>
              <Button size="xs" variant="outline" onclick={openDevicesView}>Hosts panel</Button>
            </div>
          {:else if selected.kind === "host" && selected.refId !== null}
            {@const hostId = selected.refId}
            <p class="m-0 font-mono text-ui-meta text-primary-ink" role="status">
              Paired{selectedSessions !== null
                ? ` · ${selectedSessions.sessions.filter((s) => !s.closed).length} live session${selectedSessions.sessions.filter((s) => !s.closed).length === 1 ? "" : "s"}`
                : " · sessions load on demand"}
            </p>
            {#if sessionsError !== null}
              <p class="m-0 text-ui-micro text-destructive" role="alert">{sessionsError}</p>
            {/if}
            <div class="flex flex-wrap items-center gap-1.5">
              <Button
                size="xs"
                variant="outline"
                disabled={sessionsBusy || busy}
                onclick={() => void refreshSessions(hostId)}
              >
                {sessionsBusy ? "Loading sessions…" : "Refresh sessions"}
              </Button>
            </div>
            {#if selectedSessions !== null && selectedSessions.checkouts.length > 0}
              <div class="flex flex-col gap-1">
                <span class="text-ui-micro font-semibold uppercase tracking-[0.06em] text-muted-foreground">Checkouts</span>
                <div class="flex flex-wrap gap-1.5">
                  {#each selectedSessions.checkouts as checkout (checkout.checkout_id)}
                    <button
                      type="button"
                      class="max-w-64 truncate rounded-full border border-border bg-background px-2 py-0.5 text-ui-meta hover:bg-accent disabled:opacity-50"
                      disabled={busy}
                      title={checkout.path}
                      onclick={() => void openCheckout(hostId, checkout.path)}
                    >
                      {checkout.display_name}
                    </button>
                  {/each}
                </div>
              </div>
            {/if}
            {#if selectedSessions !== null}
              {#each selectedSessions.sessions as session (session.session_id)}
                <div class="flex items-center gap-2 rounded-md bg-muted/40 px-2 py-1.5">
                  <span
                    class="size-1.5 flex-none rounded-full {session.closed ? 'bg-muted-foreground' : 'bg-emerald-500'}"
                    aria-hidden="true"
                  ></span>
                  <span class="font-mono text-ui-micro" title={session.session_id}>
                    {session.session_id.slice(0, 12)}…
                  </span>
                  <span class="flex-1 text-ui-micro text-muted-foreground">
                    {session.closed ? "closed" : "live"} · {session.terminals} terminals
                  </span>
                  {#if !session.closed}
                    <Button
                      size="xs"
                      variant="ghost"
                      class="flex-none text-destructive hover:text-destructive"
                      disabled={busy}
                      onclick={() => void closeSession(hostId, session.session_id)}
                    >
                      Close
                    </Button>
                  {/if}
                </div>
              {:else}
                <p class="m-0 text-ui-micro text-muted-foreground">No sessions yet.</p>
              {/each}
            {/if}
          {:else if selected.kind === "device" && selected.refId !== null && selectedDevice !== null}
            {@const deviceId = selected.refId}
            <p
              class="m-0 font-mono text-ui-meta {selected.status === 'connected'
                ? 'text-primary-ink'
                : selected.status === 'connecting'
                  ? 'text-amber-600 dark:text-amber-400'
                  : 'text-muted-foreground'}"
              role="status"
            >
              {selected.statusWord} · poll {selectedDevice.profile.poll_secs}s
            </p>
            {#if selected.status === "disconnected"}
              <p class="m-0 text-ui-micro text-muted-foreground">
                {selectedDeviceError ??
                  "Not connected — Connect establishes the SSH session; host-key and auth prompts appear in the app when they arrive."}
              </p>
            {:else if selected.status === "connecting"}
              <p class="m-0 text-ui-micro text-muted-foreground">
                Connecting… approve any host-key/auth prompt in the app.
              </p>
            {/if}
            <div class="flex flex-wrap items-center gap-1.5">
              <Button
                size="xs"
                variant={selected.status === "connected" ? "outline" : "default"}
                disabled={selected.status === "connecting"}
                onclick={() => void toggleDeviceConnection(deviceId)}
              >
                {selected.status === "connected" ? "Disconnect" : "Connect"}
              </Button>
              <Button
                size="xs"
                variant="ghost"
                onclick={() => void forgetDeviceKey(deviceId)}
              >
                Forget host key
              </Button>
              {#if selectedIsActiveTab}
                <Button
                  size="xs"
                  variant="outline"
                  disabled={hostResources.fetching}
                  onclick={() => void hostResources.refresh()}
                >
                  Refresh perf
                </Button>
              {/if}
              <Button size="xs" variant="outline" onclick={openDevicesView}>Device details</Button>
            </div>
          {/if}

          {#if selectedIsActiveTab}
            <p class="m-0 text-ui-micro text-muted-foreground">
              Active tab's target{hostResources.resources !== null
                ? ` · sampled ${new Date(hostResources.resources.sampledAtMs).toLocaleTimeString()}`
                : hostResources.error !== null
                  ? ` · perf unavailable: ${hostResources.error}`
                  : ""}
            </p>
          {/if}
        </section>
      {/if}

      <!-- Target list (mini's device list): tap to select. -->
      <section class="flex flex-col gap-1" aria-label="Targets">
        <div class="flex items-baseline justify-between gap-2">
          <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
            Targets
          </span>
          <span class="font-mono text-ui-micro text-muted-foreground">
            {quickTargetCountsLabel(counts)}
          </span>
        </div>
        {#if loading && !loaded}
          <p class="m-0 text-ui-meta text-muted-foreground">Loading targets…</p>
        {:else if targets.length === 0}
          <p class="m-0 text-ui-meta text-muted-foreground">
            No targets yet — start the Local Host daemon or pair/add one below.
          </p>
        {:else}
          {#each targets as target (target.id)}
            <button
              type="button"
              class="flex w-full cursor-pointer items-center gap-2 rounded-md border px-2 py-1.5 text-left focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary {selectedId ===
              target.id
                ? 'border-primary bg-card'
                : 'border-border hover:bg-accent'}"
              aria-pressed={selectedId === target.id}
              onclick={() => (selectedId = target.id)}
            >
              <span
                class="size-1.5 flex-none rounded-full {dotClass(target.status)}"
                aria-hidden="true"
              ></span>
              <span class="flex min-w-0 flex-1 flex-col">
                <span class="truncate text-ui-meta font-medium">{target.label}</span>
                <span class="truncate font-mono text-ui-micro text-muted-foreground">{target.detail}</span>
              </span>
              <span class="flex-none text-ui-micro text-muted-foreground">{target.statusWord}</span>
            </button>
          {/each}
        {/if}
        {#if counts.hosts === 0 && counts.devices === 0 && loaded}
          <p class="m-0 text-ui-micro text-muted-foreground">
            No paired hosts or devices yet — pair or add one below.
          </p>
        {/if}
      </section>

      <!-- Pair / add (mini's connect + pair rows, adapted). -->
      <section class="flex flex-col gap-1.5" aria-label="Pair or add a target">
        <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
          Pair a Host
        </span>
        <p class="m-0 text-ui-micro leading-[1.4] text-muted-foreground">
          The Host must run <code class="font-mono">mygitui host daemon</code>. Compare the
          fingerprint with <code class="font-mono">mygitui host admin fingerprint</code> on the
          Host before entering its code.
        </p>
        <div class="flex items-center gap-1.5">
          <label class="sr-only" for="qt-pair-address">Host address (IP or name)</label>
          <Input
            id="qt-pair-address"
            class="min-w-0 flex-1"
            placeholder="Host address (IP or name)"
            bind:value={pairAddress}
          />
          <label class="sr-only" for="qt-pair-port">Port</label>
          <Input
            id="qt-pair-port"
            class="w-20 flex-none text-center"
            placeholder="9410"
            bind:value={pairPort}
          />
          <Button
            size="xs"
            disabled={busy || !pairAddress.trim()}
            onclick={() => void startPairing()}
          >
            Begin pairing
          </Button>
        </div>
        {#if pairStep === "await-code"}
          <p class="m-0 text-ui-micro leading-[1.4] text-muted-foreground">
            Read the 6-digit code on the Host and confirm it matches this fingerprint:
          </p>
          <p
            class="m-0 rounded-md border border-border bg-muted/40 px-2 py-1.5 font-mono text-ui-meta break-all select-all"
            title={pairFingerprint}
          >
            {pairFingerprint}
          </p>
          <div class="flex items-center gap-1.5">
            <label class="sr-only" for="qt-pair-code">6-digit code</label>
            <Input
              id="qt-pair-code"
              class="w-36 flex-none text-center tracking-[0.3em]"
              placeholder="6-digit code"
              inputmode="numeric"
              bind:value={pairCode}
            />
            <Button
              size="xs"
              disabled={busy || pairCode.trim().length !== 6}
              onclick={() => void confirmPairing()}
            >
              Confirm pairing
            </Button>
          </div>
        {:else if pairStep === "done"}
          <p class="m-0 text-ui-meta font-medium text-[color:var(--app-added)]">
            Paired — this Client is now a Driver on the Host.
          </p>
        {/if}
        <div class="flex items-center gap-2 pt-0.5">
          <Button size="xs" variant="outline" onclick={openAddDevice}>
            Add SSH Device…
          </Button>
          <span class="min-w-0 text-ui-micro text-muted-foreground">
            Legacy SSH devices use the full form in Devices.
          </span>
        </div>
      </section>

      <!-- Footer: last operation (mini's history strip) + per-repo hide. -->
      <div class="flex items-center gap-2 border-t border-border pt-2">
        <button
          type="button"
          class="min-w-0 flex-1 cursor-pointer truncate text-left font-mono text-ui-micro focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary disabled:cursor-default {lastOp?.outcome ===
          'failed'
            ? 'text-destructive'
            : 'text-muted-foreground'}"
          disabled={lastOp === null}
          title={lastOp === null ? "No operations yet" : "Open recent operations"}
          aria-label={lastOp === null ? lastOpText : `Last operation: ${lastOpText} — open recent operations`}
          onclick={openLastOp}
        >
          {lastOpText}
        </button>
        {#if repoRoot !== null}
          <button
            type="button"
            class="flex-none cursor-pointer rounded-sm px-1.5 py-px text-ui-micro text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
            title="Hide this menu in the footer for the active repository (unhide in Settings → Performance)"
            onclick={hideForThisRepo}
          >
            Hide for this repo
          </button>
        {/if}
      </div>
    </div>
  {/if}
</span>
