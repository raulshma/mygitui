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
    hostMintQrChallenge,
    hostPairBeginTcp,
    hostPairConfirmTcp,
    hostRemoteAccessSetAdbEnabled,
    hostRemoteAccessSetEnabled,
    hostRemoteAccessStatus,
    hostRevokeAllClients,
    hostRevokeClient,
    hostClipboardReadText,
    hostClipboardWriteText,
    hostSessions,
    hostSetClientGrant,
    hostForgetBrowser,
    hostsForget,
    hostsList,
    parseQrPairingPayload,
    qrPairingPayload,
    sameFingerprint,
    type HostSessionsResult,
    type PairedHost,
    type RemoteAccessClient,
    type RemoteAccessGrant,
    type RemoteAccessStatus,
  } from "$lib/ipc/hosts";
  import { describeError } from "$lib/errors";
  import {
    createOfflineCacheFromPrefs,
    OFFLINE_CACHE_PREF_KEY,
    offlineCachePrefEnabled,
  } from "$lib/offline/cache";
  import {
    getBackgroundMode,
    isTauriAndroid,
    setBackgroundMode,
    type BackgroundMode,
  } from "$lib/android/background";
  import {
    getFollowEnabled,
    getFollowWsClient,
    setFollowEnabled,
  } from "$lib/presence/follow";
  import { canScanQr, scanPairingQr } from "$lib/android/qrscan";
  import { canPickFiles, pickFiles } from "$lib/android/files";
  import { updateWidgetState } from "$lib/android/widgets";
  import { getAppLockEnabled, setAppLockEnabled } from "$lib/android/lock";
  import { ensureLanAccess } from "$lib/android/lan";
  import { copyText, readClipboardText } from "$lib/clipboard";
  import { isTauri } from "$lib/entry/dragdrop";
  import { toast } from "$lib/toast";
  import { openHostTab } from "$lib/stores/tabs.svelte";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import NearbyHosts from "$lib/components/hosts/NearbyHosts.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";

  const iconHost = $derived(appIcon("devices")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconAdd = $derived(appIcon("add")!);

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

  // Remote Access (Milestone 2) state.
  let raStatus = $state<RemoteAccessStatus | null>(null);
  let raPort = $state("9410");
  let qrPayloadOut = $state("");
  let qrPayloadIn = $state("");

  async function refreshRemoteAccess(): Promise<void> {
    try {
      const status = await hostRemoteAccessStatus();
      raStatus = status;
      raPort = String(status.configuredPort);
    } catch {
      // Daemon not up yet; the card shows its empty state.
      raStatus = null;
    }
  }

  async function setRemoteAccessEnabled(enabled: boolean): Promise<void> {
    busy = true;
    try {
      const port = Number(raPort) || undefined;
      raStatus = await hostRemoteAccessSetEnabled(enabled, port);
      toast(
        enabled
          ? "Remote Access on — LAN listeners bind when the daemon restarts."
          : "Remote Access off after the daemon restarts.",
      );
    } catch (err) {
      toast(describeError(err), { kind: "error" });
      await refreshRemoteAccess();
    } finally {
      busy = false;
    }
  }

  /** Remote ADB opt-in toggle (Q47): owner-side security setting. */
  async function setRemoteAdb(enabled: boolean): Promise<void> {
    busy = true;
    try {
      raStatus = await hostRemoteAccessSetAdbEnabled(enabled);
      toast(
        enabled
          ? "Remote ADB on — Full-access paired Clients can drive this Host's adb."
          : "Remote ADB off — host.adb* ops refuse.",
      );
    } catch (err) {
      toast(describeError(err), { kind: "error" });
      await refreshRemoteAccess();
    } finally {
      busy = false;
    }
  }

  async function setClientGrant(client: RemoteAccessClient, level: string): Promise<void> {
    if (!localHostId) return;
    busy = true;
    try {
      await hostSetClientGrant(localHostId, client.clientId, level as RemoteAccessGrant["level"]);
      toast(`Grant for ${client.name} set to ${level}.`);
      await refreshRemoteAccess();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function revokeRemoteClient(client: RemoteAccessClient): Promise<void> {
    if (!localHostId) return;
    busy = true;
    try {
      await hostRevokeClient(localHostId, client.clientId);
      toast(`Revoked ${client.name}; its live connection drops on next use.`);
      await refreshRemoteAccess();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function revokeAllRemoteClients(): Promise<void> {
    if (!localHostId) return;
    busy = true;
    try {
      await hostRevokeAllClients(localHostId);
      toast("All remote pairings revoked; local desktop access preserved.");
      await refreshRemoteAccess();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function generatePairingQr(): Promise<void> {
    if (!localHostId) return;
    busy = true;
    try {
      const { challenge, tlsPin } = await hostMintQrChallenge(localHostId);
      const advertised = raStatus?.addresses[0] ?? "";
      let hostname = "mygitui-host.local";
      try {
        hostname = new URL(advertised).hostname || hostname;
      } catch {}
      const port = raStatus?.configuredPort ?? 9410;
      qrPayloadOut = challenge
        ? qrPairingPayload(hostname, port, raStatus?.fingerprint ?? localFp, challenge, tlsPin)
        : "";
      if (!challenge) toast("Host minted no challenge; try again.", { kind: "error" });
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  /**
   * Why a pairing dial failed, with the network causes spelled out: a
   * Host that does not answer on its TCP port is almost always a
   * firewall or a different network, not a pairing problem.
   */
  function dialError(err: unknown): string {
    const message = describeError(err);
    return /timed? ?out|unreachable|refused|no route/i.test(message)
      ? `${message} — check that the Host lets TCP ${pairPort.trim() || "9410"} in (firewall) and that both devices are on the same network.`
      : message;
  }

  async function pairWithQrPayload(): Promise<void> {
    const parsed = parseQrPairingPayload(qrPayloadIn);
    if (!parsed) {
      toast("That doesn't look like a mygitui pairing QR payload.", { kind: "error" });
      return;
    }
    busy = true;
    try {
      pairAddress = parsed.address;
      pairPort = String(parsed.port);
      // Android 17: dialing a LAN address needs the local-network
      // permission first; the scan itself does not.
      if (!(await ensureLanAccess())) {
        toast(
          "Local-network access is off for this app — allow it to reach Hosts on this network.",
          { kind: "error" },
        );
        return;
      }
      // The QR is the out-of-band identity check: the Host side refuses
      // to send the challenge to a machine presenting another
      // fingerprint (and pins the dial when the QR carries a pin).
      const started = await hostPairBeginTcp(parsed.address, parsed.port, parsed.challenge, {
        fingerprint: parsed.fingerprint,
        tlsPin: parsed.tlsPin,
      });
      pairFingerprint = started.fingerprint;
      pairTlsPin = started.tls_pin;
      if (!sameFingerprint(started.fingerprint, parsed.fingerprint)) {
        toast("Fingerprint mismatch — refusing to confirm this QR payload.", { kind: "error" });
        return;
      }
      await hostPairConfirmTcp({
        address: parsed.address,
        port: parsed.port,
        code: parsed.challenge,
        // The fingerprint exactly as the Host presented it (the confirm
        // compares strings; the check above already matched it to the QR).
        expectedFingerprint: started.fingerprint,
        tlsPin: pairTlsPin ?? undefined,
      });
      pairStep = "done";
      toast("Paired via QR as Viewer — the Host owner can raise the grant in Remote Access.");
      await refresh();
    } catch (err) {
      toast(dialError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  /**
   * Forgets a paired Host on this Client (M6, Q63): drops the local
   * record + live connection, then crypto-shreds the offline cache
   * (whole-cache: cached walks are keyed by Host-local repo ids this
   * Client cannot scope per-Host). The Host-side pairing record is
   * untouched — the owner revokes it Host-side.
   */
  async function forgetHost(host: PairedHost): Promise<void> {
    if (busy) return;
    busy = true;
    try {
      const { removed } = await hostsForget(host.host_id);
      await createOfflineCacheFromPrefs().clearAll().catch(() => {});
      const name = host.display_name || "Host";
      toast(
        removed
          ? `Forgot ${name} on this device (offline cache cleared). The Host-side pairing survives until revoked there.`
          : `${name} was not paired on this device.`,
      );
      await refresh();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  /**
   * Browser-client forget (M6, Q63): deletes this browser's pairing
   * identity + shreds the offline cache, then reloads into the pair
   * prompt. Only offered where a WsClient exists (browser bundle).
   */
  async function forgetBrowserHost(): Promise<void> {
    if (busy) return;
    busy = true;
    try {
      await hostForgetBrowser();
      toast("Forgot this Host on this browser — reloading to pair again.");
      globalThis.location.reload();
    } catch (err) {
      busy = false;
      toast(describeError(err), { kind: "error" });
    }
  }

  async function refresh(): Promise<void> {
    loadError = "";
    try {
      const [list, local] = await Promise.all([hostsList(), hostLocalStatus()]);
      hosts = list.hosts;
      localFp = local.fingerprint;
      localHostId = local.host_id;
      autostartLabel = local.autostart;
      // Publish a widget snapshot (M5, Q44; no-op off Android). The
      // approval count has no frontend seam yet (-1 = unknown).
      void updateWidgetState({
        hostName: list.hosts[0]?.display_name ?? "",
        connected: local.fingerprint !== "",
        pendingApprovals: -1,
      });
      void refreshRemoteAccess();
      // ADR 0009: background enumeration feeds Overview grouping/cache.
      void hostCheckouts.refreshAll(list.hosts);
    } catch (err) {
      loadError = describeError(err);
    }
  }

  /** Pulls the Host's clipboard text into this device's (M7, explicit only). */
  async function pullHostClipboard(hostId: string): Promise<void> {
    try {
      const text = await hostClipboardReadText(hostId);
      if (text === "") {
        toast("Host clipboard is empty", { kind: "info" });
        return;
      }
      await copyText(text, "Host clipboard");
    } catch (err) {
      toast(`Host clipboard: ${describeError(err)}`, { kind: "error" });
    }
  }

  /** Sends this device's clipboard text to the Host (M7, explicit only). */
  async function pushHostClipboard(hostId: string): Promise<void> {
    const text = await readClipboardText();
    if (text === null) {
      toast("Couldn't read this device's clipboard", { kind: "error" });
      return;
    }
    if (text === "") {
      toast("This device's clipboard is empty", { kind: "info" });
      return;
    }
    try {
      await hostClipboardWriteText(hostId, text);
      toast("Sent clipboard to Host", { kind: "success" });
    } catch (err) {
      toast(`Send clipboard: ${describeError(err)}`, { kind: "error" });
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

  /**
   * Begins pairing with the typed address, or with a discovered Host
   * when called from the Nearby list (its address and port fill the
   * form, so the confirm step dials the same endpoint).
   */
  async function startPairing(address?: string, port?: number): Promise<void> {
    if (address) {
      pairAddress = address;
      pairPort = String(port || 9410);
    }
    pairStep = "idle";
    busy = true;
    try {
      // Android 17: dialing a LAN address needs the local-network
      // permission first (a no-op everywhere else).
      if (!(await ensureLanAccess())) {
        toast(
          "Local-network access is off for this app — allow it to reach Hosts on this network.",
          { kind: "error" },
        );
        return;
      }
      const started = await hostPairBeginTcp(pairAddress, Number(pairPort) || undefined);
      pairFingerprint = started.fingerprint;
      pairTlsPin = started.tls_pin;
      pairStep = "await-code";
      toast(`Host ${started.display_name} (${started.fingerprint.slice(0, 9)}…) — read the 6-digit code on the Host and enter it below.`);
    } catch (err) {
      toast(dialError(err), { kind: "error" });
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
      toast(dialError(err), { kind: "error" });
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

  // Encrypted offline cache (M6, Q18/Q63): opt-in, off by default. The
  // flag mirrors `offline/cache.ts`; payloads are AES-GCM encrypted in
  // IndexedDB and crypto-shredded on revoke or manual clear.
  let offlineCacheOn = $state(offlineCachePrefEnabled());

  function setOfflineCache(on: boolean): void {
    offlineCacheOn = on;
    try {
      if (on) localStorage.setItem(OFFLINE_CACHE_PREF_KEY, "1");
      else localStorage.removeItem(OFFLINE_CACHE_PREF_KEY);
    } catch {
      // Storage unavailable — the in-memory toggle still applies this visit.
    }
    toast(
      on
        ? "Offline cache enabled — viewed history is stored encrypted on this device."
        : "Offline cache disabled — cached data stays encrypted until cleared or revoked.",
    );
  }

  // Follow-device navigation (Milestone 6, Q22): mirror another
  // Client's focused repo in the same Session. Works on Tauri clients
  // (protocolRequest + event bridge) and the browser bundle (WsClient).
  const browserClient = getFollowWsClient() !== null;
  const followAvailable = isTauri() || browserClient;
  let followOn = $state(getFollowEnabled());

  function setFollow(on: boolean): void {
    followOn = on;
    setFollowEnabled(on);
    toast(
      on
        ? "Following — this Client mirrors the active repo of other Clients in the Session."
        : "Follow off — each Client navigates independently.",
    );
  }

  // Android background connection (Milestone 5, Q19): mode picker,
  // rendered only inside the Tauri Android app.
  const onAndroid = isTauriAndroid();
  // App lock (Milestone 5, Q64): biometric gate on return to foreground.
  let appLockOn = $state(getAppLockEnabled());

  function setAppLock(on: boolean): void {
    appLockOn = on;
    setAppLockEnabled(on);
    toast(
      on
        ? "App lock on — you'll authenticate when returning to the app."
        : "App lock off.",
    );
  }
  // QR camera pairing (Milestone 5, Q9): Android-only scan action; the
  // decoded payload returns via the deep-link router into the form
  // below.
  const qrScannable = canScanQr();
  // SAF file picker (Milestone 5/7, Q40): Android-only; picked files
  // arrive via the share-import deep link into the active repo.
  const filesPickable = canPickFiles();

  async function choosePickFiles(): Promise<void> {
    toast("Choose files — they'll be imported into the active repository.");
    await pickFiles();
  }

  async function scanQr(): Promise<void> {
    toast("Point the camera at the Host's pairing QR code.");
    await scanPairingQr();
  }
  let bgMode = $state<BackgroundMode>(getBackgroundMode());
  const bgModes: Array<{ value: BackgroundMode; label: string }> = [
    { value: "off", label: "Off" },
    { value: "active", label: "While active" },
    { value: "always", label: "Always" },
  ];

  async function chooseBackgroundMode(mode: BackgroundMode): Promise<void> {
    bgMode = mode;
    await setBackgroundMode(mode);
    toast(
      mode === "off"
        ? "Background connection off — reconnects when you reopen the app."
        : mode === "always"
          ? "Always connected in the background."
          : "Background connection follows active tasks.",
    );
  }

  async function clearOfflineCache(): Promise<void> {
    busy = true;
    try {
      await createOfflineCacheFromPrefs().clearAll();
      toast("Offline cache cleared (encryption keys destroyed).");
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }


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
    // Deep-linked QR payload (Android scan/cold start, M5): prefill
    // the pairing field; parse/validate runs on confirm as usual.
    // A payload stashed before this (lazy) panel mounted wins first.
    try {
      const pending = localStorage.getItem("mygitui.pending-pair-payload");
      if (pending) {
        qrPayloadIn = pending;
        localStorage.removeItem("mygitui.pending-pair-payload");
      }
    } catch {}
    const offPairPayload = onUiEvent("host-pair-payload", ({ url }) => {
      qrPayloadIn = url;
    });
    void refresh();
    return offPairPayload;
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

    <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
      <span class="flex min-w-0 flex-col">
        <span id="hosts-offline-cache-label" class="text-ui-base font-medium"
          >Encrypted offline cache</span
        >
        <span class="text-ui-micro text-muted-foreground"
          >Keeps viewed history on this device when the Host is unreachable. Encrypted at rest, off by default.</span
        >
      </span>
      <span class="flex flex-none items-center gap-2">
        <Button
          size="sm"
          variant="outline"
          disabled={busy}
          onclick={() => void clearOfflineCache()}
        >
          Clear cached data
        </Button>
        <Switch
          aria-labelledby="hosts-offline-cache-label"
          checked={offlineCacheOn}
          disabled={busy}
          onCheckedChange={(checked) => setOfflineCache(checked)}
        />
      </span>
    </div>

    {#if browserClient}
      <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-browser-pair-label" class="text-ui-base font-medium"
            >This browser's pairing</span
          >
          <span class="text-ui-micro text-muted-foreground"
            >Forget the serving Host on this browser and clear the offline cache. You'll pair again on next load; the Host-side record survives until revoked there.</span
          >
        </span>
        <Button
          size="sm"
          variant="outline"
          class="flex-none"
          disabled={busy}
          aria-labelledby="hosts-browser-pair-label"
          onclick={() => void forgetBrowserHost()}
        >
          Forget this Host
        </Button>
      </div>
    {/if}

    {#if followAvailable}
      <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-follow-label" class="text-ui-base font-medium"
            >Follow device navigation</span
          >
          <span class="text-ui-micro text-muted-foreground"
            >Mirror the active repository of other Clients in the same Session.</span
          >
        </span>
        <Switch
          class="flex-none"
          aria-labelledby="hosts-follow-label"
          checked={followOn}
          disabled={busy}
          onCheckedChange={(checked) => setFollow(checked)}
        />
      </div>
    {/if}

    {#if onAndroid}
      <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-bg-label" class="text-ui-base font-medium"
            >Background connection</span
          >
          <span class="text-ui-micro text-muted-foreground"
            >Keep the Host connection alive while the app is in the background. Android may ask for notification permission.</span
          >
        </span>
        <span
          class="flex flex-none items-center gap-1"
          role="group"
          aria-labelledby="hosts-bg-label"
        >
          {#each bgModes as m (m.value)}
            <Button
              size="sm"
              variant={bgMode === m.value ? "default" : "outline"}
              disabled={busy}
              aria-pressed={bgMode === m.value}
              onclick={() => void chooseBackgroundMode(m.value)}
            >
              {m.label}
            </Button>
          {/each}
        </span>
      </div>
    {/if}

    {#if onAndroid}
      <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-applock-label" class="text-ui-base font-medium"
            >App lock</span
          >
          <span class="text-ui-micro text-muted-foreground"
            >Require biometric or device-credential authentication when returning to the app.</span
          >
        </span>
        <Switch
          class="flex-none"
          aria-labelledby="hosts-applock-label"
          checked={appLockOn}
          disabled={busy}
          onCheckedChange={(checked) => setAppLock(checked)}
        />
      </div>
    {/if}

    {#if filesPickable}
      <div class="flex items-center justify-between gap-4 border-t border-border/60 pt-3">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-pick-label" class="text-ui-base font-medium"
            >Pick files to send</span
          >
          <span class="text-ui-micro text-muted-foreground"
            >Chosen files are imported into the active repository.</span
          >
        </span>
        <Button
          size="sm"
          variant="outline"
          class="flex-none"
          disabled={busy}
          aria-labelledby="hosts-pick-label"
          onclick={() => void choosePickFiles()}
        >
          Pick files
        </Button>
      </div>
    {/if}

    <div class="flex flex-col gap-2 border-t border-border/60 pt-3">
      <div class="flex items-center justify-between gap-4">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-ra-label" class="text-ui-base font-medium"
            >Remote Access (LAN)</span
          >
          <span class="text-ui-micro text-muted-foreground">
            {#if raStatus}
              {raStatus.enabled
                ? `Enabled — port ${raStatus.configuredPort}${
                    raStatus.effectivePort === 0 ? " (binds on daemon restart)" : ""
                  }`
                : "Off — phones and browsers cannot reach this Host over the LAN"}
              · daemon v{raStatus.daemonVersion}
            {:else}
              Daemon status unavailable — register/start the daemon above
            {/if}
          </span>
        </span>
        <Switch
          class="flex-none"
          aria-labelledby="hosts-ra-label"
          checked={raStatus?.enabled ?? false}
          disabled={busy || !raStatus}
          onCheckedChange={(checked) => void setRemoteAccessEnabled(checked)}
        />
      </div>
      <div class="flex items-center justify-between gap-4">
        <span class="flex min-w-0 flex-col">
          <span id="hosts-ra-adb-label" class="text-ui-base font-medium"
            >Remote ADB</span
          >
          <span class="text-ui-micro text-muted-foreground"
            >Let Full-access paired Clients (phone/browser) drive this Host's adb server and devices. Off by default.</span
          >
        </span>
        <Switch
          class="flex-none"
          aria-labelledby="hosts-ra-adb-label"
          checked={raStatus?.adbRemoteEnabled ?? false}
          disabled={busy || !raStatus}
          onCheckedChange={(checked) => void setRemoteAdb(checked)}
        />
      </div>

      {#if raStatus}
        <div class="flex flex-wrap items-center gap-2">
          <label class="sr-only" for="ra-port">Remote Access port</label>
          <Input id="ra-port" class="w-24 flex-none text-center" placeholder="9410" bind:value={raPort} />
          <Button
            size="sm"
            variant="outline"
            disabled={busy}
            onclick={() => void setRemoteAccessEnabled(raStatus?.enabled ?? false)}
          >
            Save port
          </Button>
          <Button size="sm" variant="outline" disabled={busy} onclick={() => void generatePairingQr()}>
            Generate pairing QR
          </Button>
          <Button
            size="sm"
            variant="ghost"
            class="text-destructive hover:text-destructive"
            disabled={busy}
            onclick={() => void revokeAllRemoteClients()}
          >
            Revoke all remote
          </Button>
        </div>
        {#if raStatus.addresses.length > 0}
          <p class="text-ui-micro text-muted-foreground">
            Reachable at
            <span class="font-mono text-foreground"
              >{raStatus.addresses.join(" · ")}</span
            >
          </p>
        {/if}
        {#if qrPayloadOut}
          <p class="text-ui-micro text-muted-foreground">
            Pairing QR payload (single-use, expires in 5 minutes; scan/paste on
            the new Client — it starts as Viewer):
          </p>
          <p
            class="rounded-lg border border-border bg-muted/40 px-3 py-2 font-mono text-ui-micro break-all select-all"
          >
            {qrPayloadOut}
          </p>
        {/if}
        {#if raStatus.clients.length > 0}
          <div class="flex flex-col gap-1.5">
            <span
              class="text-ui-micro font-semibold tracking-[0.06em] text-muted-foreground uppercase"
              >Paired Clients</span
            >
            {#each raStatus.clients as client (client.clientId)}
              <div class="flex flex-wrap items-center gap-2 rounded-lg bg-muted/40 px-2.5 py-1.5">
                <span class="min-w-0 flex-1 truncate text-ui-meta">
                  <strong class="font-medium">{client.name}</strong>
                  <span class="text-muted-foreground">
                    · {client.mode}
                    {#if client.suspended}
                      · <span class="text-destructive">suspended (legacy, no grant)</span>
                    {:else if client.grant}
                      · {client.grant.level}
                      {#if client.grant.repo_paths?.length}
                        · repo-restricted {/if}
                    {/if}
                  </span>
                </span>
                {#if client.mode !== "local"}
                  <select
                    class="flex-none rounded-md border border-border bg-background px-1.5 py-1 text-ui-meta"
                    value={client.grant?.level ?? ""}
                    disabled={busy}
                    aria-label={`Access grant for ${client.name}`}
                    onchange={(e) => void setClientGrant(client, e.currentTarget.value)}
                  >
                    <option value="" disabled>Grant…</option>
                    <option value="viewer">Viewer</option>
                    <option value="developer">Developer</option>
                    <option value="full">Full access</option>
                  </select>
                  <Button
                    size="sm"
                    variant="ghost"
                    class="text-destructive hover:text-destructive"
                    disabled={busy}
                    onclick={() => void revokeRemoteClient(client)}
                  >
                    Revoke
                  </Button>
                {/if}
              </div>
            {/each}
          </div>
        {/if}
      {/if}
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
          aria-label="Copy Host clipboard to this device"
          title="Copy the Host's clipboard text here (Full access)"
          onclick={() => void pullHostClipboard(host.host_id)}
        >
          Copy clipboard
        </Button>
        <Button
          size="sm"
          variant="ghost"
          class="flex-none"
          disabled={busy}
          aria-label="Send this device's clipboard to the Host"
          title="Send this device's clipboard text to the Host (Full access)"
          onclick={() => void pushHostClipboard(host.host_id)}
        >
          Send clipboard
        </Button>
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
        {#if host.host_id !== localHostId}
          <Button
            size="sm"
            variant="ghost"
            class="flex-none"
            disabled={busy}
            aria-label={`Forget ${hostName} on this device`}
            title="Forget this Host on this device and clear the offline cache (the Host-side pairing survives until revoked there)"
            onclick={() => void forgetHost(host)}
          >
            Forget
          </Button>
        {/if}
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
    <div class="flex flex-wrap items-center gap-2">
      <h4 class="text-ui-base font-semibold">Pair a Host</h4>
      {#if !isTauriAndroid()}
        <!-- Desktop only: the wizard installs this app's own binary. -->
        <Button
          size="sm"
          variant="outline"
          class="ml-auto"
          disabled={busy}
          onclick={() => emitUiEvent("open-host-setup", {})}
        >
          <Icon icon={iconAdd} size={14} />
          Set up a Host…
        </Button>
      {/if}
    </div>
    <p class="text-ui-meta text-muted-foreground">
      Hosts on this network are listed as they are found. Before entering a code, compare the fingerprint with the one
      <code class="font-mono text-ui-micro text-foreground">mygitui host admin fingerprint</code>
      prints on the Host.
    </p>
    <NearbyHosts paired={hosts} busy={busy} onPair={(host) => void startPairing(host.address, host.port)} />
    <div class="flex items-center gap-2">
      <label class="sr-only" for="pair-address">Host address (IP or name)</label>
      <Input
        id="pair-address"
        class="min-w-0 flex-1"
        placeholder="Or enter the Host address (IP or name)"
        bind:value={pairAddress}
      />
      <label class="sr-only" for="pair-port">Port</label>
      <Input id="pair-port" class="w-20 flex-none text-center" placeholder="9410" bind:value={pairPort} />
      <Button size="sm" class="flex-none" disabled={busy || !pairAddress.trim()} onclick={() => void startPairing()}>
        Begin pairing
      </Button>
    </div>
    <div class="flex items-center gap-2">
      {#if qrScannable}
        <Button size="sm" variant="outline" disabled={busy} onclick={() => void scanQr()}>
          Scan QR
        </Button>
      {/if}
      <label class="sr-only" for="pair-qr">Pairing QR payload</label>
      <Input
        id="pair-qr"
        class="min-w-0 flex-1 font-mono"
        placeholder="Paste a mygitui://pair?… pairing QR payload"
        bind:value={qrPayloadIn}
      />
      <Button size="sm" disabled={busy || !qrPayloadIn.trim()} onclick={() => void pairWithQrPayload()}>
        Pair via QR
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
        Paired — this Client starts as Viewer; the Host owner can raise its
        grant under Remote Access on the Host.
      </p>
    {/if}
  </div>

  <p class="text-ui-meta text-muted-foreground">
    Legacy SSH Devices below remain available as “SSH fallback (legacy)”; use
    <strong class="text-foreground">Upgrade to Host…</strong> on a device to migrate it to a paired Host daemon.
  </p>
</section>
