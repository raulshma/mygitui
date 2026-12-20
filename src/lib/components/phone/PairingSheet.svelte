<script lang="ts">
  /**
   * Pairing sheet (phone): pair with a Host over direct TCP. Three ways
   * in, one ceremony (`pairingFlow.ts`): type an address and read the
   * 6-digit code on the Host; pair with a Host the Nearby list found
   * (`preset` fills the address); or confirm a scanned QR payload — the
   * QR carries the challenge, so it pairs in one step after the user
   * confirms the address. The fingerprint is always the one the machine
   * presented; a QR that announced another one is refused.
   */
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import BottomSheet from "./BottomSheet.svelte";
  import {
    DEFAULT_HOST_PORT,
    PairingRefused,
    beginPairing,
    confirmPairing,
    dialError,
    normalizeAddress,
    pairWithQr,
    parsePort,
    type BegunPairing,
  } from "$lib/components/hosts/pairingFlow";
  import { ensureLanAccess } from "$lib/android/lan";
  import { hostPairBeginTcp, hostPairConfirmTcp, type QrPairingPayload } from "$lib/ipc/hosts";
  import { describeError } from "$lib/errors";

  let {
    open = $bindable(false),
    payload = null,
    preset = null,
    onPaired,
  }: {
    open?: boolean;
    /** A scanned `mygitui://pair?…` payload: the sheet asks to confirm it. */
    payload?: QrPairingPayload | null;
    /** An address to prefill (a Nearby Host the user chose to pair with). */
    preset?: { address: string; port: number } | null;
    onPaired?: () => void;
  } = $props();

  const iconHost = $derived(appIcon("devices")!);

  type Step = "address" | "code" | "qr" | "done";
  let step = $state<Step>("address");
  let address = $state("");
  let port = $state("");
  let code = $state("");
  let begun = $state<BegunPairing | null>(null);
  let busy = $state(false);
  let error = $state("");

  // Every opening starts over (a refused or abandoned pairing leaves
  // no half-state behind).
  $effect(() => {
    if (!open) return;
    step = payload ? "qr" : "address";
    address = preset?.address ?? "";
    port = preset ? String(preset.port) : "";
    code = "";
    begun = null;
    busy = false;
    error = "";
  });

  /** `AB12-CD34-…` — the grouped form the Host prints. */
  function grouped(fingerprint: string): string {
    const bare = fingerprint.replace(/-/g, "").toUpperCase();
    return bare.replace(/(.{4})(?=.)/g, "$1-");
  }

  async function start(): Promise<void> {
    const host = normalizeAddress(address);
    const parsedPort = parsePort(port);
    if (host === null) {
      error = "Enter the Host's address.";
      return;
    }
    if (typeof parsedPort === "number" && Number.isNaN(parsedPort)) {
      error = "The port must be a number from 1 to 65535.";
      return;
    }
    error = "";
    busy = true;
    try {
      begun = await beginPairing(
        {
          ensureLanAccess,
          begin: (at, atPort, qrChallenge, expected) =>
            hostPairBeginTcp(at, atPort, qrChallenge, expected),
          confirm: (args) => hostPairConfirmTcp(args),
        },
        host,
        parsedPort ?? undefined,
      );
      step = "code";
    } catch (err) {
      error = err instanceof PairingRefused ? err.message : dialError(err, parsedPort);
    } finally {
      busy = false;
    }
  }

  async function confirm(): Promise<void> {
    if (!begun || code.trim().length !== 6) return;
    error = "";
    busy = true;
    try {
      await confirmPairing(
        {
          ensureLanAccess,
          begin: (at, atPort, qrChallenge, expected) =>
            hostPairBeginTcp(at, atPort, qrChallenge, expected),
          confirm: (args) => hostPairConfirmTcp(args),
        },
        begun,
        code.trim(),
      );
      step = "done";
      onPaired?.();
      open = false;
    } catch (err) {
      error = dialError(err, begun.port);
    } finally {
      busy = false;
    }
  }

  /** QR path: one round trip with the challenge the QR carries. */
  async function pairFromQr(): Promise<void> {
    if (!payload) return;
    error = "";
    busy = true;
    try {
      await pairWithQr(
        {
          ensureLanAccess,
          begin: (at, atPort, qrChallenge, expected) =>
            hostPairBeginTcp(at, atPort, qrChallenge, expected),
          confirm: (args) => hostPairConfirmTcp(args),
        },
        payload,
      );
      step = "done";
      onPaired?.();
      open = false;
    } catch (err) {
      error =
        err instanceof PairingRefused
          ? err.message
          : /code|challenge|expired|pairing/i.test(describeError(err))
            ? describeError(err)
            : dialError(err, payload.port);
    } finally {
      busy = false;
    }
  }
