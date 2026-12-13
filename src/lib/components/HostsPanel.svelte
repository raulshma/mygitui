<script lang="ts">
  /**
   * HostsPanel — multi-machine paired Hosts (spec 01.4/03.9): Local Host
   * status + autostart, paired Host list with live Sessions/Checkouts,
   * direct-TCP pairing (fingerprint compare + 6-digit code), and the
   * per-Device "Upgrade to Host" migration affordance (spec 06.2).
   * Mounted in the Devices home view under the legacy device list.
   */
  import { onMount } from "svelte";
  import {
    hostCloseSession,
    hostEnsureLocal,
    hostLocalStatus,
    hostPairBeginTcp,
    hostPairConfirmTcp,
    hostSessions,
    hostsList,
    type HostSessionsResult,
    type PairedHost,
  } from "$lib/ipc/hosts";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";
  import { openHostTab } from "$lib/stores/tabs.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";

  const iconHost = $derived(appIcon("devices")!);
  const iconRefresh = $derived(appIcon("refresh")!);

  let hosts = $state<PairedHost[]>([]);
  let localFp = $state("");
  let localHostId = $state("");
  let autostartLabel = $state("");
  let loadError = $state("");
  let busy = $state(false);

  let sessionsByHost = $state<Record<string, HostSessionsResult>>({});

  // Pairing form state.
  let pairAddress = $state("");
  let pairPort = $state("9410");
  let pairFingerprint = $state("");
  let pairCode = $state("");
  let pairTlsPin = $state<string | null>(null);
  let pairStep = $state<"idle" | "await-code" | "done">("idle");

  // Open-session form state.
  let openPathByHost = $state<Record<string, string>>({});

  async function refresh(): Promise<void> {
    loadError = "";
    try {
      const [list, local] = await Promise.all([hostsList(), hostLocalStatus()]);
      hosts = list.hosts;
      localFp = local.fingerprint;
      localHostId = local.host_id;
      autostartLabel = local.autostart;
      // ADR 0009: background enumeration feeds Overview grouping/cache.
      void hostCheckouts.refreshAll(list.hosts);
    } catch (err) {
      loadError = describeError(err);
    }
  }

  async function refreshSessions(hostId: string): Promise<void> {
    try {
      sessionsByHost = { ...sessionsByHost, [hostId]: await hostSessions(hostId) };
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    }
  }

  async function ensureLocal(): Promise<void> {
    busy = true;
    try {
      const result = await hostEnsureLocal(true);
      toast(`Local Host daemon running (${result.host.fingerprint}).`);
      await refresh();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function startPairing(): Promise<void> {
    busy = true;
    try {
      const started = await hostPairBeginTcp(pairAddress, Number(pairPort) || undefined);
      pairFingerprint = started.fingerprint;
      pairTlsPin = started.tls_pin;
      pairStep = "await-code";
      toast(`Host ${started.display_name} (${started.fingerprint.slice(0, 9)}…) — read the 6-digit code on the Host and enter it below.`);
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
      toast("Paired. The Host record is pinned on this Client.");
      await refresh();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function openSession(hostId: string): Promise<void> {
    const path = openPathByHost[hostId]?.trim();
    if (!path) return;
    busy = true;
    try {
      // ADR 0009: a Host session opens as a real Repository tab
      // (one tab per Repository; failures land as retryable tabs).
      const tab = await openHostTab(hostId, path);
      if (tab.openError !== null) {
        toast(tab.openError, { kind: "error" });
      }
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
      if (tab.openError !== null) toast(tab.openError, { kind: "error" });
      await refreshSessions(hostId);
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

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

  let proxyOn = $state(false);

  async function setProxyRouting(on: boolean): Promise<void> {
    const previous = proxyOn;
    proxyOn = on;
    try {
      if (on) {
        // Default is ON: enabling removes the opt-out flag.
        localStorage.removeItem("mygitui.localHostProxy");
        await hostEnsureLocal(true);
        toast("Repo commands route through the Local Host daemon (new tabs).");
      } else {
        localStorage.setItem("mygitui.localHostProxy", "0");
        toast("Repo commands use the in-process engine (daemon routing off).");
      }
    } catch (err) {
      proxyOn = previous;
      toast(describeError(err), { kind: "error" });
    }
  }

  onMount(() => {
    try {
      proxyOn = localStorage.getItem("mygitui.localHostProxy") !== "0";
    } catch {}
    void refresh();
  });
</script>

<section class="flex flex-col gap-3 py-2" aria-label="Paired hosts">
  <div class="flex flex-col gap-0.5">
    <h3 class="text-ui-lg font-semibold">Hosts</h3>
    <span class="text-ui-meta text-muted-foreground"
      >Paired machines run the mygitui Host daemon. Sessions live on the Host and survive
      disconnects.</span
    >
  </div>

  {#if loadError}
    <div
      class="flex items-center gap-3 rounded-xl border border-destructive/40 bg-destructive/10 px-3 py-2"
      role="alert"
    >
      <p class="min-w-0 flex-1 text-ui-meta text-destructive">
        Couldn't load hosts: {loadError}
      </p>
      <Button size="sm" variant="outline" class="flex-none" onclick={() => void refresh()}
        >Retry</Button
      >
    </div>
  {/if}

  <div class="flex flex-col gap-3 rounded-xl border border-border bg-card/40 px-4 py-3">
    <div class="flex items-center gap-3">
      <span
        class="grid size-10 flex-none place-items-center rounded-[0.625rem] bg-primary/10 text-primary-ink"
        aria-hidden="true"
      >
        <Icon icon={iconHost} size={18} />
      </span>
      <div class="flex min-w-0 flex-1 flex-col">
        <span class="flex items-center gap-2">
          <strong class="truncate text-ui-base font-semibold">Local Host</strong>
          {#if localFp}
            <span
              class="inline-flex flex-none items-center gap-1.5 rounded-full border border-border px-2 py-px text-ui-micro font-medium text-muted-foreground"
            >
              <span class="size-1.5 rounded-full bg-emerald-500" aria-hidden="true"></span>
              Daemon registered
            </span>
          {/if}
        </span>
        {#if localFp}
          <span
            class="truncate font-mono text-ui-micro text-muted-foreground"
            title={`${localFp} · ${localHostId}`}
          >
            {localFp.slice(0, 24)}… · autostart {autostartLabel}
          </span>
        {:else}
          <span class="text-ui-micro text-muted-foreground">Daemon not initialised yet</span>
        {/if}
      </div>
      <Button size="sm" variant="outline" class="flex-none" disabled={busy} onclick={() => void ensureLocal()}>
        Register autostart &amp; start daemon
      </Button>
    </div>

    <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
      <span class="flex min-w-0 flex-col">
        <span id="hosts-proxy-label" class="text-ui-base font-medium"
          >Route repos via Local Host daemon</span
        >
        <span class="text-ui-micro text-muted-foreground"
          >Repo commands run in the daemon process, so Sessions survive disconnects.</span
        >
      </span>
      <Switch
        class="flex-none"
        aria-labelledby="hosts-proxy-label"
        checked={proxyOn}
        disabled={busy}
        onCheckedChange={(checked) => void setProxyRouting(checked)}
      />
    </div>

    <div class="flex items-center justify-between gap-4">
      <span class="flex min-w-0 flex-col">
        <span id="hosts-group-label" class="text-ui-base font-medium"
          >Group repositories across hosts</span
        >
        <span class="text-ui-micro text-muted-foreground"
          >One entry per repository, with checkouts from every Host.</span
        >
      </span>
      <Switch
        class="flex-none"
        aria-labelledby="hosts-group-label"
        checked={hostCheckouts.groupingEnabled}
        disabled={busy}
        onCheckedChange={(checked) => hostCheckouts.setGroupingEnabled(checked)}
      />
    </div>
  </div>

  {#if hosts.length === 0 && !loadError}
    <p class="text-ui-meta text-muted-foreground">
      No paired hosts yet. Pair over the LAN below, or upgrade a legacy SSH Device.
    </p>
  {/if}

  {#each hosts as host (host.host_id)}
    {@const data = sessionsByHost[host.host_id]}
    {@const hostName = host.display_name || "Unnamed host"}
    <article class="flex flex-col gap-2.5 rounded-xl border border-border bg-card/40 px-4 py-3">
      <header class="flex min-w-0 items-center gap-2">
        <strong class="min-w-0 truncate text-ui-base font-semibold" title={hostName}>{hostName}</strong>
        {#each host.endpoints ?? [] as endpoint (endpoint.transport + (endpoint.address ?? endpoint.ssh_host ?? ""))}
          <span
            class="flex-none rounded-full border border-border px-2 py-px text-ui-micro font-medium text-muted-foreground"
          >
            {endpoint.transport}
          </span>
        {/each}
        {#if host.fingerprint}
          <span
            class="min-w-0 flex-1 truncate font-mono text-ui-micro text-muted-foreground"
            title={host.fingerprint}
          >
            {host.fingerprint.slice(0, 20)}…
          </span>
        {:else}
          <span class="min-w-0 flex-1"></span>
        {/if}
        <Button
          size="sm"
          variant="ghost"
          class="flex-none"
          disabled={busy}
          aria-label="Refresh sessions"
          title="Refresh sessions"
          onclick={() => void refreshSessions(host.host_id)}
        >
          <Icon icon={iconRefresh} size={14} /> Sessions
        </Button>
      </header>
      {#if data}
        {#if data.checkouts.length > 0}
          <div class="flex flex-wrap items-center gap-1.5">
            <span class="text-ui-micro font-semibold tracking-[0.06em] text-muted-foreground uppercase"
              >Checkouts</span
            >
            {#each data.checkouts as checkout (checkout.checkout_id)}
              <button
                type="button"
                class="max-w-64 truncate rounded-full border border-border bg-background px-2 py-0.5 text-ui-meta hover:bg-accent disabled:opacity-50"
                disabled={busy}
                title={checkout.path}
                onclick={() => void openCheckout(host.host_id, checkout.path)}
              >
                {checkout.display_name}
              </button>
            {/each}
          </div>
        {/if}
        {#each data.sessions as session (session.session_id)}
          <div class="flex items-center gap-2 rounded-lg bg-muted/40 px-2.5 py-1.5">
            <span
              class="size-1.5 flex-none rounded-full {session.closed ? 'bg-muted-foreground' : 'bg-emerald-500'}"
              aria-hidden="true"
            ></span>
            <span class="font-mono text-ui-micro" title={session.session_id}>
              {session.session_id.slice(0, 12)}…
            </span>
            <span class="text-ui-micro text-muted-foreground">
              {session.closed ? "closed" : "live"} · {session.terminals} terminals · seq
              <span class="tabular-nums">{session.last_seq}</span>
            </span>
            {#each session.presence as p}
              <span
                class="flex-none rounded-full border border-border px-1.5 py-px text-ui-micro text-muted-foreground"
              >
                {p.client_name} ({p.role})
              </span>
            {/each}
            {#if !session.closed}
              <Button
                size="sm"
                variant="ghost"
                class="ml-auto flex-none text-destructive hover:text-destructive"
                disabled={busy}
                onclick={() => void closeSession(host.host_id, session.session_id)}
              >
                Close
              </Button>
            {/if}
          </div>
        {:else}
          <p class="text-ui-meta text-muted-foreground">No sessions yet.</p>
        {/each}
      {/if}
      <div class="flex items-center gap-2">
        <label class="sr-only" for={`host-open-path-${host.host_id}`}
          >Repository path on {hostName}</label
        >
        <Input
          id={`host-open-path-${host.host_id}`}
          class="min-w-0 flex-1"
          placeholder={`Repository path on ${hostName}, e.g. /home/you/repo`}
          bind:value={openPathByHost[host.host_id]}
          onkeydown={(e: KeyboardEvent) => e.key === "Enter" && void openSession(host.host_id)}
        />
        <Button size="sm" class="flex-none" disabled={busy} onclick={() => void openSession(host.host_id)}
          >Open session</Button
        >
      </div>
    </article>
  {/each}

  <div class="flex flex-col gap-2.5 rounded-xl border border-border bg-card/40 px-4 py-3">
    <h4 class="text-ui-base font-semibold">Pair a Host <span class="font-normal text-muted-foreground">(direct TCP)</span></h4>
    <p class="text-ui-meta text-muted-foreground">
      The Host must run <code class="font-mono text-ui-micro text-foreground">mygitui host daemon</code>.
      Compare the fingerprint below with the one printed by
      <code class="font-mono text-ui-micro text-foreground">mygitui host admin fingerprint</code>
      on the Host before entering its code.
    </p>
    <div class="flex items-center gap-2">
      <label class="sr-only" for="pair-address">Host address (IP or name)</label>
      <Input
        id="pair-address"
        class="min-w-0 flex-1"
        placeholder="Host address (IP or name)"
        bind:value={pairAddress}
      />
      <label class="sr-only" for="pair-port">Port</label>
      <Input id="pair-port" class="w-20 flex-none text-center" placeholder="9410" bind:value={pairPort} />
      <Button size="sm" class="flex-none" disabled={busy || !pairAddress.trim()} onclick={() => void startPairing()}>
        Begin pairing
      </Button>
    </div>
    {#if pairStep === "await-code"}
      <div class="flex flex-col gap-2">
        <p class="text-ui-meta text-muted-foreground">
          Read the 6-digit code on the Host
          (<code class="font-mono text-ui-micro text-foreground">mygitui host admin pair-code</code>)
          and confirm it matches this fingerprint:
        </p>
        <p
          class="rounded-lg border border-border bg-muted/40 px-3 py-2 font-mono text-ui-meta break-all select-all"
          title={pairFingerprint}
        >
          {pairFingerprint}
        </p>
        <div class="flex items-center gap-2">
          <label class="sr-only" for="pair-code">6-digit code</label>
          <Input
            id="pair-code"
            class="w-36 flex-none text-center tracking-[0.3em]"
            placeholder="6-digit code"
            inputmode="numeric"
            bind:value={pairCode}
          />
          <Button size="sm" disabled={busy || pairCode.trim().length !== 6} onclick={() => void confirmPairing()}>
            Confirm pairing
          </Button>
        </div>
      </div>
    {/if}
    {#if pairStep === "done"}
      <p class="text-ui-meta font-medium text-[color:var(--app-added)]">
        Paired — this Client is now a Driver on the Host.
      </p>
    {/if}
  </div>

  <p class="text-ui-meta text-muted-foreground">
    Legacy SSH Devices below remain available as “SSH fallback (legacy)”; use
    <strong class="text-foreground">Upgrade to Host…</strong> on a device to migrate it to a paired Host daemon.
  </p>
</section>
