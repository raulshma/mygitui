/**
 * AI machines (`aiTargets.svelte.ts`): the persisted choice, the per-machine
 * facts built from the probes, and where a repository's AI runs — "auto"
 * follows the repository's own machine, pins override per repository or
 * as the default, and a checkout is looked up across machines.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("$lib/ipc/client", () => ({
  secretsGet: vi.fn(async () => null),
  secretsSet: vi.fn(async () => undefined),
  secretsDelete: vi.fn(async () => undefined),
  SECRET_KEYS: {
    openrouterApiKey: "openrouter.api-key",
    opencodeServerPassword: "opencode.server-password",
  },
  repoDiff: vi.fn(),
  streamLog: vi.fn(),
  repoStatus: vi.fn(),
  opencodeDetect: vi.fn(async () => ({ installed: true, path: null, version: "1.0.0", major: 1 })),
}));

import { tabStore, resetTabStore } from "$lib/stores/tabs.svelte";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import {
  AI_TARGET_KEY,
  AiTargetsStore,
  describeAiProblem,
  hostIdOfMachine,
  machineKeyForTab,
  parseAiMachineKey,
  parseAiTarget,
} from "./aiTargets.svelte";
import type { AiMachine, AiTargetsDeps } from "./aiTargets.svelte";
import type { OpenCodeOptions } from "./opencode";
import type { PairedHost } from "$lib/ipc/hosts";
import type { Tab } from "$lib/stores/tabs.svelte";

const LOCAL_HOST_ID = "local-daemon";

function host(hostId: string, displayName = hostId): PairedHost {
  return {
    host_id: hostId,
    display_name: displayName,
    fingerprint: `fp-${hostId}`,
    endpoints: [],
    host_pubkey_b64: "",
    paired_at: "2026-01-01T00:00:00Z",
  };
}

function tab(patch: Partial<Tab> = {}): Tab {
  return {
    id: patch.id ?? "t1",
    name: patch.repositoryDisplayName ?? "jellyplay",
    root: "/srv/jellyplay",
    status: null,
    statusError: null,
    generation: 0,
    deviceId: null,
    openError: null,
    ...patch,
  } as Tab;
}

function storage(initial: Record<string, string> = {}) {
  const data = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => void data.set(key, value),
    removeItem: (key: string) => void data.delete(key),
    dump: () => Object.fromEntries(data),
  };
}

const READY: Partial<AiMachine> = {
  reachable: true,
  tunnel: true,
  grant: "full",
  opencode: "installed",
  version: "2.2.1",
};

/** A store whose probes answer from a table (`undefined` = offline). */
function makeStore(
  probes: Record<string, Partial<AiMachine>> = {},
  backing = storage(),
  hosts: PairedHost[] = [host(LOCAL_HOST_ID, "This MacBook"), host("ws", "Workstation"), host("bad")],
  local: { installed: boolean; version: string | null } = { installed: true, version: "1.9.0" },
) {
  const probeHost = vi.fn(async (paired: PairedHost): Promise<Partial<AiMachine>> => {
    const answer = probes[paired.host_id];
    if (answer === undefined) throw new Error("connection refused");
    return answer;
  });
  const deps: AiTargetsDeps = {
    listHosts: async () => hosts,
    localHostId: async () => LOCAL_HOST_ID,
    detectLocal: async () => local,
    probeHost,
    servingHostId: () => null,
  };
  return { store: new AiTargetsStore(backing, deps), backing, probeHost, deps };
}

const BASE: OpenCodeOptions = { resolve: () => "managed" };

beforeEach(() => {
  resetTabStore();
  tabStore.tabs = [];
  tabStore.activeId = null;
  hostCheckouts.entries = {};
  hostCheckouts.labels = {};
});

afterEach(() => {
  tabStore.tabs = [];
  tabStore.activeId = null;
  hostCheckouts.entries = {};
  hostCheckouts.labels = {};
});

describe("parseAiTarget", () => {
  it("accepts machine keys and drops junk", () => {
    expect(parseAiMachineKey("local")).toBe("local");
    expect(parseAiMachineKey("host:abc")).toBe("host:abc");
    expect(parseAiMachineKey("host:")).toBeNull();
    expect(parseAiMachineKey("auto")).toBeNull();
    expect(parseAiMachineKey(7)).toBeNull();
  });

  it("drops unknown machines, empty keys and non-objects", () => {
    expect(parseAiTarget(null)).toBeNull();
    expect(parseAiTarget("x")).toBeNull();
    expect(parseAiTarget({})).toBeNull();
    expect(
      parseAiTarget({
        default: "host:ws",
        byRepo: { "github.com/acme/jellyplay": "local", "": "local", broken: "nope", other: 3 },
      }),
    ).toEqual({
      default: "host:ws",
      byRepo: { "github.com/acme/jellyplay": "local" },
    });
    // An unreadable default falls back to "auto".
    expect(parseAiTarget({ default: "bogus", byRepo: { r: "host:x" } })).toEqual({
      default: "auto",
      byRepo: { r: "host:x" },
    });
  });
});

