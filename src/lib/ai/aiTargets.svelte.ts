/**
 * AI machines (Svelte 5 runes) — WHICH machine's opencode runs the
 * assistant, per repository.
 *
 * Every paired Host that runs mygitui's daemon can serve AI through its
 * own opencode (the `ai.http` tunnel, `hostTunnel.ts`), and so can this
 * device. A tab names the machine that serves its repository; "auto"
 * follows it (a Host tab → that Host's opencode, a local or legacy
 * SSH-device tab → this device), and the user can pin any machine per
 * repository or globally in AI settings. The choice persists under
 * `mygitui.ai.target` (versioned envelope, parse-and-drop) keyed by the
 * repository's grouping key, so it follows the repository when a tab is
 * switched to another machine.
 *
 * The store also knows, per machine, whether opencode is installed, what
 * grant this Client holds there and whether the Host is reachable — the
 * picker's rows and the "why not" copy when a target is unusable.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */

import { loadVersioned, writeEnvelope } from "$lib/state/persist";
import type { StorageLike } from "$lib/state/persist";
import { isTauri } from "$lib/entry/dragdrop";
import { groupingKeyOf } from "$lib/overview/repositoryGrouping";
import { opencodeDetect } from "$lib/ipc/client";
import {
  hostLocalStatus,
  hostOp,
  hostsList,
  servingHost,
  type PairedHost,
} from "$lib/ipc/hosts";
import { tabStore } from "$lib/stores/tabs.svelte";
import type { Tab } from "$lib/stores/tabs.svelte";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import type { OpenCodeOptions, OpencodeRoute } from "./opencode";
import { hostManagedServe, tunnelDispatcher } from "./hostTunnel";

/** localStorage key for the AI-machine choice envelope. */
export const AI_TARGET_KEY = "mygitui.ai.target";

/** Display name of this device among the AI machines. */
export const LOCAL_MACHINE_LABEL = "This device";

/** Capability a Host must advertise to serve the `ai.http` stream. */
export const AI_TUNNEL_CAPABILITY = "streams.aihttp.v1";

/**
 * A machine that can run opencode: `"local"` (this device) or
 * `"host:<hostId>"` (a paired Host).
 */
export type AiMachineKey = "local" | `host:${string}`;

/** What persists: the default choice plus per-repository pins. */
export interface AiTargetData {
  /** `"auto"` (follow the repository's machine) or a machine key. */
  default: "auto" | AiMachineKey;
  /** Repository grouping key (or tab root) → pinned machine. */
  byRepo: Record<string, AiMachineKey>;
}

export function parseAiMachineKey(value: unknown): AiMachineKey | null {
  if (value === "local") return "local";
  if (typeof value === "string" && value.startsWith("host:") && value.length > 5) {
    return value as AiMachineKey;
  }
  return null;
}

/** Parse-and-drop loader: junk rows dropped, unknown machines dropped. */
export function parseAiTarget(data: unknown): AiTargetData | null {
  if (typeof data !== "object" || data === null) return null;
  const raw = data as { default?: unknown; byRepo?: unknown };
  const fallback: AiTargetData = { default: "auto", byRepo: {} };
  if (raw.default === undefined && raw.byRepo === undefined) return null;
  const byRepo: Record<string, AiMachineKey> = {};
  if (typeof raw.byRepo === "object" && raw.byRepo !== null) {
    for (const [repo, key] of Object.entries(raw.byRepo as Record<string, unknown>)) {
      const machine = parseAiMachineKey(key);
      if (repo.length > 0 && machine !== null) byRepo[repo] = machine;
    }
  }
  return {
    default: raw.default === "auto" ? "auto" : (parseAiMachineKey(raw.default) ?? "auto"),
    byRepo: Object.keys(byRepo).length > 0 ? byRepo : fallback.byRepo,
  };
}

/** How usable one machine is for AI right now. */
export type AiMachineProblem =
  /** Never probed / probe still running. */
  | "unknown"
  /** Host not paired any more (a stale pin). */
  | "missing"
  /** The Host did not answer. */
  | "offline"
  /** The Host predates the AI tunnel. */
  | "no-tunnel"
  /** opencode is not installed there. */
  | "no-opencode"
  /** This Client's grant there is not an unrestricted Full one (below
   * Full, or Full limited to some checkouts — the AI tunnel is Host-wide). */
  | "grant";

