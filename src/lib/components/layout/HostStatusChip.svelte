<script lang="ts">
  /**
   * HostStatusChip — the footer Host readout + overload popover
   * (ADR 0010): ONE persistent chip in the StatusBar extras cluster.
   *
   * Host target: always labelled with the Host's name plus compact
   * ICON segments (cpu / memory / hard-drive glyph + value, no text
   * labels); at Narrow width the RAM/disk segments hide (name + CPU
   * remain). There is deliberately NO tooltip — the values speak for
   * themselves (`aria-label` still spells them out for assistive tech)
   * and clicking opens the popover: raw gauges (pressure-toned),
   * per-disk table, severe-kind explanations with the T3 dismissal
   * row, and — when the Host is unreachable — an explicit unavailable
   * state with no numbers (a stale sample is never shown as current).
   *
   * Pressure toning: a non-dismissed `severe` kind tones the chip AND
   * its segment red; any `elevated` kind tones its segment (and, when
   * nothing is severe, the chip) amber — so the current pressure is
   * readable at a glance without opening the popover. Dismissed severe
   * kinds render neutral (the warning was silenced on purpose).
   *
   * Legacy Device target: perf is probed over SSH (same gauges/popover
   * once a sample lands); before that — or when the probe fails — the
   * pre-existing device chip renders degraded, labelled with the error,
   * never fabricated numbers.
   *
   * Popover exclusivity is owned by the StatusBar (one popover at a
   * time across the right cluster); this component owns only its
   * outside-click/Escape close + focus restore (cadence idiom).
   */
  import { hostResources } from "$lib/stores/hostResources.svelte";
  import {
    chipText,
    elevatedKinds,
    formatBytes,
    formatCpuPercent,
    memoryText,
    storageText,
  } from "$lib/stores/hostResources.svelte";
  import type { HostResources, PressureKind, PressureLevel } from "$lib/ipc/hosts";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { floating } from "$lib/components/overlay/floating";

  let {
    open = $bindable(false),
    deviceLabel = null,
    deviceStatusWord = "",
    deviceConnected = false,
    deviceHint = "",
  }: {
    /** Popover open state (StatusBar enforces one-at-a-time). */
    open?: boolean;
    /** Legacy Device identity label (device targets only). */
    deviceLabel?: string | null;
    deviceStatusWord?: string;
    deviceConnected?: boolean;
    deviceHint?: string;
  } = $props();

  const iconHost = $derived(appIcon("devices")!);
  const iconAlert = $derived(appIcon("triangle-alert")!);
  const iconCloud = $derived(appIcon("cloud")!);
  const iconClose = $derived(appIcon("close")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconCpu = $derived(appIcon("cpu")!);
  const iconMemory = $derived(appIcon("memory")!);
  const iconDisk = $derived(appIcon("hard-drive")!);

  const target = $derived(hostResources.target);
  const resources = $derived(hostResources.resources);
  const isDevice = $derived(target?.kind === "device");
  const severe = $derived(hostResources.severeKinds());
  const elevated = $derived(elevatedKinds(resources));

  /**
   * Effective pressure level for a footer segment: raw level, except a
   * dismissed severe renders neutral (its warning was silenced). The
   * popover gauges keep the RAW levels — only the chip tones down.
   */
  function segmentLevel(kind: PressureKind): PressureLevel {
    if (resources === null) return "none";
    const raw = resources.pressure[kind];
    if (raw === "severe") {
      return severe.includes(kind) ? "severe" : "none";
    }
    return raw;
  }

  const worstLevel = $derived.by((): PressureLevel => {
    if (severe.length > 0) return "severe";
    if (elevated.length > 0) return "elevated";
    return "none";
  });

  // -- copy helpers ------------------------------------------------------------

  function kindTitle(kind: PressureKind, hostLabel: string): string {
    switch (kind) {
      case "memory":
        return `${hostLabel} is low on memory`;
      case "disk":
        return `${hostLabel} is almost out of disk space`;
      case "cpu":
      case "io":
        return `${hostLabel} is overloaded`;
    }
  }

  function kindExplanation(kind: PressureKind, r: HostResources): string {
    switch (kind) {
      case "cpu":
        return "The processor is saturated, so queued work waits. Stopping heavy background work helps.";
      case "memory":
        return "Little memory is left for new work; running jobs may slow while the system reclaims it.";
      case "io":
        return "Disk input/output is saturated, so file reads and writes stall.";
      case "disk": {
        const free =
          r.storage !== null
            ? ` ${formatBytes(r.storage.freeBytes)} left on ${r.storage.mount}.`
            : "";
        return `Almost no disk space remains.${free} Clones, checkouts and caches need room there.`;
      }
    }
  }

  const KIND_LABEL: Record<PressureKind, string> = {
    cpu: "CPU",
    memory: "Memory",
    io: "Disk I/O",
    disk: "Disk",
  };

  const chipAria = $derived.by(() => {
    if (target === null) return "";
    if (resources !== null) {
      const base = chipText(resources, target.label);
      return severe.length > 0
        ? `${base}. ${kindTitle(severe[0]!, target.label)} — click for details`
        : `${base} — click for details`;
    }
    return hostResources.error !== null
      ? `${target.label} — host resources unavailable: ${hostResources.error}`
      : `${target.label} — host resources loading`;
  });

  // -- popover open/close --------------------------------------------------------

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

  // -- gauge rows ------------------------------------------------------------------

  function gaugePct(kind: PressureKind, r: HostResources): number {
    switch (kind) {
      case "cpu":
        return r.cpuPercent ?? 0;
      case "memory":
        return r.memoryTotalBytes > 0
          ? (r.memoryUsedBytes / r.memoryTotalBytes) * 100
          : 0;
      case "disk":
        return r.storage !== null && r.storage.totalBytes > 0
          ? ((r.storage.totalBytes - r.storage.freeBytes) / r.storage.totalBytes) * 100
          : 0;
      case "io":
        return 0;
    }
  }

  function gaugeValue(kind: PressureKind, r: HostResources): string {
    switch (kind) {
      case "cpu":
        return formatCpuPercent(r.cpuPercent);
      case "memory":
        return memoryText(r);
      case "disk":
        return r.storage !== null
          ? `${formatBytes(r.storage.freeBytes)} free of ${formatBytes(r.storage.totalBytes)}`
          : "—";
      case "io":
        return "—";
    }
  }

  function barClass(level: PressureLevel): string {
    if (level === "severe") return "bg-destructive";
    if (level === "elevated") return "bg-amber-500";
    return "bg-primary";
  }
</script>

{#if target !== null}
  {#if isDevice && resources === null}
    <!-- Legacy Device without a live sample yet: probed over SSH, so
         this state is transient (loading) or an honest failure — never a
         permanent "unavailable", and no tooltip: the state is printed
         inline (`perf unavailable` / `perf via SSH…`). -->
    <span
      class="sb-device inline-flex flex-none items-center gap-ui-2 px-ui-1"
      class:text-foreground={deviceConnected}
      data-status={deviceConnected ? "connected" : "disconnected"}
      role="status"
      aria-label={hostResources.error ?? deviceHint}
    >
      <span
        class="inline-flex flex-none items-center"
        class:text-primary-ink={deviceConnected}
        class:opacity-50={!deviceConnected}
        aria-hidden="true"
      >
        <Icon icon={iconCloud} size={12} />
      </span>
      {#if deviceLabel !== null}
        <span class="sb-device-name min-w-0 max-w-56 truncate">{deviceLabel}</span>
      {/if}
      <span class="flex-none">{deviceStatusWord}</span>
      <span class="sb-host-perf-na flex-none text-muted-foreground wm-narrow:hidden">
        {hostResources.error !== null ? "· perf unavailable" : "· perf via SSH…"}
      </span>
    </span>
  {:else}
    <span class="sb-host relative inline-flex flex-none items-center">
      <!-- No tooltip on the perf chip (click opens the details popover);
          the aria-label still spells out every value for assistive tech. -->
      <button
        class="sb-host-chip inline-flex h-full flex-none items-center gap-ui-2 rounded-full px-ui-2 tabular-nums transition-colors duration-[120ms] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary {worstLevel ===
        'severe'
          ? 'bg-destructive/15 font-medium text-destructive'
          : worstLevel === 'elevated'
            ? 'bg-amber-500/15 font-medium text-amber-700 dark:text-amber-400'
            : 'text-muted-foreground hover:bg-accent hover:text-accent-foreground'}"
        type="button"
        aria-label={chipAria}
        aria-haspopup="dialog"
        aria-expanded={open}
        data-host={target.hostId ?? ""}
        data-pressure={worstLevel}
        onclick={toggle}
      >
        <span
          class="inline-flex flex-none items-center"
          class:text-primary-ink={worstLevel === 'none'}
          aria-hidden="true"
        >
          {#if severe.length > 0}
            <Icon icon={iconAlert} size={12} />
          {:else}
            <Icon icon={iconHost} size={12} />
          {/if}
        </span>
        <span class="sb-host-name min-w-0 max-w-40 truncate">{target.label}</span>
        {#if resources !== null}
          {@const segClass = (kind: PressureKind) =>
            segmentLevel(kind) === 'severe'
              ? 'text-destructive'
              : segmentLevel(kind) === 'elevated'
                ? 'text-amber-600 dark:text-amber-400'
                : ''}
          <span
            class="sb-host-seg flex-none inline-flex items-center gap-ui-1 {segClass('cpu')}"
            data-kind="cpu"
            data-level={segmentLevel('cpu')}
          >
            <span class="inline-flex flex-none items-center" aria-hidden="true">
              <Icon icon={iconCpu} size={12} />
            </span>
            <span>{formatCpuPercent(resources.cpuPercent)}</span>
          </span>
          <span
            class="sb-host-seg flex-none inline-flex items-center gap-ui-1 wm-narrow:hidden {segClass('memory')}"
            data-kind="memory"
            data-level={segmentLevel('memory')}
          >
            <span class="inline-flex flex-none items-center" aria-hidden="true">
              <Icon icon={iconMemory} size={12} />
            </span>
            <span>{memoryText(resources)}</span>
          </span>
          <span
            class="sb-host-seg flex-none inline-flex items-center gap-ui-1 wm-narrow:hidden {segClass('disk')}"
            data-kind="disk"
            data-level={segmentLevel('disk')}
          >
            <span class="inline-flex flex-none items-center" aria-hidden="true">
              <Icon icon={iconDisk} size={12} />
            </span>
            <span>{storageText(resources)}</span>
          </span>
        {:else if hostResources.error !== null}
          <span class="flex-none">unavailable</span>
        {:else}
          <span class="flex-none opacity-70">…</span>
        {/if}
      </button>
      {#if open}
        <div
          bind:this={popEl}
          class="sb-host-popover fixed z-60 flex w-80 max-w-[calc(100vw-1rem)] flex-col gap-2 rounded-lg border border-border bg-popover p-3 text-ui-base text-popover-foreground shadow-md"
          role="dialog"
          aria-label={`Host resources for ${target.label}`}
          use:floating={{ anchor: anchorEl ?? undefined, above: true, alignEnd: true, gap: 6 }}
        >
          <div class="flex items-center gap-2">
            <span class="min-w-0 flex-1 truncate text-ui-meta font-semibold">
              {target.label}
            </span>
            {#if resources !== null}
              <span class="flex-none text-ui-micro text-muted-foreground">
                {new Date(resources.sampledAtMs).toLocaleTimeString()}
              </span>
            {/if}
            <button
              class="inline-flex size-6 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary disabled:opacity-50"
              type="button"
              aria-label="Refresh host resources"
              disabled={hostResources.fetching}
              onclick={() => void hostResources.refresh()}
            >
              <Icon icon={iconRefresh} size={12} />
            </button>
            <button
              class="inline-flex size-5 cursor-pointer items-center justify-center rounded-sm p-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
              type="button"
              aria-label="Close host resources"
              onclick={() => {
                open = false;
                anchorEl?.focus();
              }}
            >
              <Icon icon={iconClose} size={12} />
            </button>
          </div>

          {#if resources === null}
            <div role="status">
              <p class="text-ui-meta font-medium">Host unavailable</p>
              <p class="mt-0.5 text-ui-micro leading-[1.4] text-muted-foreground">
                {hostResources.error ??
                  "No sample yet."}
                Numbers are hidden while the Host is unreachable — a stale sample is never shown
                as current, and no overload warning is raised from one.
              </p>
            </div>
          {:else}
            <!-- Raw gauges (pressure-toned bars; elevated shows here only). -->
            <div class="flex flex-col gap-1.5" aria-label="Host resources">
              {#each (["cpu", "memory", "disk"] as const) as kind (kind)}
                <div class="flex items-center gap-2">
                  <span class="w-14 flex-none text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
                    {kind === "memory" ? "RAM" : KIND_LABEL[kind]}
                  </span>
                  <span class="h-1 min-w-0 flex-1 overflow-hidden rounded-full bg-muted">
                    <span
                      class="block h-full rounded-full {barClass(resources.pressure[kind])}"
                      style="width: {Math.min(100, Math.max(0, gaugePct(kind, resources)))}%"
                    ></span>
                  </span>
                  <span class="flex-none text-ui-meta tabular-nums">
                    {gaugeValue(kind, resources)}
                  </span>
                </div>
              {/each}
            </div>

            {#if severe.length > 0}
              <div class="flex flex-col gap-1.5" aria-label="Overload warnings">
                {#each severe as kind (kind)}
                  <div
                    class="rounded-md border border-destructive/30 bg-destructive/10 px-2 py-1.5"
                    role="alert"
                  >
                    <p class="text-ui-meta font-medium text-destructive">
                      {kindTitle(kind, target.label)}
                    </p>
                    <p class="mt-0.5 text-ui-micro leading-[1.4] text-muted-foreground">
                      {kindExplanation(kind, resources)}
                    </p>
                  </div>
                {/each}
                <div class="flex items-center gap-1.5" role="group" aria-label="Dismiss overload warning">
                  <span class="text-ui-micro text-muted-foreground">Hide warning:</span>
                  <button
                    class="sb-host-dismiss cursor-pointer rounded-sm border border-border px-1.5 py-px text-ui-meta hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
                    type="button"
                    onclick={() => hostResources.dismissSevere("episode")}
                  >
                    Until it clears
                  </button>
                  <button
                    class="sb-host-dismiss cursor-pointer rounded-sm border border-border px-1.5 py-px text-ui-meta hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
                    type="button"
                    onclick={() => hostResources.dismissSevere("hour")}
                  >
                    For 1 hour
                  </button>
                  <button
                    class="sb-host-dismiss cursor-pointer rounded-sm border border-border px-1.5 py-px text-ui-meta hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
                    type="button"
                    onclick={() => hostResources.dismissSevere("tomorrow")}
                  >
                    Until tomorrow
                  </button>
                </div>
              </div>
            {/if}

            {#if elevated.length > 0}
              <p class="text-ui-micro text-amber-600 dark:text-amber-400" role="status">
                Elevated pressure: {elevated.map((k) => KIND_LABEL[k]).join(", ")}.
              </p>
            {/if}

            {#if resources.disks.length > 0}
              <div class="flex flex-col gap-0.5" aria-label="Disks">
                <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
                  Disks
                </span>
                {#each resources.disks as disk (disk.mount)}
                  <div class="flex items-baseline gap-2 text-ui-meta">
                    <span class="min-w-0 flex-1 truncate" title={disk.mount}>
                      {disk.label && disk.label !== disk.mount ? `${disk.label} ` : ""}{disk.mount}
                    </span>
                    <span class="flex-none tabular-nums text-muted-foreground">
                      {formatBytes(disk.totalBytes - disk.freeBytes)} / {formatBytes(disk.totalBytes)} used
                    </span>
                  </div>
                {/each}
              </div>
            {/if}

            {#if resources.os === "windows"}
              <p class="text-ui-micro leading-[1.4] text-muted-foreground">
                CPU and disk-I/O pressure aren't reported on Windows (no stall signal); the gauges
                above are live.
              </p>
            {/if}
          {/if}
        </div>
      {/if}
    </span>
  {/if}
{/if}