describe("AiTargetsStore persistence", () => {
  it("pins per repository and as the default, and reloads both", () => {
    const backing = storage();
    const { store } = makeStore({}, backing);
    expect(store.defaultTarget).toBe("auto");
    expect(store.isAuto).toBe(true);

    store.setForRepo("github.com/acme/jellyplay", "/srv/jellyplay", "host:ws");
    store.setDefault("host:ws");
    expect(store.targetFor("github.com/acme/jellyplay")).toBe("host:ws");
    expect(store.targetFor("other")).toBeNull();
    expect(JSON.parse(backing.getItem(AI_TARGET_KEY)!).data).toEqual({
      default: "host:ws",
      byRepo: { "github.com/acme/jellyplay": "host:ws" },
    });

    const reloaded = new AiTargetsStore(backing, null);
    expect(reloaded.defaultTarget).toBe("host:ws");
    expect(reloaded.repoTargets).toEqual({ "github.com/acme/jellyplay": "host:ws" });
    reloaded.clearForRepo("github.com/acme/jellyplay");
    expect(reloaded.repoTargets).toEqual({});
    expect(reloaded.defaultTarget).toBe("host:ws");
    reloaded.setDefault("auto");
    expect(new AiTargetsStore(backing, null).isAuto).toBe(true);
  });

  it("falls back to the tab root when a repository has no grouping key", () => {
    const { store } = makeStore();
    store.setForRepo(null, "/srv/bare", "local");
    expect(store.targetFor("/srv/bare")).toBe("local");
    // Nothing to key the choice by: no write.
    store.setForRepo(null, null, "local");
    expect(store.repoTargets).toEqual({ "/srv/bare": "local" });
  });
});

describe("AiTargetsStore.refresh", () => {
  it("builds the machines from the probes and never lists this device twice", async () => {
    const { store, probeHost } = makeStore({ ws: READY });
    await store.refresh(true);
    expect(probeHost).toHaveBeenCalledTimes(2); // "ws" and "bad" — not this device's daemon entry
    expect(store.localHostId).toBe(LOCAL_HOST_ID);
    expect(store.list().map((machine) => [machine.key, machine.problem])).toEqual([
      ["local", null],
      ["host:bad", "offline"],
      ["host:ws", null],
    ]);
    expect(store.machine("host:ws")).toMatchObject({
      label: "Workstation",
      opencode: "installed",
      version: "2.2.1",
      grant: "full",
      reachable: true,
      tunnel: true,
    });
    expect(store.machine("local")).toMatchObject({ label: "This device", version: "1.9.0" });
  });

  it("maps what makes a machine unusable", async () => {
    const { store } = makeStore(
      {
        old: { reachable: true, tunnel: false, opencode: "installed", grant: "full" },
        bare: { reachable: true, tunnel: true, opencode: "missing", grant: "full" },
        viewer: { reachable: true, tunnel: true, opencode: "installed", grant: "viewer" },
        // Full, but for some checkouts only: the AI tunnel is Host-wide.
        limited: { reachable: true, tunnel: true, opencode: "installed", grant: "full", grantRestricted: true },
        // Reachable, opencode there, but `pair.status` did not answer.
        ungranted: { reachable: true, tunnel: true, opencode: "installed", grant: null },
      },
      storage(),
      [
        host(LOCAL_HOST_ID),
        host("old"),
        host("bare"),
        host("viewer"),
        host("limited"),
        host("ungranted"),
      ],
    );
    await store.refresh(true);
    const problemOf = (key: string) => store.machine(key as never)?.problem;
    expect(problemOf("host:old")).toBe("no-tunnel");
    expect(problemOf("host:bare")).toBe("no-opencode");
    expect(problemOf("host:viewer")).toBe("grant");
    expect(problemOf("host:limited")).toBe("grant");
    expect(store.machine("host:limited")).toMatchObject({ grant: "full", grantRestricted: true });
    expect(problemOf("host:ungranted")).toBe("unknown");
    // This device needs no grant: `null` there says nothing against it.
    expect(problemOf("local")).toBeNull();
    expect(describeAiProblem("no-opencode", "Laptop")).toBe("opencode is not installed on Laptop");
    expect(describeAiProblem("no-tunnel", "Laptop")).toBe(
      "Laptop runs an older mygitui that cannot serve AI",
    );
    expect(describeAiProblem("grant", "Laptop")).toBe(
      "this client's access on Laptop is less than full, or limited to some repositories",
    );
  });

  it("reports this device without opencode", async () => {
    const { store } = makeStore({}, storage(), [host(LOCAL_HOST_ID)], {
      installed: false,
      version: null,
    });
    await store.refresh(true);
    expect(store.machine("local")).toMatchObject({ opencode: "missing", problem: "no-opencode" });
  });

  it("coalesces concurrent refreshes and throttles a fresh one", async () => {
    const { store, probeHost } = makeStore({ ws: READY });
    const [first, second] = [store.refresh(true), store.refresh(true)];
    await Promise.all([first, second]);
    expect(probeHost).toHaveBeenCalledTimes(2);
    await store.refresh();
    expect(probeHost).toHaveBeenCalledTimes(2);
    await store.refresh(true);
    expect(probeHost).toHaveBeenCalledTimes(4);
  });
});

