/**
 * Lazy `AiProvider` adapters for the default (non-test) wiring.
 *
 * The real OpenCode/OpenRouter wrappers (plus their SDK graphs) are
 * heavyweight modules (~2.3k lines + SDKs) that statically importing
 * pulled into the boot chunk even though AI is opt-in and usually
 * untouched for the whole session. These proxies implement the same
 * {@link AiProvider} surface by dynamically importing the real module
 * on FIRST use (probe, generate, model list, …) and delegating from
 * then on — the dynamic import is cached, and concurrent first uses
 * share one in-flight load.
 *
 * Capability detection stays honest: every optional method exists on
 * the proxy, so `typeof provider.runAgentic === "function"` gates pass
 * — but each capability resolves through the loaded module, so a build
 * where the module lacks the method still reads as absent (the
 * delegation throws/returns `undefined` exactly where the real class
 * would). The one sync surface, `subscribeLiveness`, returns an
 * unsubscribe immediately and wires the real subscription once the
 * module lands (events before the load are simply not observed — the
 * supervisor re-subscribes on the next healthy transition anyway).
 *
 * Tests keep injecting mock `ProviderSet`s through `AiStoreDeps`, so
 * this module is production-wiring only.
 */

import type { AiProvider, ProviderSet, Unsubscribe } from "./provider";
import { AiError } from "./types";
import type { OpenCodeOptions, OpencodeRoute } from "./opencode";
import type { OpenRouterOptions } from "./openrouter";

type OpencodeProvider = InstanceType<(typeof import("./opencode"))["OpenCodeProvider"]>;
type OpenrouterProvider = InstanceType<
  (typeof import("./openrouter"))["OpenRouterProvider"]
>;

/**
 * Lazy `AiProvider` for opencode, routing each call to the machine the
 * AI-machine choice names for that call's repository
 * ({@link OpenCodeOptions.machine}; `null` = this device). One real
 * provider is built and cached per machine — its server clients, session
 * ids and cached catalogs belong to that machine's server — while every
 * machine-specific input stays a live getter on its options. Calls that
 * carry no session key (probes, the model list) resolve through the
 * active tab's machine.
 */
export function lazyOpenCodeProvider(options: OpenCodeOptions): AiProvider & {
  runAgentic: OpencodeProvider["runAgentic"];
  deleteAgenticSession: (
    sessionID: string,
    machineKey?: string,
  ) => Promise<void>;
  listSavedPermissions: OpencodeProvider["listSavedPermissions"];
  deleteSavedPermission: OpencodeProvider["deleteSavedPermission"];
} {
  /** Machine key → (loading) provider; `""` is this device. */
  const inners = new Map<string, Promise<OpencodeProvider>>();

  const load = (routeOptions: OpenCodeOptions): Promise<OpencodeProvider> =>
    import("./opencode").then((mod) => new mod.OpenCodeProvider(routeOptions));

  const routeFor = (sessionKey?: string): OpencodeRoute | null =>
    options.machine?.(sessionKey) ?? null;

  /** `machineKey` names the machine directly (a session removal), whatever the current choice. */
  const ensureFor = (
    sessionKey?: string,
    machineKey?: string,
  ): Promise<OpencodeProvider> => {
    const route = options.machine?.(sessionKey, machineKey) ?? null;
    const key = route?.key ?? "";
    let inner = inners.get(key);
    if (inner === undefined) {
      inner = load(route?.options ?? options);
      inners.set(key, inner);
      // A failed first load must not pin the rejection: the next call retries.
      void inner.catch(() => inners.delete(key));
    }
    return inner;
  };

  return {
    id: "opencode",
    available: async () => (await ensureFor()).available(),
    check: async (opts) =>
      (await ensureFor()).check?.(opts) ?? { status: "down" as const },
    connection: async () => (await ensureFor()).connection?.(),
    subscribeLiveness: (handler) => {
      let unsub: Unsubscribe | null = null;
      let cancelled = false;
      void ensureFor()
        .then((provider) => {
          if (cancelled || !provider.subscribeLiveness) return;
          unsub = provider.subscribeLiveness(handler);
        })
        .catch(() => {
          // Load failure: no liveness stream (probe path still works on
          // the next ensure() retry).
        });
      return () => {
        cancelled = true;
        unsub?.();
      };
    },
    listModels: async () => (await ensureFor()).listModels(),
    generate: async (req) => (await ensureFor(req.sessionKey)).generate(req),
    generateStream: async (req, onDelta) => {
      const provider = await ensureFor(req.sessionKey);
      return provider.generateStream
        ? provider.generateStream(req, onDelta)
        : provider.generate(req);
    },
    runAgentic: async (req) => {
      const refusal = routeFor(req.sessionKey)?.refuseAgentic?.(req.sessionKey) ?? null;
      if (refusal !== null) {
        throw new AiError("unavailable", refusal, { backend: "opencode" });
      }
      return (await ensureFor(req.sessionKey)).runAgentic(req);
    },
    /**
     * Removes a session on the machine whose server owns it (`machineKey`;
     * unset = the machine serving the active tab's AI).
     */
    deleteAgenticSession: async (sessionID: string, machineKey?: string) =>
      (await ensureFor(undefined, machineKey)).deleteAgenticSession(sessionID),
    listSavedPermissions: async () => (await ensureFor()).listSavedPermissions(),
    deleteSavedPermission: async (id) => (await ensureFor()).deleteSavedPermission(id),
  } as ReturnType<typeof lazyOpenCodeProvider>;
}

/** Loads (once) and constructs the real OpenRouter provider. */
export function lazyOpenRouterProvider(
  options: OpenRouterOptions = {},
): AiProvider {
  let inner: OpenrouterProvider | null = null;
  let loading: Promise<OpenrouterProvider> | null = null;

  const ensure = (): Promise<OpenrouterProvider> => {
    if (inner !== null) return Promise.resolve(inner);
    loading ??= import("./openrouter").then((mod) => {
      inner = new mod.OpenRouterProvider(options);
      return inner;
    });
    return loading;
  };

  return {
    id: "openrouter",
    available: async () => (await ensure()).available(),
    check: async () => (await ensure()).check?.() ?? { status: "down" as const },
    listModels: async () => (await ensure()).listModels(),
    generate: async (req) => (await ensure()).generate(req),
    generateStream: async (req, onDelta) =>
      (await ensure()).generateStream?.(req, onDelta) ??
      (await ensure()).generate(req),
  };
}

/** The default production provider set (both lazy). */
export function lazyDefaultProviders(
  opencodeOptions: OpenCodeOptions,
): ProviderSet {
  return {
    opencode: lazyOpenCodeProvider(opencodeOptions),
    openrouter: lazyOpenRouterProvider(),
  };
}