</script>

<BottomSheet bind:open title={step === "code" ? "Enter the code" : "Pair with a Host"}>
  {#if step === "address"}
    <p class="m-0 px-1 pb-3 text-sm leading-relaxed text-muted-foreground">
      On the other machine, open Remote Access in myGit UI. Enter its address, then read the
      6-digit code it shows.
    </p>
    <form
      class="flex flex-col gap-3"
      onsubmit={(event) => {
        event.preventDefault();
        void start();
      }}
    >
      <label class="flex flex-col gap-1.5">
        <span class="text-sm font-medium text-foreground">Address</span>
        <Input
          bind:value={address}
          type="text"
          inputmode="url"
          autocomplete="off"
          autocapitalize="off"
          spellcheck="false"
          placeholder="192.168.1.20 or studio.local"
        />
      </label>
      <label class="flex flex-col gap-1.5">
        <span class="text-sm font-medium text-foreground">Port</span>
        <Input bind:value={port} type="number" inputmode="numeric" placeholder={String(DEFAULT_HOST_PORT)} />
      </label>
      {#if error !== ""}
        <p class="m-0 text-sm leading-relaxed text-destructive" role="alert">{error}</p>
      {/if}
      <Button type="submit" disabled={busy || address.trim() === ""} class="mt-1">
        {busy ? "Connecting…" : "Continue"}
      </Button>
    </form>
  {:else if step === "code" && begun}
    <p class="m-0 px-1 pb-1 text-sm leading-relaxed text-muted-foreground">
      Make sure this is the fingerprint {begun.displayName} shows, then enter its 6-digit code.
    </p>
    <p class="m-0 px-1 pb-4 font-mono text-sm tracking-wide text-foreground select-all">
      {grouped(begun.fingerprint)}
    </p>
    <form
      class="flex flex-col gap-3"
      onsubmit={(event) => {
        event.preventDefault();
        void confirm();
      }}
    >
      <Input
        bind:value={code}
        type="text"
        inputmode="numeric"
        autocomplete="one-time-code"
        maxlength={6}
        placeholder="6-digit code"
        aria-label="6-digit pairing code"
        class="text-center font-mono text-lg tracking-[0.4em]"
      />
      {#if error !== ""}
        <p class="m-0 text-sm leading-relaxed text-destructive" role="alert">{error}</p>
      {/if}
      <Button type="submit" disabled={busy || code.trim().length !== 6}>
        {busy ? "Pairing…" : "Pair"}
      </Button>
      <button
        class="cursor-pointer border-0 bg-transparent py-2 text-sm text-primary active:opacity-70"
        type="button"
        onclick={() => {
          step = "address";
          error = "";
          code = "";
        }}
      >
        Use another address
      </button>
    </form>
  {:else if step === "qr" && payload}
    <div class="flex items-start gap-4 px-1 py-2">
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={iconHost} size={22} />
      </span>
      <div class="flex min-w-0 flex-col gap-1">
        <p class="m-0 text-[1rem] leading-5 font-medium text-foreground break-all">
          {payload.address}:{payload.port}
        </p>
        <p class="m-0 font-mono text-xs tracking-wide text-muted-foreground select-all">
          {grouped(payload.fingerprint)}
        </p>
      </div>
    </div>
    <p class="m-0 px-1 pb-4 text-sm leading-relaxed text-muted-foreground">
      Pair with this Host? It must be showing the same fingerprint on its Remote Access card.
      QR pairing grants Viewer access — the Host owner can raise it there.
    </p>
    {#if error !== ""}
      <p class="m-0 px-1 pb-3 text-sm leading-relaxed text-destructive" role="alert">{error}</p>
    {/if}
    <div class="flex flex-col gap-2">
      <Button type="button" disabled={busy} onclick={() => void pairFromQr()}>
        {busy ? "Pairing…" : "Pair"}
      </Button>
      <button
        class="cursor-pointer border-0 bg-transparent py-2 text-sm text-primary active:opacity-70"
        type="button"
        onclick={() => {
          step = "address";
          error = "";
        }}
      >
        Enter an address instead
      </button>
    </div>
  {/if}
</BottomSheet>