describe("AiTargetsStore.resolve", () => {
  async function ready() {
    const made = makeStore({ ws: READY });
    await made.store.refresh(true);
    hostCheckouts.entries = {
      ws: {
        fetchedAt: 1,
        online: true,
        error: null,
        sessions: [],
        checkouts: [
          {
            checkout_id: "co-ws",
            path: "/home/dev/jellyplay",
            display_name: "jellyplay",
            last_opened: "2026-01-01T00:00:00Z",
            identity: { canonical_key: "github.com/acme/jellyplay", display_name: "acme/jellyplay" },
          },
        ],
      },
      [LOCAL_HOST_ID]: {
        fetchedAt: 1,
        online: true,
        error: null,
        sessions: [],
        checkouts: [
          {
            checkout_id: "co-local",
            path: "/home/me/src/jellyplay",
            display_name: "jellyplay",
            last_opened: "2026-01-01T00:00:00Z",
            identity: { canonical_key: "github.com/acme/jellyplay", display_name: "acme/jellyplay" },
          },
        ],
      },
    };
    return made.store;
  }

  it("auto follows the repository's own machine and names its checkout", async () => {
    const store = await ready();
    tabStore.tabs = [
      tab({ id: "remote", hostId: "ws", repositoryKey: "github.com/acme/jellyplay", checkoutPath: "/home/dev/jellyplay" }),
      tab({ id: "local", repositoryKey: "github.com/acme/other", checkoutPath: "/home/me/src/other" }),
      tab({ id: "legacy", deviceId: "ssh-1", repositoryKey: "github.com/acme/legacy" }),
    ];
    tabStore.activeId = "remote";
    expect(store.resolve("remote")).toEqual({
      machine: "host:ws",
      label: "Workstation",
      automatic: true,
      directory: "/home/dev/jellyplay",
      problem: null,
      alternatives: ["local"],
    });
    // The same repository opened here is served by this device's opencode …
    expect(store.resolve("local")).toMatchObject({ machine: "local", automatic: true });
    // … and so is a legacy SSH-device tab (those devices run no daemon).
    expect(machineKeyForTab(tabStore.tabs[2]!)).toBe("local");
    expect(store.resolve("legacy")).toMatchObject({ machine: "local", directory: "/srv/jellyplay" });
    expect(hostIdOfMachine("local")).toBeNull();
  });

  it("a pin wins over the repository's own machine and finds the checkout there", async () => {
    const store = await ready();
    tabStore.tabs = [
      tab({ id: "remote", hostId: "ws", repositoryKey: "github.com/acme/jellyplay", checkoutPath: "/home/dev/jellyplay" }),
    ];
    tabStore.activeId = "remote";
    // Run this Host-served repository's AI on this device.
    store.setForRepo("github.com/acme/jellyplay", null, "local");
    expect(store.resolve("remote")).toMatchObject({
      machine: "local",
      label: "This device",
      automatic: false,
      directory: "/home/me/src/jellyplay",
      alternatives: ["host:ws"],
    });
    // The default applies to every repository without a pin of its own.
    tabStore.tabs.push(tab({ id: "other", repositoryKey: "github.com/acme/other" }));
    store.setDefault("host:ws");
    expect(store.resolve("other")).toMatchObject({ machine: "host:ws", automatic: false, directory: null });
    expect(store.resolve("remote")).toMatchObject({ machine: "local", automatic: false });
  });

  it("a stale pin names a machine that is gone", async () => {
    const store = await ready();
    tabStore.tabs = [tab({ id: "local" })];
    tabStore.activeId = "local";
    store.setForRepo("/srv/jellyplay", null, "host:gone");
    hostCheckouts.labels = { gone: "Old laptop" };
    expect(store.resolve("local")).toMatchObject({
      machine: "host:gone",
      label: "Old laptop",
      automatic: false,
      directory: null,
      problem: "missing",
    });
  });

  it("labels and the show-it rule", async () => {
    const store = await ready();
    expect(store.labelFor("host:ws")).toBe("Workstation");
    expect(store.labelFor("local")).toBe("This device");
    expect(store.isNotable("Workstation")).toBe(true);
    expect(store.isNotable(null)).toBe(false);
    // This device is named only once another machine is known.
    expect(store.isNotable("This device")).toBe(true);
    tabStore.tabs = [tab({ id: "local" })];
    const alone = makeStore({}, storage(), [host(LOCAL_HOST_ID)]);
    await alone.store.refresh(true);
    expect(alone.store.isNotable("This device")).toBe(false);
  });
});