/** Per-machine facts, refreshed in the background. */
export interface AiMachine {
  key: AiMachineKey;
  /** `null` for this device, the Host id otherwise. */
  hostId: string | null;
  label: string;
  opencode: "unknown" | "installed" | "missing";
  version: string | null;
  /** This Client's grant there (`null` = this device / not probed). */
  grant: "full" | "developer" | "viewer" | "none" | null;
  /** The grant limits this Client to some checkouts (not the whole Host). */
  grantRestricted: boolean;
  /** `null` until probed; `false` when the Host did not answer. */
  reachable: boolean | null;
  /** Advertises {@link AI_TUNNEL_CAPABILITY} (`null` = not probed / this device). */
  tunnel: boolean | null;
  /** Why the machine cannot run AI (`null` = usable as far as known). */
  problem: AiMachineProblem | null;
}

/** Where AI runs for one repository. */
export interface AiTargetResolution {
  machine: AiMachineKey;
  label: string;
  /** The repository's machine was followed (`false` = pinned). */
  automatic: boolean;
  /** Absolute path of this repository's checkout on the AI machine. */
  directory: string | null;
  /** `null` when usable, else why not. */
  problem: AiMachineProblem | null;
  /** Other machines that hold a checkout of this repository. */
  alternatives: AiMachineKey[];
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`timed out after ${ms}ms`)), ms);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        clearTimeout(timer);
        reject(err);
      },
    );
  });
}

/** Machine a tab's repository is served from. */
export function machineKeyForTab(tab: Pick<Tab, "hostId" | "deviceId"> | null): AiMachineKey {
  if (tab?.hostId) return `host:${tab.hostId}`;
  // Legacy SSH devices run no daemon: their AI runs on this device.
  return "local";
}

export function hostIdOfMachine(key: AiMachineKey): string | null {
  return key.startsWith("host:") ? key.slice("host:".length) : null;
}

/**
 * Whether a grant lets the AI tunnel run: the daemon's own rule for
 * `ai.http` — an unrestricted Full grant (a repository-restricted Full
 * one is refused the same way a Developer one is).
 */
export function grantRunsAi(grant: AiMachine["grant"], restricted: boolean): boolean {
  return grant === "full" && !restricted;
}

function problemOf(
  status: Omit<AiMachine, "key" | "label" | "problem">,
): AiMachineProblem | null {
  if (status.reachable === false) return "offline";
  if (status.reachable === null || status.opencode === "unknown") return "unknown";
  if (status.tunnel === false) return "no-tunnel";
  if (status.opencode === "missing") return "no-opencode";
  // This device needs no grant. A Host's is only known once `pair.status`
  // answered: until then the machine is not known to be usable.
  if (status.hostId === null) return null;
  if (status.grant === null) return "unknown";
  return grantRunsAi(status.grant, status.grantRestricted) ? null : "grant";
}

/** Human copy for why a machine cannot run AI. */
export function describeAiProblem(problem: AiMachineProblem, label: string): string {
  switch (problem) {
    case "missing":
      return `${label} is no longer paired`;
    case "offline":
      return `${label} is not reachable`;
    case "no-tunnel":
      return `${label} runs an older mygitui that cannot serve AI`;
    case "no-opencode":
      return `opencode is not installed on ${label}`;
    case "grant":
      return `this client's access on ${label} is less than full, or limited to some repositories`;
    default:
      return `checking ${label}…`;
  }
}

const REFRESH_TTL_MS = 30_000;
const PROBE_TIMEOUT_MS = 6_000;

/**
 * The AI-machine store — construct for tests; the app uses the
 * module-level {@link aiTargets} singleton.
 */
export class AiTargetsStore {
  /** Known machines by key (this device under `"local"`). */
  machines: Record<string, AiMachine> = $state({});
  /** ms epoch of the last finished {@link refresh} (0 = never). */
  refreshedAt = $state(0);
  /** This device's daemon Host id (`null` outside Tauri / until known). */
  localHostId = $state<string | null>(null);

