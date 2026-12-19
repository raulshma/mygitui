<script lang="ts">
  /**
   * AdbMiniChip — the footer Android mini menu: a persistent chip opening
   * the native mini-mode dialog (adb_helper `mini.rs` composition,
   * reimplemented on mygitui seams; see `$lib/stores/adb.svelte`):
   *
   *   - slim header: daemon health (click toggles the command-history
   *     overlay), scan, expand-to-Actions, close;
   *   - notice strip: the newest failed adb command;
   *   - ADB daemon card: endpoint, latency/poll, Start / Restart / Kill;
   *   - device list: counts, tap-to-select (persisted), Prompt RSA for
   *     unauthorized targets, honest empty states;
   *   - quick actions for the active target, state-gated exactly like
   *     mini (scrcpy / logcat toggle / install & launch / TCP-IP /
   *     reboot; unauthorized + offline guidance captions);
   *   - wireless connect + pair fields;
   *   - last-command footer opening the history overlay.
   *
   * Perf contract: the store polls ONLY while this popover is open
   * (2 s wire snapshot — no process spawns); logcat/deploy stream
   * through the existing action runner. Popover exclusivity is owned
   * by the StatusBar (HostStatusChip idiom: outside-click/Escape close,
   * focus restore).
   */
  import { onMount } from "svelte";
  import { adbStore, adbDeviceCounts, adbLatencyLabel, androidInstallScript } from "$lib/stores/adb.svelte";
  import { hostsList, type PairedHost } from "$lib/ipc/hosts";
  import ThemeToggle from "$lib/components/ThemeToggle.svelte";
  import { projectsStore } from "$lib/stores/projects.svelte";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import type { AdbTarget } from "$lib/ipc/types";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { floating } from "$lib/components/overlay/floating";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";

  let { open = $bindable(false) }: { open?: boolean } = $props();

  // One-shot snapshot on mount so the chip badge/status is populated
  // from launch (mini's persistent header); polling remains open-only.
  // The target-Host list (Q47) loads best-effort: Tauri paired Hosts;
  // any failure just leaves the local lane as the only option.
  let targetHosts = $state<PairedHost[]>([]);
  onMount(() => {
    if (adbStore.snapshot === null) void adbStore.refresh();
    void hostsList()
      .then((l) => {
        targetHosts = l.hosts;
      })
      .catch(() => {
        targetHosts = [];
      });
  });

  function onTargetChange(e: Event): void {
    const v = (e.currentTarget as HTMLSelectElement).value;
    adbStore.setTargetHost(v === "" ? null : v);
  }

  const iconDevices = $derived(appIcon("devices")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconClose = $derived(appIcon("close")!);
  const iconAlert = $derived(appIcon("triangle-alert")!);

  const snapshot = $derived(adbStore.snapshot);
  const counts = $derived(adbDeviceCounts(snapshot));
  const active = $derived(adbStore.activeTarget());
  const port = $derived(
    snapshot?.endpoint.split(":").at(-1)?.trim() || "5037",
  );
  const daemonStatus = $derived(
    snapshot?.daemon_running
      ? `Running · ${adbLatencyLabel(snapshot.latency_ms)}`
      : "Stopped",
  );

  // Deploy gating (mini's has_project): an Android install script in the
  // ACTIVE local repository. Remote tabs can't deploy (no local adb path).
  const deployTarget = $derived.by(() => {
    const tab = tabStore.active;
    if (tab === null || tab.deviceId || tab.hostId) return null;
    return androidInstallScript(projectsStore.projectsFor(tab.id));
  });

  const lastHistory = $derived(adbStore.history.at(-1) ?? null);
  const lastFailed = $derived(lastHistory?.failed === true);

  let address = $state("");
  let pairCode = $state("");
  let historyOpen = $state(false);

  function busy(key: string): boolean {
    return adbStore.busyOps[key] === true;
  }

  function deviceDot(device: AdbTarget): string {
    return device.state === "online"
      ? "bg-emerald-500"
      : device.state === "unauthorized"
        ? "bg-amber-500"
        : "bg-muted-foreground/50";
  }

  /** `Android 15 (API 35)` build label (mini's header line tail). */
  function buildLabel(device: AdbTarget): string {
    return device.android_version.length > 0
      ? `${device.android_version} (API ${device.api_level})`
      : `API ${device.api_level}`;
  }

  async function scan(): Promise<void> {
    await Promise.all([adbStore.refresh(), adbStore.refreshHistory()]);
  }

  function expandToActions(): void {
    open = false;
    const tab = tabStore.active;
    emitUiEvent("focus-panel", { panel: "actions", repoId: tab?.id ?? null });
  }

  async function onDeploy(serial: string): Promise<void> {
    if (await adbStore.deploy(serial)) open = false;
  }

  async function onLogcat(serial: string): Promise<void> {
    await adbStore.logcatToggle(serial);
    // Starting streams into the run view in the editor — close the
    // popover so the user lands on it (mini's workspace logcat pane).
    if (adbStore.isLogcatRunning(serial)) open = false;
  }

  function submitConnect(event: SubmitEvent): void {
    event.preventDefault();
    const target = address.trim();
    if (target.length > 0) void adbStore.connect(target);
  }

  function onPair(): void {
    const target = address.trim();
    if (target.length > 0 && pairCode.trim().length === 6) {
      void adbStore.pair(target, pairCode.trim());
    }
  }

  // -- popover open/close + polling lifecycle (HostStatusChip idiom) ----------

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
    adbStore.startPolling();
    void adbStore.refreshHistory();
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
      adbStore.stopPolling();
    };
  });

  const chipAria = $derived.by(() => {
    if (snapshot === null) return "Android devices — click to open the Android mini menu";
    if (!snapshot.available && !snapshot.daemon_running) {
      return "Android devices — adb not found — click to open the Android mini menu";
    }
    return `Android devices — adb :${port} ${daemonStatus} — ${counts.online} online · ${counts.unauthorized} unauthorized — click to open the Android mini menu`;
  });
