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

  async function toggleProxy(): Promise<void> {
    proxyOn = !proxyOn;
    try {
      if (proxyOn) {
        // Default is ON: enabling removes the opt-out flag.
        localStorage.removeItem("mygitui.localHostProxy");
        await hostEnsureLocal(true);
        toast("Repo commands route through the Local Host daemon (new tabs).");
      } else {
        localStorage.setItem("mygitui.localHostProxy", "0");
        toast("Repo commands use the in-process engine (daemon routing off).");
      }
    } catch (err) {
      proxyOn = !proxyOn;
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

<section class="hosts-panel" aria-label="Paired hosts">
  <div class="hosts-head">
    <h3>Hosts</h3>
    <span class="hosts-sub">Paired machines run the mygitui Host daemon; Sessions live on the Host and survive disconnects.</span>
  </div>

  {#if loadError}
    <p class="hosts-error">Couldn't load hosts: {loadError}</p>
    <Button size="sm" onclick={() => void refresh()}>Retry</Button>
  {/if}

  <div class="local-host">
    <div>
      <strong>Local Host</strong>
      {#if localFp}
        <span class="fp">{localFp}</span>
        <span class="meta">{localHostId} · autostart: {autostartLabel}</span>
      {:else}
        <span class="meta">daemon not initialised yet</span>
      {/if}
    </div>
    <div class="local-host-actions">
      <Button size="sm" disabled={busy} onclick={() => void ensureLocal()}>Start / register daemon</Button>
      <Button size="sm" variant={proxyOn ? "default" : "outline"} disabled={busy} onclick={() => void toggleProxy()}>
        {proxyOn ? "Daemon routing: ON" : "Route repos via Local Host"}
      </Button>
      <Button
        size="sm"
        variant={hostCheckouts.groupingEnabled ? "default" : "outline"}
        disabled={busy}
        onclick={() => hostCheckouts.setGroupingEnabled(!hostCheckouts.groupingEnabled)}
      >
        {hostCheckouts.groupingEnabled ? "Group repos across hosts: ON" : "Group repos across hosts: OFF"}
      </Button>
    </div>
  </div>

  {#if hosts.length === 0 && !loadError}
    <p class="meta">No paired hosts yet. Pair over the LAN below, or upgrade a legacy SSH Device.</p>
  {/if}

  {#each hosts as host (host.host_id)}
    {@const data = sessionsByHost[host.host_id]}
    <article class="host-card">
      <header>
        <strong>{host.display_name || host.host_id}</strong>
        <span class="fp">{host.fingerprint}</span>
        <span class="meta">
          {host.endpoints.map((e) => e.transport).join(" · ") || "no endpoints"}
        </span>
        <Button size="sm" variant="ghost" disabled={busy} onclick={() => void refreshSessions(host.host_id)}>
          Sessions
        </Button>
      </header>
      {#if data}
        {#if data.checkouts.length > 0}
          <p class="meta">
            Checkouts:
            {#each data.checkouts as checkout (checkout.checkout_id)}
              <button
                type="button"
                class="checkout-link"
                disabled={busy}
                title={checkout.path}
                onclick={() => void openCheckout(host.host_id, checkout.path)}
              >
                {checkout.display_name}
              </button>{checkout === data.checkouts[data.checkouts.length - 1] ? "" : ", "}
            {/each}
          </p>
        {/if}
        {#each data.sessions as session (session.session_id)}
          <div class="session-row">
            <span>
              Session {session.session_id.slice(0, 18)}…
              · {session.closed ? "closed" : "live"}
              · terminals {session.terminals}
              · seq {session.last_seq}
              {#each session.presence as p}
                <span class="presence">{p.client_name} ({p.role})</span>
              {/each}
            </span>
            {#if !session.closed}
              <Button size="sm" variant="ghost" disabled={busy} onclick={() => void closeSession(host.host_id, session.session_id)}>
                Close
              </Button>
            {/if}
          </div>
        {:else}
          <p class="meta">No sessions yet.</p>
        {/each}
      {/if}
      <div class="open-row">
        <Input
          placeholder="Repository path on this Host, e.g. /home/you/repo"
          bind:value={openPathByHost[host.host_id]}
          onkeydown={(e: KeyboardEvent) => e.key === "Enter" && void openSession(host.host_id)}
        />
        <Button size="sm" disabled={busy} onclick={() => void openSession(host.host_id)}>Open session</Button>
      </div>
    </article>
  {/each}

  <div class="pair-box">
    <h4>Pair a Host (direct TCP)</h4>
    <p class="meta">
      The Host must run <code>mygitui host daemon</code>. Compare the fingerprint below with the one
      printed by <code>mygitui host admin fingerprint</code> on the Host before entering the code.
    </p>
    <div class="pair-row">
      <Input placeholder="Host address (IP or name)" bind:value={pairAddress} />
      <Input placeholder="9410" bind:value={pairPort} />
      <Button size="sm" disabled={busy || !pairAddress.trim()} onclick={() => void startPairing()}>
        Begin pairing
      </Button>
    </div>
    {#if pairStep === "await-code"}
      <p class="meta">
        Host fingerprint: <span class="fp">{pairFingerprint}</span>
        · Read the 6-digit code on the Host (<code>mygitui host admin pair-code</code>).
      </p>
      <div class="pair-row">
        <Input placeholder="6-digit code" bind:value={pairCode} />
        <Button size="sm" disabled={busy || pairCode.trim().length !== 6} onclick={() => void confirmPairing()}>
          Confirm pairing
        </Button>
      </div>
    {/if}
    {#if pairStep === "done"}
      <p class="meta">Paired — this Client is now a Driver on the Host.</p>
    {/if}
  </div>

  <p class="meta">
    Legacy SSH Devices below remain available as “SSH fallback (legacy)”; use
    <strong>Upgrade to Host…</strong> on a device to migrate it to a paired Host daemon.
  </p>
</section>

<style>
  .hosts-panel { display: flex; flex-direction: column; gap: 0.75rem; padding: 0.5rem 0; }
  .hosts-head { display: flex; flex-direction: column; gap: 0.125rem; }
  .hosts-sub, .meta { font-size: 0.8125rem; opacity: 0.75; }
  .hosts-error { color: var(--destructive, #e5484d); font-size: 0.8125rem; }
  .fp { font-family: ui-monospace, monospace; font-size: 0.8125rem; margin-left: 0.5rem; }
  .local-host, .host-card, .pair-box { border: 1px solid var(--border, #333); border-radius: 0.5rem; padding: 0.75rem; display: flex; flex-direction: column; gap: 0.5rem; }
  .local-host { flex-direction: row; justify-content: space-between; align-items: center; }
  .local-host-actions { display: flex; gap: 0.5rem; }
  .host-card header { display: flex; gap: 0.5rem; align-items: baseline; flex-wrap: wrap; }
  .session-row, .open-row, .pair-row { display: flex; gap: 0.5rem; align-items: center; }
  .presence { margin-left: 0.25rem; padding: 0.0625rem 0.375rem; border: 1px solid var(--border, #333); border-radius: 999px; font-size: 0.75rem; }
  .checkout-link { color: inherit; text-decoration: underline; text-underline-offset: 2px; cursor: pointer; background: none; border: none; padding: 0; font: inherit; }
  .checkout-link:hover { opacity: 1; }
</style>