  #data = $state<AiTargetData>({ default: "auto", byRepo: {} });
  readonly #storage: StorageLike | null;
  #refreshing: Promise<void> | null = null;
  /** Injectable probes (tests). */
  readonly #deps: AiTargetsDeps | null;

  constructor(storage: StorageLike | null = defaultStorage(), deps: AiTargetsDeps | null = null) {
    this.#storage = storage;
    this.#deps = deps;
    const loaded = loadVersioned<AiTargetData>({
      storage,
      key: AI_TARGET_KEY,
      parse: parseAiTarget,
    });
    if (loaded !== null) this.#data = loaded;
  }

  /** The persisted choice (`"auto"` = follow the repository's machine). */
  get defaultTarget(): "auto" | AiMachineKey {
    return this.#data.default;
  }

  /** True while the default choice follows each repository's machine. */
  get isAuto(): boolean {
    return (this.#data.default as string) === "auto";
  }

  /** The pin for one repository (`null` = the default applies). */
  targetFor(repoKey: string | null | undefined): AiMachineKey | null {
    if (!repoKey) return null;
    return this.#data.byRepo[repoKey] ?? null;
  }

  /** Every per-repository pin: repository key → machine. */
  get repoTargets(): Readonly<Record<string, AiMachineKey>> {
    return this.#data.byRepo;
  }

  #persist(data: AiTargetData): void {
    this.#data = data;
    writeEnvelope(this.#storage, AI_TARGET_KEY, data);
  }

  /** Sets the default machine (`"auto"` follows each repository's machine). */
  setDefault(machine: "auto" | AiMachineKey): void {
    this.#persist({ ...this.#data, default: machine });
  }

  /**
   * Pins (`machine`) or un-pins (`null`) the machine for one repository,
   * keyed by its grouping key (falls back to the tab root).
   */
  setForRepo(
    repoKey: string | null | undefined,
    rootFallback: string | null | undefined,
    machine: AiMachineKey | null,
  ): void {
    const key = repoKey || rootFallback;
    if (!key) return;
    const byRepo = { ...this.#data.byRepo };
    if (machine === null) delete byRepo[key];
    else byRepo[key] = machine;
    this.#persist({ ...this.#data, byRepo });
  }

  /** Un-pins one repository by its key (settings' per-repository list). */
  clearForRepo(repoKey: string): void {
    this.setForRepo(repoKey, null, null);
  }

  /** Clears every choice (settings reset helper). */
  clearAll(): void {
    this.#persist({ default: "auto", byRepo: {} });
  }

  machine(key: AiMachineKey): AiMachine | undefined {
    return this.machines[key];
  }

  /** Known machines, this device first, then paired Hosts by label. */
  list(): AiMachine[] {
    return Object.values(this.machines).sort((a, b) => {
      if (a.key === "local") return -1;
      if (b.key === "local") return 1;
      return a.label.localeCompare(b.label);
    });
  }

  /**
   * Re-probes every machine (paired Hosts: reachability, grant, opencode;
   * this device: opencode). Coalesced; throttled to {@link REFRESH_TTL_MS}
   * unless `force`. Resolves whether or not anything answered.
   */
  refresh(force = false): Promise<void> {
    if (this.#refreshing) return this.#refreshing;
    if (
      !force &&
      this.refreshedAt > 0 &&
      Date.now() - this.refreshedAt < REFRESH_TTL_MS &&
      Object.keys(this.machines).length > 0
    ) {
      return Promise.resolve();
    }
    this.#refreshing = (async () => {
      try {
        await this.#refreshNow();
        this.refreshedAt = Date.now();
      } finally {
        this.#refreshing = null;
      }
    })();
    return this.#refreshing;
  }

  async #refreshNow(): Promise<void> {
    const deps = this.#deps;
    const serving = deps ? null : servingHost();
    let hosts: PairedHost[] = [];
    if (deps) {
      hosts = await deps.listHosts();
      this.localHostId = await deps.localHostId();
    } else if (serving) {
      // Browser Client: the serving Host is the only reachable machine.
      hosts = [
        {
          host_id: serving.hostId,
          display_name: serving.displayName,
          fingerprint: "",
          endpoints: [],
          host_pubkey_b64: "",
          paired_at: "",
        },
      ];
    } else if (isTauri()) {
      try {
        const [list, local] = await Promise.all([
          hostsList(),
          hostLocalStatus().catch(() => null),
        ]);
        hosts = list.hosts;
        this.localHostId = local?.host_id ?? null;
      } catch {
        hosts = [];
      }
    }

    // The Local Host's entry IS this device: present it as `"local"` so a
    // repository never offers two rows for one machine.
    const localHostId = this.localHostId;
    const remote = hosts.filter((host) => host.host_id !== localHostId);
    const next: Record<string, AiMachine> = {};
    const jobs: Promise<void>[] = [];

    // Browser Clients cannot spawn opencode: there the serving Host is the
    // only machine (no `"local"` row).
    const browserOnly = serving !== null;

    if (!browserOnly) {
      next.local = {
        key: "local",
        hostId: null,
        label: LOCAL_MACHINE_LABEL,
        opencode: "unknown",
        version: null,
        grant: null,
        grantRestricted: false,
        reachable: isTauri() || deps !== null ? null : false,
        tunnel: null,
        problem: "unknown",
      };
      if (next.local.reachable !== false) {
        jobs.push(
          (async () => {
            const detection = deps
              ? await deps.detectLocal()
              : await opencodeDetect().catch(() => null);
            next.local = {
              ...next.local!,
              opencode: detection?.installed ? "installed" : "missing",
              version: detection?.version ?? null,
              reachable: true,
            };
            next.local!.problem = problemOf(next.local!);
          })(),
        );
      } else {
        next.local.problem = problemOf(next.local);
      }
    }

    for (const host of remote) {
      const key = `host:${host.host_id}` as AiMachineKey;
      const previous = this.machines[key];
      next[key] = {
        key,
        hostId: host.host_id,
        label: host.display_name || host.host_id,
        opencode: previous?.opencode ?? "unknown",
        version: previous?.version ?? null,
        grant: previous?.grant ?? null,
        grantRestricted: previous?.grantRestricted ?? false,
        reachable: null,
        tunnel: previous?.tunnel ?? null,
        problem: "unknown",
      };
      jobs.push(
        (async () => {
          // A probe that throws (transport gone mid-probe) is an offline
          // Host, never a machine stuck on "unknown".
          const probed = await (deps
            ? deps.probeHost(host)
            : this.#probeHost(host)
          ).catch((): Partial<AiMachine> => ({ reachable: false }));
          next[key] = { ...next[key]!, ...probed };
          next[key]!.problem = problemOf(next[key]!);
        })(),
      );
    }

    this.machines = next;
    await Promise.allSettled(jobs);
    this.machines = { ...next };
  }