</script>

<span class="sb-adb relative inline-flex flex-none items-center">
  <button
    class="sb-adb-chip inline-flex h-full flex-none items-center gap-ui-2 rounded-full px-ui-2 tabular-nums text-muted-foreground transition-colors duration-[120ms] hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
    type="button"
    aria-label={chipAria}
    aria-haspopup="dialog"
    aria-expanded={open}
    data-adb-online={counts.online}
    onclick={toggle}
  >
    <span class="inline-flex flex-none items-center" aria-hidden="true">
      <Icon icon={iconDevices} size={12} />
    </span>
    <span class="sb-adb-label flex-none wm-narrow:hidden">Android</span>
    {#if snapshot !== null && counts.total > 0}
      <span class="sb-adb-count flex-none">{counts.online}/{counts.total}</span>
    {/if}
  </button>

  {#if open}
    <div
      bind:this={popEl}
      class="sb-adb-popover fixed z-60 flex max-h-[min(85vh,46rem)] w-96 max-w-[calc(100vw-1rem)] flex-col gap-2 overflow-y-auto rounded-lg border border-border bg-popover p-3 text-ui-base text-popover-foreground shadow-md"
      role="dialog"
      aria-label="Android devices"
      use:floating={{ anchor: anchorEl ?? undefined, above: true, alignEnd: true, gap: 6 }}
    >
      <!-- Target Host (Q47): this device's adb or a paired Host's. -->
      <label class="flex items-center gap-2 text-ui-micro text-muted-foreground">
        Target
        <select
          class="min-w-0 flex-1 rounded-md border border-border bg-background px-2 py-1 text-ui-base text-foreground"
          value={adbStore.targetHostId ?? ""}
          aria-label="ADB target Host"
          onchange={onTargetChange}
        >
          <option value="">This device</option>
          {#each targetHosts as h (h.host_id)}
            <option value={h.host_id}>{h.display_name || h.host_id}</option>
          {/each}
        </select>
      </label>
      <!-- Header: daemon health (click = history overlay) + scan/expand/close. -->
      <div class="flex items-center gap-2">
        <span
          class="size-1.5 flex-none rounded-full {snapshot?.daemon_running
            ? 'bg-emerald-500'
            : 'bg-destructive'}"
          aria-hidden="true"
        ></span>
        <button
          type="button"
          class="min-w-0 flex-1 cursor-pointer truncate text-left font-mono text-ui-meta text-muted-foreground hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          aria-expanded={historyOpen}
          title="Toggle daemon command history"
          onclick={() => (historyOpen = !historyOpen)}
        >
          adb :{port} · {daemonStatus}
        </button>
        <button
          class="inline-flex size-6 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary disabled:opacity-50"
          type="button"
          aria-label="Scan devices"
          disabled={busy("scan")}
          onclick={() => void scan()}
        >
          <Icon icon={iconRefresh} size={12} />
        </button>
        <ThemeToggle />
        <button
          class="cursor-pointer rounded-sm border border-border px-1.5 py-px text-ui-meta hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          type="button"
          aria-label="Open Actions panel"
          title="Open the Actions panel (deploy scripts and run output)"
          onclick={expandToActions}
        >
          Actions
        </button>
        <button
          class="inline-flex size-5 cursor-pointer items-center justify-center rounded-sm p-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          type="button"
          aria-label="Close Android menu"
          onclick={() => {
            open = false;
            anchorEl?.focus();
          }}
        >
          <Icon icon={iconClose} size={12} />
        </button>
      </div>

      {#if snapshot !== null && !snapshot.available}
        <p
          class="m-0 flex items-start gap-1.5 rounded-md border border-amber-500/40 bg-amber-500/10 px-2 py-1.5 text-ui-micro leading-[1.4] text-muted-foreground"
          role="status"
        >
          <span class="mt-px inline-flex flex-none text-amber-600 dark:text-amber-400" aria-hidden="true">
            <Icon icon={iconAlert} size={12} />
          </span>
          <span>
            <code class="font-mono">adb</code> not found (PATH or an SDK
            platform-tools install). Wire status still works; Start/Pair need the binary.
          </span>
        </p>
      {/if}

      {#if lastFailed && lastHistory !== null}
        <p
          class="m-0 flex items-start gap-1.5 rounded-md border border-destructive/30 bg-destructive/10 px-2 py-1.5 font-mono text-ui-micro leading-[1.4] text-destructive"
          role="alert"
        >
          <span class="min-w-0 flex-1">$ {lastHistory.label} · failed</span>
        </p>
      {/if}

      {#if adbStore.error !== null}
        <p class="m-0 text-ui-micro text-destructive" role="alert">
          {adbStore.error}
          <button
            type="button"
            class="cursor-pointer underline decoration-dotted underline-offset-2 hover:opacity-80"
            onclick={() => void adbStore.refresh()}
          >
            Retry
          </button>
        </p>
      {/if}

      <!-- ADB daemon card (mini's lifecycle card). -->
      <section
        class="flex flex-col gap-1.5 rounded-lg border border-border bg-card px-2.5 py-2"
        aria-label="ADB daemon"
      >
        <div class="flex items-baseline justify-between gap-2">
          <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
            ADB daemon
          </span>
          <span class="truncate font-mono text-ui-micro text-muted-foreground">
            {snapshot?.endpoint ?? `127.0.0.1:${port}`}
          </span>
        </div>
        <p
          class="m-0 font-mono text-ui-meta {snapshot?.daemon_running
            ? 'text-primary-ink'
            : 'text-amber-600 dark:text-amber-400'}"
          role="status"
        >
          {snapshot?.daemon_running
            ? `Running · ${adbLatencyLabel(snapshot.latency_ms)} · poll 2000 ms`
            : `Stopped — Start ADB to launch the server on :${port}`}
        </p>
        <div class="flex flex-wrap items-center gap-1.5">
          {#if snapshot?.daemon_running}
            <Button
              size="xs"
              variant="outline"
              disabled={busy("daemon-restart") || !snapshot.available}
              onclick={() => void adbStore.daemonRestart()}
            >
              Restart ADB
            </Button>
            <Button
              size="xs"
              variant="outline"
              class="text-destructive hover:text-destructive"
              disabled={busy("daemon-kill")}
              onclick={() => void adbStore.daemonKill()}
            >
              Kill
            </Button>
          {:else}
            <Button
              size="xs"
              disabled={busy("daemon-start") || snapshot?.available === false}
              title={snapshot?.available === false ? "adb binary not found" : "adb start-server"}
              onclick={() => void adbStore.daemonStart()}
            >
              Start ADB
            </Button>
          {/if}
        </div>
      </section>

      <!-- Devices (tap to select; Prompt RSA inline for unauthorized). -->
      <section class="flex flex-col gap-1" aria-label="Devices">
        <div class="flex items-baseline justify-between gap-2">
          <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
            Devices
          </span>
          <span class="font-mono text-ui-micro text-muted-foreground">
            {counts.online} online · {counts.unauthorized} unauth
          </span>
        </div>
        {#if snapshot === null}
          <p class="m-0 text-ui-meta text-muted-foreground">Loading…</p>
        {:else if snapshot.devices.length === 0}
          <div class="flex flex-col gap-1.5">
            <p class="m-0 text-ui-meta text-muted-foreground">
              {snapshot.daemon_running
                ? "No targets attached — connect USB/Wi-Fi or use Connect below."
                : "No targets attached — start the daemon first."}
            </p>
            {#if !snapshot.daemon_running}
              <div>
                <Button
                  size="xs"
                  disabled={busy("daemon-start") || !snapshot.available}
                  onclick={() => void adbStore.daemonStart()}
                >
                  Start ADB
                </Button>
              </div>
            {/if}
          </div>
        {:else}
          {#each snapshot.devices as device (device.serial)}
            {@const selectedRow = device.serial === active?.serial}
            <div
              class="flex w-full cursor-pointer items-center gap-2 rounded-md border px-2 py-1.5 {selectedRow
                ? 'border-primary bg-card'
                : 'border-border hover:bg-accent'}"
              role="button"
              tabindex="0"
              aria-pressed={selectedRow}
              aria-label={`Select ${device.model} (${device.serial})`}
              onclick={() => adbStore.select(device.serial)}
              onkeydown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  adbStore.select(device.serial);
                }
              }}
            >
              <span class="size-1.5 flex-none rounded-full {deviceDot(device)}" aria-hidden="true"></span>
              <span class="flex min-w-0 flex-1 flex-col">
                <span class="truncate text-ui-meta font-medium">{device.model}</span>
                <span class="truncate font-mono text-ui-micro text-muted-foreground">
                  {device.serial} · {device.transport_label} · API {device.api_level}
                </span>
              </span>
              {#if device.state === "unauthorized"}
                <Button
                  size="xs"
                  variant="outline"
                  class="flex-none text-amber-600 dark:text-amber-400"
                  disabled={busy(`rsa:${device.serial}`)}
                  onclick={(e) => {
                    e.stopPropagation();
                    void adbStore.promptRsa(device.serial);
                  }}
                >
                  Prompt RSA
                </Button>
              {/if}
            </div>
          {/each}
        {/if}
      </section>

      <!-- Quick actions for the active target (mini's state-gated row). -->
      <section class="flex flex-col gap-1.5" aria-label="Quick actions">
        <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
          Quick actions
        </span>
        {#if active === null}
          <p class="m-0 text-ui-meta text-muted-foreground">
            No device selected — pick one above.
          </p>
        {:else}
          {@const serial = active.serial}
          <p class="m-0 truncate font-mono text-ui-meta text-primary-ink" title={serial}>
            {active.model} · {serial} · {buildLabel(active)}
          </p>
          {#if active.state === "unauthorized"}
            <p class="m-0 text-ui-meta text-muted-foreground">
              Unauthorized — tap Prompt RSA on the phone, then Allow on the dialog.
            </p>
            <div>
              <Button
                size="xs"
                variant="outline"
                class="text-amber-600 dark:text-amber-400"
                disabled={busy(`rsa:${serial}`)}
                onclick={() => void adbStore.promptRsa(serial)}
              >
                Prompt RSA
              </Button>
            </div>
          {:else if active.state === "offline"}
            <p class="m-0 text-ui-meta text-muted-foreground">This target is offline.</p>
          {:else}
            <div class="flex flex-wrap items-center gap-1.5">
              <Button
                size="xs"
                disabled={busy(`scrcpy:${serial}`)}
                title="Launch screen mirroring"
                onclick={() => void adbStore.scrcpyToggle(serial)}
              >
                {adbStore.scrcpyRunning(serial) ? "Stop scrcpy" : "scrcpy"}
              </Button>
              <Button
                size="xs"
                variant="outline"
                disabled={busy(`logcat:${serial}`)}
                title="Stream logcat through the action runner"
                onclick={() => void onLogcat(serial)}
              >
                {adbStore.isLogcatRunning(serial) ? "Stop logcat" : "Logcat"}
              </Button>
              <Button
                size="xs"
                variant="outline"
                disabled={deployTarget === null}
                title={deployTarget === null
                  ? "Open a local Android repository to install & launch"
                  : "Build, install and launch the detected Android project"}
                onclick={() => void onDeploy(serial)}
              >
                Install &amp; launch
              </Button>
              {#if active.transport === "usb"}
                <Button
                  size="xs"
                  variant="outline"
                  disabled={busy(`tcpip:${serial}`)}
                  title="Switch USB to TCP/IP (5555)"
                  onclick={() => void adbStore.tcpip(serial)}
                >
                  TCP/IP
                </Button>
              {/if}
              {#if active.transport !== "emulator"}
                <Button
                  size="xs"
                  variant="ghost"
                  class="text-destructive hover:text-destructive"
                  disabled={busy(`reboot:${serial}`)}
                  onclick={() => void adbStore.reboot(serial)}
                >
                  Reboot
                </Button>
              {/if}
            </div>
          {/if}
        {/if}
      </section>

      <!-- Wireless connect + pair (mini's two fields). -->
      <section class="flex flex-col gap-1.5" aria-label="Connect TCP/IP">
        <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
          Connect TCP/IP
        </span>
        <form class="flex items-center gap-1.5" onsubmit={submitConnect}>
          <label class="sr-only" for="adb-address">Device address (host:port)</label>
          <Input
            id="adb-address"
            class="min-w-0 flex-1 font-mono"
            placeholder="192.168.1.42:5555"
            spellcheck="false"
            bind:value={address}
          />
          <Button size="xs" type="submit" disabled={busy("connect") || address.trim().length === 0}>
            Connect
          </Button>
        </form>
        <div class="flex items-center gap-1.5">
          <label class="sr-only" for="adb-pair-code">Pairing code (6 digits)</label>
          <Input
            id="adb-pair-code"
            class="w-28 flex-none text-center font-mono"
            placeholder="6-digit code"
            inputmode="numeric"
            spellcheck="false"
            bind:value={pairCode}
          />
          <Button
            size="xs"
            variant="outline"
            disabled={busy("pair") || address.trim().length === 0 || pairCode.trim().length !== 6}
            title="adb pair <host:port> <6-digit code>"
            onclick={onPair}
          >
            Pair
          </Button>
        </div>
      </section>

      <!-- Daemon-output overlay (history; header/footer click toggles). -->
      {#if historyOpen}
        <section
          class="flex flex-col gap-1 rounded-lg border border-border bg-card px-2.5 py-2"
          aria-label="Daemon output"
        >
          <span class="text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">
            Daemon output
          </span>
          {#if adbStore.history.length === 0}
            <p class="m-0 font-mono text-ui-meta text-muted-foreground">
              No commands yet — results appear here.
            </p>
          {:else}
            {#each [...adbStore.history].reverse() as entry, i (entry.label + entry.duration_ms + String(i))}
              <div class="flex flex-col gap-0.5 border-b border-border/60 pb-1 last:border-b-0 last:pb-0">
                <p
                  class="m-0 truncate font-mono text-ui-micro {entry.failed
                    ? 'text-destructive'
                    : 'text-muted-foreground'}"
                  title={entry.label}
                >
                  $ {entry.label} · {entry.duration_ms.toFixed(0)} ms{entry.failed
                    ? " · failed"
                    : ""}
                </p>
                {#if entry.response}
                  <p
                    class="m-0 max-h-24 overflow-y-auto font-mono text-ui-micro whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]"
                  >
                    {entry.response}
                  </p>
                {/if}
              </div>
            {/each}
          {/if}
        </section>
      {/if}

      <!-- Last-command footer (mini's history strip). -->
      <div class="border-t border-border pt-2">
        {#if lastHistory === null}
          <p class="m-0 truncate font-mono text-ui-micro text-muted-foreground">
            No commands yet — results appear here.
          </p>
        {:else}
          <button
            type="button"
            class="w-full cursor-pointer truncate text-left font-mono text-ui-micro focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary {lastHistory.failed
              ? 'text-destructive'
              : 'text-muted-foreground'}"
            title="Open daemon output"
            aria-expanded={historyOpen}
            onclick={() => (historyOpen = !historyOpen)}
          >
            $ {lastHistory.label} · {lastHistory.duration_ms.toFixed(0)} ms{lastHistory.failed
              ? " · failed"
              : ""}
          </button>
        {/if}
      </div>
    </div>
  {/if}
</span>