describe("AiTargetsStore.route", () => {
  async function ready() {
    const made = makeStore({ ws: READY });
    await made.store.refresh(true);
    hostCheckouts.entries = {
      ws: {
        fetchedAt: 1,
        online: true,
        error: null,
        sessions: [],
        checkouts: [
          {
            checkout_id: "co-ws",
            path: "/home/dev/jellyplay",
            display_name: "jellyplay",
            last_opened: "2026-01-01T00:00:00Z",
            identity: { canonical_key: "github.com/acme/jellyplay", display_name: "acme/jellyplay" },
          },
        ],
      },
    };
    return made.store;
  }

  it("is null for this device and a managed tunnel route for a Host", async () => {
    const store = await ready();
    tabStore.tabs = [tab({ id: "local", repositoryKey: "github.com/acme/other", root: "/srv/other" })];
    tabStore.activeId = "local";
    expect(store.route("local", BASE)).toBeNull();
    expect(store.routeOfMachine("local", BASE)).toBeNull();

    tabStore.tabs = [
      tab({ id: "remote", hostId: "ws", repositoryKey: "github.com/acme/jellyplay", checkoutPath: "/home/dev/jellyplay" }),
    ];
    tabStore.activeId = "remote";
    const route = store.route("remote", BASE)!;
    expect(route.key).toBe("host:ws");
    expect(route.label).toBe("Workstation");
    // A Host's opencode is only ever its daemon-managed server; the serve
    // password stays on the Host.
    expect(route.options.resolve?.()).toBe("managed");
    await expect(route.options.password?.()).resolves.toBe(null);
    expect(route.refuseAgentic?.("remote")).toBeNull();
    expect(route.options.directory?.("remote")).toBe("/home/dev/jellyplay");
    // The master switch still applies.
    const disabled = store.route("remote", { resolve: () => "disabled" })!;
    expect(disabled.options.resolve?.()).toBe("disabled");
  });

  it("refuses agentic runs on a machine without a checkout of the repository", async () => {
    const store = await ready();
    tabStore.tabs = [tab({ id: "local", repositoryKey: "github.com/acme/other", root: "/srv/other" })];
    tabStore.activeId = "local";
    store.setDefault("host:ws");
    const route = store.route("local", BASE)!;
    expect(route.options.directory?.("local")).toBeUndefined();
    expect(route.refuseAgentic?.("local")).toBe(
      "Workstation has no checkout of this repository — open the repository there first, or pick another machine for AI",
    );
    expect(store.routeOfMachine("host:ws", BASE)?.key).toBe("host:ws");
  });

  it("reads the machine choice off the active tab when no session key is given", async () => {
    const store = await ready();
    tabStore.tabs = [
      tab({ id: "remote", hostId: "ws", repositoryKey: "github.com/acme/jellyplay", checkoutPath: "/home/dev/jellyplay" }),
    ];
    tabStore.activeId = "remote";
    expect(store.route(undefined, BASE)?.key).toBe("host:ws");
    expect(store.resolve()).toMatchObject({ machine: "host:ws", directory: "/home/dev/jellyplay" });
  });
});