  /** One Host: reachability + capabilities, this Client's grant, opencode. */
  async #probeHost(host: PairedHost): Promise<Partial<AiMachine>> {
    const run = <T,>(op: string): Promise<T> =>
      withTimeout(hostOp<T>(host.host_id, op, {}), PROBE_TIMEOUT_MS);
    try {
      const [info, pairStatus, detection] = await Promise.allSettled([
        run<{ capabilities?: string[] }>("host.info"),
        run<{ grant?: { level?: string; repo_paths?: string[] } | null }>("pair.status"),
        run<{ installed?: boolean; version?: string | null }>("opencode_detect"),
      ]);
      const capabilities = info.status === "fulfilled" ? (info.value.capabilities ?? []) : null;
      const grant = pairStatus.status === "fulfilled" ? pairStatus.value.grant : null;
      return {
        reachable: capabilities !== null,
        tunnel: capabilities?.includes(AI_TUNNEL_CAPABILITY) ?? null,
        grant:
          pairStatus.status === "fulfilled" ? ((grant?.level as AiMachine["grant"]) ?? "none") : null,
        grantRestricted: (grant?.repo_paths?.length ?? 0) > 0,
        opencode:
          detection.status === "fulfilled"
            ? detection.value.installed
              ? "installed"
              : "missing"
            : "unknown",
        version: detection.status === "fulfilled" ? (detection.value.version ?? null) : null,
      };
    } catch {
      return { reachable: false };
    }
  }

  /**
   * Where AI runs for `sessionKey`'s repository (the active tab when
   * unset): the pinned machine, else the repository's own machine. Reads
   * live tab + machine state, so components can derive from it.
   */
  resolve(sessionKey?: string): AiTargetResolution {
    const tab = sessionKey
      ? (tabStore.tabs.find((entry) => entry.id === sessionKey) ?? tabStore.active)
      : tabStore.active;
    const repoKey = tab?.repositoryKey || tab?.root || null;
    const pinned = this.#data.byRepo[repoKey ?? ""] ?? null;
    const configured = this.#data.default;
    const automatic = pinned === null && (configured as string) === "auto";
    const machine: AiMachineKey = automatic
      ? this.#autoMachine(tab)
      : (pinned ?? (configured as AiMachineKey));
    const status = this.machines[machine];
    const label = status?.label ?? this.#labelFor(machine);
    // Without facts only this device can be assumed; a Host that is not
    // (or no longer) paired is "missing".
    const problem =
      status === undefined ? (machine === "local" ? null : "missing") : status.problem;
    return {
      machine,
      label,
      automatic,
      directory: this.directoryFor(tab, machine),
      problem,
      alternatives: this.alternativesFor(tab, machine),
    };
  }

  /** The tab for one AI session key (the active tab when unset). */
  tabFor(sessionKey?: string): Tab | null {
    return sessionKey
      ? (tabStore.tabs.find((entry) => entry.id === sessionKey) ?? tabStore.active)
      : tabStore.active;
  }

  /**
   * `"auto"`: the repository's machine; without a tab (AI settings, the
   * health chip on the Overview) this device when it can run AI, else the
   * first Host that can. Browser Clients run everything on the serving
   * Host.
   */
  #autoMachine(tab: Tab | null): AiMachineKey {
    const serving = this.#servingHostId();
    if (serving !== null) return `host:${serving}`;
    if (tab) return machineKeyForTab(tab);
    const local = this.machines.local;
    if (local && local.problem === null) return "local";
    const usable = this.list().find(
      (entry) => entry.key !== "local" && entry.problem === null,
    );
    return usable?.key ?? "local";
  }

  #servingHostId(): string | null {
    if (this.#deps) return this.#deps.servingHostId();
    return servingHost()?.hostId ?? null;
  }

  #labelFor(machine: AiMachineKey): string {
    const hostId = hostIdOfMachine(machine);
    if (hostId === null) return LOCAL_MACHINE_LABEL;
    return hostCheckouts.labelFor(hostId);
  }

  /** Display name of `key` (probed label, else the Host's known name). */
  labelFor(key: AiMachineKey): string {
    return this.machines[key]?.label ?? this.#labelFor(key);
  }

  /**
   * Whether a machine label is worth showing next to a run: always for
   * another machine, and for this device once more than one machine is
   * known (a single-machine setup would only state the obvious).
   */
  isNotable(label: string | null | undefined): boolean {
    if (!label) return false;
    return label !== LOCAL_MACHINE_LABEL || Object.keys(this.machines).length > 1;
  }

  /**
   * This repository's checkout on `machine`: the tab's own path when the
   * tab is served from there, else a known checkout with the same
   * repository identity (Host checkout cache / an open local tab).
   */
  directoryFor(tab: Tab | null, machine: AiMachineKey): string | null {
    if (!tab) return null;
    // A browser Client's tabs live on the serving Host whatever they say.
    const serving = this.#servingHostId();
    const tabMachine =
      serving !== null && machineKeyForTab(tab) === "local"
        ? (`host:${serving}` as AiMachineKey)
        : machineKeyForTab(tab);
    if (tabMachine === machine) return tab.checkoutPath || tab.root;
    if (machine === "local") {
      const localTab = tabStore.tabs.find(
        (entry) =>
          machineKeyForTab(entry) === "local" &&
          entry.repositoryKey != null &&
          entry.repositoryKey === tab.repositoryKey,
      );
      if (localTab) return localTab.checkoutPath || localTab.root;
      return this.#cachedDirectory(this.localHostId, tab);
    }
    return this.#cachedDirectory(hostIdOfMachine(machine), tab);
  }

  #cachedDirectory(hostId: string | null, tab: Tab): string | null {
    if (hostId === null || !tab.repositoryKey) return null;
    const checkouts = hostCheckouts.entry(hostId)?.checkouts ?? [];
    const match = checkouts.find(
      (checkout) => groupingKeyOf(checkout.identity ?? null) === tab.repositoryKey,
    );
    return match?.path ?? null;
  }

  /** Machines (other than `machine`) holding a checkout of this tab's repository. */
  alternativesFor(tab: Tab | null, machine: AiMachineKey): AiMachineKey[] {
    if (!tab?.repositoryKey) return [];
    const out: AiMachineKey[] = [];
    for (const entry of this.list()) {
      if (entry.key === machine) continue;
      if (this.directoryFor(tab, entry.key) !== null) out.push(entry.key);
    }
    return out;
  }

  /**
   * Provider wiring for the machine that serves `sessionKey`'s AI:
   * `null` for this device (the base OpenCode options apply), else a
   * Host route over the AI tunnel. Refreshes machine facts in the
   * background when they have gone stale.
   */
  route(sessionKey: string | undefined, base: OpenCodeOptions): OpencodeRoute | null {
    if (this.refreshedAt === 0 || Date.now() - this.refreshedAt > REFRESH_TTL_MS) {
      void this.refresh();
    }
    const target = this.resolve(sessionKey);
    return this.#route(target.machine, this.tabFor(sessionKey), base);
  }

  /**
   * The provider wiring for one named machine whatever the current choice
   * (a session its server owns is removed there). `null` for this device.
   */
  routeOfMachine(machine: AiMachineKey, base: OpenCodeOptions): OpencodeRoute | null {
    return this.#route(machine, this.tabFor(undefined), base);
  }

  #route(
    machine: AiMachineKey,
    tab: Tab | null,
    base: OpenCodeOptions,
  ): OpencodeRoute | null {
    const hostId = hostIdOfMachine(machine);
    if (hostId === null) return null;
    const label = this.labelFor(machine);
    return {
      key: machine,
      label,
      options: {
        // A Host's opencode is only ever the daemon-managed server, reached
        // through the tunnel; attach-mode URLs and passwords are this
        // device's and do not apply. The master switch still does.
        resolve: () => (base.resolve?.() === "disabled" ? "disabled" : "managed"),
        managed: () => hostManagedServe(hostId, label),
        directory: (key) => this.resolve(key).directory ?? undefined,
        password: () => Promise.resolve(null),
        defaultModel: base.defaultModel,
        agenticBudget: base.agenticBudget,
        approvalTimeoutSeconds: base.approvalTimeoutSeconds,
        fetchImpl: tunnelDispatcher,
      },
      refuseAgentic: (key) => this.#refusal(machine, this.tabFor(key)),
    };
  }

  /**
   * Agentic refusal for `tab`'s repository on `machine`: an agentic
   * session without a workspace directory would run in the Host server's
   * neutral directory — refuse rather than edit the wrong tree.
   * Single-shot features carry their context in the prompt and need no
   * checkout.
   */
  #refusal(machine: AiMachineKey, tab: Tab | null): string | null {
    if (tab !== null && this.directoryFor(tab, machine) !== null) return null;
    return `${this.labelFor(machine)} has no checkout of this repository — open the repository there first, or pick another machine for AI`;
  }
}

/** Injectable probes (tests bypass the Tauri/WS transports). */
export interface AiTargetsDeps {
  listHosts(): Promise<PairedHost[]>;
  localHostId(): Promise<string | null>;
  detectLocal(): Promise<{ installed: boolean; version: string | null } | null>;
  probeHost(host: PairedHost): Promise<Partial<AiMachine>>;
  /** The Host serving a browser Client (`null` = not a browser Client). */
  servingHostId(): string | null;
}

/** The app-wide AI-machine store singleton. */
export const aiTargets = new AiTargetsStore();
