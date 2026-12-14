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
import type { OpenCodeOptions } from "./opencode";
import type { OpenRouterOptions } from "./openrouter";

type OpencodeProvider = InstanceType<(typeof import("./opencode"))["OpenCodeProvider"]>;
type OpenrouterProvider = InstanceType<
  (typeof import("./openrouter"))["OpenRouterProvider"]
>;

/** Loads (once) and constructs the real OpenCode provider. */
export function lazyOpenCodeProvider(options: OpenCodeOptions): AiProvider & {
  runAgentic: OpencodeProvider["runAgentic"];
  deleteAgenticSession: OpencodeProvider["deleteAgenticSession"];
} {
  let inner: OpencodeProvider | null = null;
  let loading: Promise<OpencodeProvider> | null = null;

  const ensure = (): Promise<OpencodeProvider> => {
    if (inner !== null) return Promise.resolve(inner);
    loading ??= import("./opencode").then((mod) => {
      inner = new mod.OpenCodeProvider(options);
      return inner;
    });
    return loading;
  };

  return {
    id: "opencode",
    available: async () => (await ensure()).available(),
    check: async (opts) =>
      (await ensure()).check?.(opts) ?? { status: "down" as const },
    connection: async () => (await ensure()).connection?.(),
    subscribeLiveness: (handler) => {
      let unsub: Unsubscribe | null = null;
      let cancelled = false;
      void ensure()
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
    listModels: async () => (await ensure()).listModels(),
    generate: async (req) => (await ensure()).generate(req),
    generateStream: async (req, onDelta) =>
      (await ensure()).generateStream?.(req, onDelta) ??
      (await ensure()).generate(req),
    runAgentic: async (req) => (await ensure()).runAgentic(req),
    deleteAgenticSession: async (sessionID) =>
      (await ensure()).deleteAgenticSession(sessionID),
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
