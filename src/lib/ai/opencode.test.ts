/**
 * Unit tests for the opencode backend adapter: health probing (timeout +
 * autodiscovery), basic-auth header injection, response-part parsing,
 * model-list flattening, and generation against a mocked
 * `@opencode-ai/sdk` client (session reuse, 404 session recreation, error
 * mapping).
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  authedFetch,
  basicAuthHeader,
  decodeHealthV1,
  decodeInfoV2,
  discoverOpencode,
  HEALTH_TIMEOUT_MS,
  isJsonContentType,
  normalizeDirectory,
  OpenCodeProvider,
  parseModelSlug,
  partsToText,
  probeOpencodeServer,
  providersToModels,
  SESSION_TITLE,
  v2ErrorToAiError,
  v2ModelsToInfos,
  V2_MODEL_LIST_RETRY_MS,
  V2_MODEL_LIST_TIMEOUT_MS,
  withTimeout,
  __resetOpencodeClientFactories,
} from "./opencode";
import type { FetchLike } from "./opencode";
import { sessionRules } from "./toolPolicy";
import { AGENTIC_ENDED_MESSAGE } from "./agenticRun.svelte";
import type { AgenticRunController } from "./agenticRun.svelte";
import { AiError } from "./types";

// ---------------------------------------------------------------------------
// @opencode-ai/sdk mock (fixture client shared by the generation tests)
// ---------------------------------------------------------------------------

const FAKE_CLIENT = vi.hoisted(() => {
  const client = {
    session: {
      create: vi.fn(),
      prompt: vi.fn(),
    },
    config: {
      providers: vi.fn(),
    },
  };
  return client;
});

vi.mock("@opencode-ai/sdk/client", () => ({
  createOpencodeClient: vi.fn(() => FAKE_CLIENT),
}));

// ---------------------------------------------------------------------------
// @opencode/client (v2 promise client) mock — fake per-test via FAKE_V2.
// ---------------------------------------------------------------------------

const FAKE_V2 = vi.hoisted(() => {
  const client = {
    server: { info: vi.fn() },
    model: { list: vi.fn() },
    provider: { list: vi.fn() },
    session: {
      create: vi.fn(),
      prompt: vi.fn(),
      remove: vi.fn(),
      interrupt: vi.fn(),
      switchModel: vi.fn(),
      switchAgent: vi.fn(),
      update: vi.fn(),
    },
    agent: {
      list: vi.fn(),
    },
    permission: {
      reply: vi.fn(),
      saved: {
        list: vi.fn(),
        remove: vi.fn(),
      },
    },
    event: { subscribe: vi.fn() },
  };
  return client;
});

vi.mock("@opencode/client", () => ({
  OpenCode: { make: vi.fn(() => FAKE_V2) },
}));

import { createOpencodeClient } from "@opencode-ai/sdk/client";
import { OpenCode as OpenCodeV2 } from "@opencode/client";

/** A fetch mock that answers the probe endpoints (and records requests).
 *
 * Defaults to a 1.x-shaped server: `/api/info` serves the web UI's HTML
 * with a 200 (what real 1.x servers do on unknown paths), `/global/health`
 * serves the JSON health body with the configured status.
 */
function healthFetch(
  status = 200,
  options?: { fail?: boolean; delayMs?: number; v2?: boolean },
): FetchLike & { calls: Array<{ url: string; init?: RequestInit }> } {
  const calls: Array<{ url: string; init?: RequestInit }> = [];
  const impl = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url =
      typeof input === "string"
        ? input
        : input instanceof URL
          ? input.toString()
          : input.url;
    calls.push({ url, init });
    if (options?.fail) throw new TypeError("fetch failed");
    if (options?.delayMs) {
      await new Promise((resolve) => setTimeout(resolve, options.delayMs));
    }
    if (options?.v2 && url.endsWith("/api/info") && status === 200) {
      return jsonResponse(200, { version: "2.0.18", pid: 4242 });
    }
    if (url.endsWith("/api/info")) {
      // HTML fallback (web UI), like a real 1.x server. A guarded opencode
      // answers 401/403 as JSON, so error statuses stay JSON here.
      if (status === 401 || status === 403) {
        return jsonResponse(status, { error: "unauthorized" });
      }
      return htmlResponse(status);
    }
    if (status === 200) {
      return jsonResponse(200, { healthy: true, version: "1.18.35" });
    }
    if (status === 401 || status === 403) {
      return jsonResponse(status, { error: "unauthorized" });
    }
    return new Response("nope", { status });
  }) as FetchLike & { calls: Array<{ url: string; init?: RequestInit }> };
  impl.calls = calls;
  return impl;
}

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function htmlResponse(status: number): Response {
  return new Response("<html>opencode</html>", {
    status,
    headers: { "content-type": "text/html" },
  });
}

const SESSION = { id: "sess-1", title: SESSION_TITLE };

const PROMPT_PARTS = [
  { id: "p1", type: "step-start" },
  { id: "p2", type: "text", text: "fix(ui): fix the " },
  { id: "p3", type: "reasoning", text: "hmm… (ignored)" },
  { id: "p4", type: "text", text: "thing\n\nBecause it broke." },
  { id: "p5", type: "tool", state: { status: "done" } },
];

const PROVIDERS_REPLY = {
  providers: [
    { id: "anthropic", models: [{ id: "claude-sonnet-4-5" }, { id: "claude-opus-4" }] },
    { id: "openai", models: { "gpt-5": { id: "gpt-5" }, "gpt-5-mini": { id: "gpt-5-mini" } } },
    { id: "no-models" },
    { models: [{ id: "orphan" }] }, // no provider id → skipped
  ],
  default: {},
};

beforeEach(() => {
  vi.clearAllMocks();
  __resetOpencodeClientFactories();
  FAKE_CLIENT.session.create.mockReset();
  FAKE_CLIENT.session.prompt.mockReset();
  FAKE_CLIENT.config.providers.mockReset();
  FAKE_V2.server.info.mockReset();
  FAKE_V2.model.list.mockReset();
  FAKE_V2.provider.list.mockReset();
  FAKE_V2.session.create.mockReset();
  FAKE_V2.session.prompt.mockReset();
  FAKE_V2.session.remove.mockReset();
  FAKE_V2.session.interrupt.mockReset();
  FAKE_V2.session.switchModel.mockReset();
  FAKE_V2.session.switchAgent.mockReset();
  FAKE_V2.session.update.mockReset();
  FAKE_V2.agent.list.mockReset();
  FAKE_V2.permission.reply.mockReset();
  FAKE_V2.permission.saved.list.mockReset();
  FAKE_V2.permission.saved.remove.mockReset();
  FAKE_V2.event.subscribe.mockReset();
  // Agentic-run defaults: one build agent (no preserved path rules),
  // no saved grants, agent switching/updating succeed silently.
  FAKE_V2.agent.list.mockResolvedValue({
    data: [{ id: "build", name: "build", permissions: [] }],
  });
  FAKE_V2.session.switchAgent.mockResolvedValue(undefined);
  FAKE_V2.session.update.mockResolvedValue(undefined);
  FAKE_V2.permission.saved.list.mockResolvedValue([]);
});

// ---------------------------------------------------------------------------
// Health probing + discovery
// ---------------------------------------------------------------------------

describe("probeOpencodeServer / discoverOpencode", () => {
  it("identifies a 1.x server via the JSON /global/health body", async () => {
    const impl = healthFetch(200);
    const probe = await probeOpencodeServer("http://127.0.0.1:4096", impl);
    expect(probe).toEqual({
      state: "ok",
      server: { base: "http://127.0.0.1:4096", kind: "v1", version: "1.18.35" },
    });
    // t3 order: /api/info first, /global/health second.
    expect(impl.calls[0].url).toBe("http://127.0.0.1:4096/api/info");
    expect(impl.calls[1].url).toBe("http://127.0.0.1:4096/global/health");
  });

  it("identifies a 2.x server via the JSON /api/info body", async () => {
    const impl = healthFetch(200, { v2: true });
    await expect(probeOpencodeServer("http://127.0.0.1:4097", impl)).resolves.toEqual({
      state: "ok",
      server: { base: "http://127.0.0.1:4097", kind: "v2", version: "2.0.18" },
    });
    // One probe only — /api/info answered, /global/health never fetched.
    expect(impl.calls).toHaveLength(1);
  });

  it("rejects HTML replies even with a 200 (a 200 alone is not opencode)", async () => {
    const htmlOnly: FetchLike = (async (input: RequestInfo | URL) => {
      void input;
      return htmlResponse(200);
    }) as FetchLike;
    const probe = await probeOpencodeServer("http://127.0.0.1:4098", htmlOnly);
    expect(probe).toMatchObject({ state: "absent" });
  });

  it("maps 401/403 to unauthorized and other statuses / network failure to absent", async () => {
    expect(await probeOpencodeServer("http://127.0.0.1:4096", healthFetch(401))).toMatchObject({
      state: "unauthorized",
      status: 401,
    });
    expect(await probeOpencodeServer("http://127.0.0.1:4096", healthFetch(500))).toMatchObject({
      state: "absent",
      status: 500,
    });
    await expect(
      probeOpencodeServer("http://127.0.0.1:4096", healthFetch(0, { fail: true })),
    ).resolves.toEqual({ state: "absent", status: 0 });
  });

  it("ignores non-JSON 401/403 (unrelated guarded service is not opencode)", async () => {
    const guardedHtml: FetchLike = (async () =>
      new Response("<html>login</html>", {
        status: 401,
        headers: { "content-type": "text/html" },
      })) as FetchLike;
    await expect(probeOpencodeServer("http://127.0.0.1:4096", guardedHtml)).resolves.toMatchObject({
      state: "absent",
    });
    const guardedPlain: FetchLike = (async () => new Response("no", { status: 403 })) as FetchLike;
    await expect(probeOpencodeServer("http://127.0.0.1:4096", guardedPlain)).resolves.toMatchObject({
      state: "absent",
    });
  });

  it("aborts the probe after the 2s health timeout", async () => {
    vi.useFakeTimers();
    try {
      // A fetch that hangs until the signal aborts (like a real one would).
      const hanging: FetchLike = ((input: RequestInfo | URL, init?: RequestInit) =>
        new Promise((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () =>
            reject(new DOMException("aborted", "AbortError")),
          );
        })) as FetchLike;
      const pending = probeOpencodeServer("http://127.0.0.1:4096", hanging);
      const asserted = expect(pending).resolves.toEqual({ state: "absent", status: 0 });
      await vi.advanceTimersByTimeAsync(HEALTH_TIMEOUT_MS + 1);
      await asserted;
    } finally {
      vi.useRealTimers();
    }
  });

  it("decode helpers only accept their exact shapes", () => {
    expect(isJsonContentType("application/json")).toBe(true);
    expect(isJsonContentType("text/html")).toBe(false);
    expect(isJsonContentType(null)).toBe(false);
    expect(decodeHealthV1('{"healthy":true,"version":"1.2.3"}')).toBe("1.2.3");
    expect(decodeHealthV1('{"healthy":false,"version":"1.2.3"}')).toBeNull();
    expect(decodeHealthV1('{"version":"1.2.3"}')).toBeNull();
    expect(decodeHealthV1("not json")).toBeNull();
    expect(decodeInfoV2('{"version":"2.0.1","pid":7}')).toBe("2.0.1");
    expect(decodeInfoV2('{"version":"2.0.1"}')).toBeNull();
    expect(decodeInfoV2('{"healthy":true,"version":"1.2.3"}')).toBeNull();
  });

  it("discover prefers the manual URL, falls back to the default, or gives up", async () => {
    const both = healthFetch(200);
    const found = await discoverOpencode("http://localhost:9999", both);
    expect(found.server?.base).toBe("http://localhost:9999");
    expect(found.server?.kind).toBe("v1");
    expect(found.unauthorizedBase).toBeNull();
    expect(both.calls[0].url).toBe("http://localhost:9999/api/info");

    // Manual fails, default answers.
    const mixed: FetchLike = (async (input: RequestInfo | URL) => {
      const url =
        typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.startsWith("http://localhost:9999/")) throw new TypeError("refused");
      return jsonResponse(200, { healthy: true, version: "1.18.35" });
    }) as FetchLike;
    const fallback = await discoverOpencode("http://localhost:9999", mixed);
    expect(fallback.server?.base).toBe("http://127.0.0.1:4096");

    const none = healthFetch(0, { fail: true });
    await expect(discoverOpencode(undefined, none)).resolves.toEqual({
      server: null,
      unauthorizedBase: null,
    });
  });

  it("discover reports a guarded server as unauthorized instead of absent", async () => {
    const guarded: FetchLike = (async () =>
      new Response(JSON.stringify({ error: "unauthorized" }), {
        status: 401,
        headers: { "content-type": "application/json" },
      })) as FetchLike;
    const result = await discoverOpencode("http://localhost:9999", guarded);
    expect(result.server).toBeNull();
    expect(result.unauthorizedBase).toBe("http://localhost:9999");
  });

  it("discover skips a non-JSON guarded service (absent, not unauthorized)", async () => {
    const guarded: FetchLike = (async () => new Response("no", { status: 401 })) as FetchLike;
    const result = await discoverOpencode("http://localhost:9999", guarded);
    expect(result.server).toBeNull();
    expect(result.unauthorizedBase).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Basic auth
// ---------------------------------------------------------------------------

describe("basic auth injection", () => {
  it("builds a Basic header over 'opencode:<password>'", () => {
    expect(basicAuthHeader("hunter2")).toBe(
      `Basic ${btoa("opencode:hunter2")}`,
    );
  });

  it("authedFetch adds the header only to the configured base", async () => {
    const inner = vi.fn(
      async (_input: RequestInfo | URL, init?: RequestInit): Promise<Response> =>
        ({ ok: true, status: 200 }) as Response,
    );
    const wrapped = authedFetch("http://127.0.0.1:4096", async () => "hunter2", inner as unknown as FetchLike);

    await wrapped("http://127.0.0.1:4096/session", { headers: { "X-Keep": "yes" } });
    await wrapped("http://example.com/other");

    expect(inner).toHaveBeenCalledTimes(2);
    const [authedUrl, authedInit] = inner.mock.calls[0];
    expect(authedUrl).toBe("http://127.0.0.1:4096/session");
    const headers = new Headers(authedInit?.headers);
    expect(headers.get("Authorization")).toBe(`Basic ${btoa("opencode:hunter2")}`);
    expect(headers.get("X-Keep")).toBe("yes");

    const [otherUrl, otherInit] = inner.mock.calls[1];
    expect(otherUrl).toBe("http://example.com/other");
    expect(new Headers(otherInit?.headers).get("Authorization")).toBeNull();
  });

  it("authedFetch passes requests through when no password is configured", async () => {
    const inner = vi.fn(
      async (_input: RequestInfo | URL, init?: RequestInit): Promise<Response> =>
        ({ ok: true, status: 200 }) as Response,
    );
    const wrapped = authedFetch("http://127.0.0.1:4096", async () => null, inner as unknown as FetchLike);
    await wrapped("http://127.0.0.1:4096/session");
    const init = inner.mock.calls[0][1];
    expect(new Headers(init?.headers).get("Authorization")).toBeNull();
  });

  it("authedFetch merges headers from a Request object (SDK passes Requests)", async () => {
    const inner = vi.fn(
      async (_input: RequestInfo | URL, init?: RequestInit): Promise<Response> =>
        ({ ok: true, status: 200 }) as Response,
    );
    const wrapped = authedFetch("http://127.0.0.1:4096", async () => "pw", inner as unknown as FetchLike);
    const request = new Request("http://127.0.0.1:4096/session", {
      headers: { "Content-Type": "application/json" },
    });
    await wrapped(request);
    const headers = new Headers(inner.mock.calls[0][1]?.headers);
    expect(headers.get("Content-Type")).toBe("application/json");
    expect(headers.get("Authorization")).toBe(`Basic ${btoa("opencode:pw")}`);
  });
});

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

describe("partsToText", () => {
  it("concatenates only text parts and trims the result", () => {
    expect(partsToText(PROMPT_PARTS)).toBe("fix(ui): fix the thing\n\nBecause it broke.");
  });

  it("returns null for no text parts / non-array input / empty text", () => {
    expect(partsToText([{ type: "reasoning", text: "hmm" }])).toBeNull();
    expect(partsToText(undefined)).toBeNull();
    expect(partsToText("nope")).toBeNull();
    expect(partsToText([{ type: "text", text: "   " }])).toBeNull();
  });
});

describe("providersToModels", () => {
  it("flattens provider/model pairs from both list and record shapes", () => {
    expect(providersToModels(PROVIDERS_REPLY)).toEqual([
      { id: "anthropic/claude-sonnet-4-5", provider: "anthropic", label: "anthropic/claude-sonnet-4-5" },
      { id: "anthropic/claude-opus-4", provider: "anthropic", label: "anthropic/claude-opus-4" },
      { id: "openai/gpt-5", provider: "openai", label: "openai/gpt-5" },
      { id: "openai/gpt-5-mini", provider: "openai", label: "openai/gpt-5-mini" },
    ]);
  });

  it("tolerates malformed replies", () => {
    expect(providersToModels(undefined)).toEqual([]);
    expect(providersToModels({})).toEqual([]);
    expect(providersToModels({ providers: "nope" })).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// OpenCodeProvider against the mocked SDK
// ---------------------------------------------------------------------------

function makeProvider(fetchImpl?: FetchLike, password?: string): OpenCodeProvider {
  return new OpenCodeProvider({
    fetchImpl: fetchImpl ?? healthFetch(200),
    ...(password !== undefined
      ? { password: async () => password }
      : {}),
  });
}

describe("OpenCodeProvider", () => {
  it("available() is true when the health probe answers and false otherwise", async () => {
    expect(await makeProvider().available()).toBe(true);
    expect(await makeProvider(healthFetch(0, { fail: true })).available()).toBe(false);
  });

  it("check() maps 401/403 health answers to unauthenticated", async () => {
    const provider = makeProvider(healthFetch(401));
    expect(await provider.check()).toMatchObject({ status: "unauthenticated" });
    const provider403 = makeProvider(healthFetch(403));
    expect(await provider403.check()).toMatchObject({ status: "unauthenticated" });
  });

  it("check() reports down when the endpoint never identifies as opencode", async () => {
    // A 500 (or an unrelated JSON/HTML service) is NOT an opencode server —
    // t3-style strictness: only a decodable health/info body counts.
    const provider = makeProvider(healthFetch(500));
    const result = await provider.check();
    expect(result.status).toBe("down");
    expect(result.error).toContain("no opencode server");
  });

  it("check() accepts a 2.x server (both generations supported)", async () => {
    const provider = makeProvider(healthFetch(200, { v2: true }));
    const result = await provider.check();
    expect(result.status).toBe("ok");
  });

  it("listModels flattens /config/providers via the SDK client", async () => {
    FAKE_CLIENT.config.providers.mockResolvedValue({ data: PROVIDERS_REPLY, error: undefined });
    const models = await makeProvider().listModels();
    expect(models.map((m) => m.id)).toEqual([
      "anthropic/claude-sonnet-4-5",
      "anthropic/claude-opus-4",
      "openai/gpt-5",
      "openai/gpt-5-mini",
    ]);
    expect(createOpencodeClient).toHaveBeenCalledWith(
      expect.objectContaining({ baseUrl: "http://127.0.0.1:4096" }),
    );
  });

  it("listModels maps SDK errors to AiError", async () => {
    FAKE_CLIENT.config.providers.mockRejectedValue(new Error("socket hang up"));
    const err = await makeProvider().listModels().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).backend).toBe("opencode");
    expect((err as AiError).message).toContain("socket hang up");
  });

  it("generate creates a titled session once and reuses it (repoId session map)", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({ data: { parts: PROMPT_PARTS }, error: undefined });

    const provider = makeProvider();
    const first = await provider.generate({
      system: "sys",
      prompt: "user prompt",
      model: "anthropic/claude-sonnet-4-5",
      sessionKey: "repo-1",
    });
    const second = await provider.generate({ prompt: "again", sessionKey: "repo-1" });

    expect(FAKE_CLIENT.session.create).toHaveBeenCalledTimes(1);
    expect(FAKE_CLIENT.session.create).toHaveBeenCalledWith({
      body: { title: SESSION_TITLE },
    });
    expect(FAKE_CLIENT.session.prompt).toHaveBeenCalledTimes(2);
    expect(FAKE_CLIENT.session.prompt.mock.calls[0][0]).toMatchObject({
      path: { id: "sess-1" },
      body: {
        parts: [{ type: "text", text: "user prompt" }],
        system: "sys",
        model: { providerID: "anthropic", modelID: "claude-sonnet-4-5" },
      },
    });
    expect(FAKE_CLIENT.session.prompt.mock.calls[1][0]).toMatchObject({
      path: { id: "sess-1" },
    });

    expect(first).toMatchObject({
      text: "fix(ui): fix the thing\n\nBecause it broke.",
      backend: "opencode",
      model: "anthropic/claude-sonnet-4-5",
    });
    expect(second.text).toBe(first.text);
  });

  it("generate recreates the session once when the server forgot it", async () => {
    FAKE_CLIENT.session.create
      .mockResolvedValueOnce({ data: { id: "sess-stale" }, error: undefined })
      .mockResolvedValueOnce({ data: { id: "sess-fresh" }, error: undefined });
    FAKE_CLIENT.session.prompt
      .mockResolvedValueOnce({ data: undefined, error: { message: "session not found" } }) // 404-ish
      .mockResolvedValueOnce({ data: { parts: PROMPT_PARTS }, error: undefined });

    const provider = makeProvider();
    const result = await provider.generate({ prompt: "hello", sessionKey: "repo-2" });

    expect(FAKE_CLIENT.session.create).toHaveBeenCalledTimes(2);
    expect(FAKE_CLIENT.session.prompt).toHaveBeenCalledTimes(2);
    expect(FAKE_CLIENT.session.prompt.mock.calls[1][0]).toMatchObject({
      path: { id: "sess-fresh" },
    });
    expect(result.text).toContain("fix(ui)");
  });

  it("generate throws AiError bad-response when the prompt fails and the session was new", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: undefined,
      error: { message: "provider quota exceeded" },
    });

    const err = await makeProvider()
      .generate({ prompt: "hello", sessionKey: "repo-3" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("bad-response");
    expect((err as AiError).message).toContain("provider quota exceeded");
  });

  it("generate throws AiError bad-response when the answer has no text", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: { parts: [{ type: "reasoning", text: "…" }] },
      error: undefined,
    });
    await expect(
      makeProvider().generate({ prompt: "hello", sessionKey: "repo-4" }),
    ).rejects.toMatchObject({ kind: "bad-response" });
  });

  it("generate surfaces discovery failures as AiError unavailable", async () => {
    const err = await makeProvider(healthFetch(0, { fail: true }))
      .generate({ prompt: "hello" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("unavailable");
  });

  it("respects a manual URL override from settings", async () => {
    const impl = healthFetch(200);
    const provider = new OpenCodeProvider({ url: "http://localhost:9999", fetchImpl: impl });
    FAKE_CLIENT.config.providers.mockResolvedValue({ data: PROVIDERS_REPLY, error: undefined });
    await provider.listModels();
    expect(createOpencodeClient).toHaveBeenLastCalledWith(
      expect.objectContaining({ baseUrl: "http://localhost:9999" }),
    );
  });
});

// ---------------------------------------------------------------------------
// Managed mode (M12): app-owned server resolution
// ---------------------------------------------------------------------------

/** Injectable ManagedServe double recording start/status calls. */
function serveMock(
  statusResult: { running: boolean; url: string | null; error: string | null; password?: string | null },
  startResult?: { running: boolean; url: string | null; error: string | null; password?: string | null },
) {
  return {
    status: vi.fn(async () => statusResult),
    start: vi.fn(async () => startResult ?? statusResult),
  };
}

describe("OpenCodeProvider managed mode", () => {
  it("reuses the running managed server without starting it", async () => {
    const fetchMock = healthFetch(200);
    const serve = serveMock({ running: true, url: "http://127.0.0.1:51777", error: null });
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: fetchMock,
    });
    const result = await provider.check();
    expect(result.status).to.equal("ok");
    expect(serve.start).not.toHaveBeenCalled();
    // Probe order: /api/info (HTML on 1.x) then /global/health (JSON).
    expect(fetchMock.calls[1]?.url).to.equal("http://127.0.0.1:51777/global/health");
  });

  it("lazily starts the managed server when none is running", async () => {
    const fetchMock = healthFetch(200);
    const serve = serveMock(
      { running: false, url: null, error: null },
      { running: true, url: "http://127.0.0.1:52000", error: null },
    );
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: fetchMock,
    });
    const result = await provider.check();
    expect(serve.start).toHaveBeenCalledTimes(1);
    expect(result.status).to.equal("ok");
    expect(fetchMock.calls[1]?.url).to.equal("http://127.0.0.1:52000/global/health");
  });

  it("passive check and subscribeLiveness do not spawn a stopped managed server", async () => {
    const fetchMock = healthFetch(200);
    const serve = serveMock(
      { running: false, url: null, error: null },
      { running: true, url: "http://127.0.0.1:52000", error: null },
    );
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: fetchMock,
    });
    const result = await provider.check({ passive: true });
    expect(result.status).to.equal("unknown");
    expect(serve.status).toHaveBeenCalledTimes(1);
    expect(serve.start).not.toHaveBeenCalled();

    const downEvents: boolean[] = [];
    const unsub = provider.subscribeLiveness((down) => downEvents.push(down));
    await vi.waitFor(() => expect(downEvents).toEqual([true]));
    unsub();
    expect(serve.start).not.toHaveBeenCalled();
  });

  it("maps a guarded managed server to unauthenticated", async () => {
    const serve = serveMock({ running: true, url: "http://127.0.0.1:51999", error: null });
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: healthFetch(401),
    });
    const result = await provider.check();
    expect(result.status).to.equal("unauthenticated");
    expect(result.error).to.contain("password");
  });

  it("accepts a managed 2.x server (both generations supported)", async () => {
    const serve = serveMock({ running: true, url: "http://127.0.0.1:51998", error: null });
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: healthFetch(200, { v2: true }),
    });
    const result = await provider.check();
    expect(result.status).to.equal("ok");
  });

  it("surfaces the start failure copy (CLI missing)", async () => {
    const serve = serveMock(
      { running: false, url: null, error: null },
      {
        running: false,
        url: null,
        error: "opencode not found on PATH — install opencode or pick another backend in AI settings",
      },
    );
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: healthFetch(200),
    });
    const result = await provider.check();
    expect(result.status).to.equal("down");
    expect(result.error).to.contain("not found on PATH");
    await expect(provider.generate({ prompt: "hi" })).rejects.toMatchObject({
      kind: "unavailable",
    });
  });

  it("manages models through the managed server URL", async () => {
    FAKE_CLIENT.config.providers.mockResolvedValue({ data: PROVIDERS_REPLY });
    const serve = serveMock({ running: true, url: "http://127.0.0.1:51777", error: null });
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      fetchImpl: healthFetch(200),
    });
    const models = await provider.listModels();
    expect(models.map((m) => m.id)).to.include("anthropic/claude-sonnet-4-5");
    expect(createOpencodeClient).toHaveBeenLastCalledWith(
      expect.objectContaining({ baseUrl: "http://127.0.0.1:51777" }),
    );
  });

  it("fails fast when disabled — nothing probed, nothing spawned", async () => {
    const fetchMock = healthFetch(200);
    const serve = serveMock({ running: true, url: "http://127.0.0.1:51777", error: null });
    const provider = new OpenCodeProvider({
      resolve: () => "disabled",
      managed: () => serve,
      fetchImpl: fetchMock,
    });
    const result = await provider.check();
    expect(result.status).to.equal("down");
    expect(result.error).to.contain("disabled in AI settings");
    expect(fetchMock.calls).to.have.length(0);
    expect(serve.status).not.toHaveBeenCalled();
    await expect(provider.generate({ prompt: "hi" })).rejects.toMatchObject({
      kind: "unavailable",
    });
  });

  it("managed without a bridge explains the desktop-app requirement", async () => {
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => null,
      fetchImpl: healthFetch(200),
    });
    const result = await provider.check();
    expect(result.status).to.equal("down");
    expect(result.error).to.contain("desktop app");
  });
});

// ---------------------------------------------------------------------------
// Windows directory normalization + error surfacing
// ---------------------------------------------------------------------------

describe("normalizeDirectory", () => {
  it("converts backslash Windows paths to forward slashes", () => {
    expect(normalizeDirectory("C:\\Code\\Projects\\mygitui")).toBe(
      "C:/Code/Projects/mygitui",
    );
  });

  it("strips the Rust canonicalize \\\\?\\ prefix before normalizing", () => {
    expect(normalizeDirectory("\\\\?\\C:\\Code\\repo")).toBe("C:/Code/repo");
  });

  it("leaves forward-slash and POSIX paths untouched", () => {
    expect(normalizeDirectory("C:/Code/repo")).toBe("C:/Code/repo");
    expect(normalizeDirectory("/home/user/repo")).toBe("/home/user/repo");
  });

  it("returns undefined for empty/absent input", () => {
    expect(normalizeDirectory(undefined)).toBeUndefined();
    expect(normalizeDirectory(null)).toBeUndefined();
    expect(normalizeDirectory("")).toBeUndefined();
  });

  it("returns undefined for ssh:// remote tab roots (URIs are never local dirs)", () => {
    expect(
      normalizeDirectory(
        "ssh://dev-6c4a837b-a7ef-45c2-a5cd-409e856e7916/home/alice/agent-repos/mygitui",
      ),
    ).toBeUndefined();
  });

  it("keeps Windows drive letters that merely look scheme-like", () => {
    expect(normalizeDirectory("C:/Code/repo")).toBe("C:/Code/repo");
  });
});

describe("remote ssh:// tab roots never reach the server as a directory", () => {
  const REMOTE_ROOT = "ssh://dev-6c4a837b-a7ef-45c2-a5cd-409e856e7916/home/alice/agent-repos/mygitui";

  it("v2 listModels omits the location so the server default applies", async () => {
    FAKE_V2.model.list.mockResolvedValue({
      data: [{ providerID: "a", id: "m", name: "M" }],
    });
    FAKE_V2.provider.list.mockResolvedValue({ data: [] });
    const provider = new OpenCodeProvider({
      fetchImpl: healthFetch(200, { v2: true }),
      directory: () => REMOTE_ROOT,
    });
    await expect(provider.listModels()).resolves.toEqual([
      { id: "a/m", provider: "a", label: "a/m" },
    ]);
    // A real server answers LocationNotFoundError for an ssh:// directory;
    // no location at all lists its global catalog.
    expect(FAKE_V2.model.list).toHaveBeenCalledWith(undefined);
    expect(FAKE_V2.provider.list).toHaveBeenCalledWith(undefined);
  });

  it("v2 generate creates the temp session without a location", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockReturnValue(v2Events());
    const provider = new OpenCodeProvider({
      fetchImpl: healthFetch(200, { v2: true }),
      directory: () => REMOTE_ROOT,
    });
    await expect(
      provider.generate({ prompt: "hi", sessionKey: "repo-remote" }),
    ).resolves.toMatchObject({ text: "v2 says hi", backend: "opencode" });
    expect(FAKE_V2.session.create.mock.calls[0][0]).not.toHaveProperty("location");
  });

  it("v1 generate builds the SDK client without a directory", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: { parts: PROMPT_PARTS },
      error: undefined,
    });
    const provider = new OpenCodeProvider({
      fetchImpl: healthFetch(200),
      directory: () => REMOTE_ROOT,
    });
    await provider.generate({ prompt: "hello", sessionKey: "repo-remote" });
    const calls = vi.mocked(createOpencodeClient).mock.calls;
    const args = calls.at(-1)![0] as Record<string, unknown>;
    expect(args).not.toHaveProperty("directory");
  });
});

describe("directory header + error surfacing in generate", () => {
  it("passes a forward-slash directory to the SDK (backslashes break 1.x servers)", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: { parts: PROMPT_PARTS },
      error: undefined,
    });
    // The live store maps sessionKey → tab root, which on Windows is a
    // backslash path straight from git2.
    const providerWithDir = new OpenCodeProvider({
      fetchImpl: healthFetch(200),
      directory: () => "C:\\Code\\Projects\\mygitui",
    });
    await providerWithDir.generate({ prompt: "hello", sessionKey: "repo-1" });
    expect(createOpencodeClient).toHaveBeenLastCalledWith(
      expect.objectContaining({ directory: "C:/Code/Projects/mygitui" }),
    );
  });

  it("summarizes NamedError POJOs ({name, data:{message, ref}}) instead of 'unknown server error'", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: undefined,
      error: { name: "UnknownError", data: { message: "Unexpected server error.", ref: "err_cbdb30af" } },
    });
    const err = await makeProvider()
      .generate({ prompt: "hello", sessionKey: "repo-5" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).message).toContain("Unexpected server error.");
    expect((err as AiError).message).toContain("UnknownError");
    expect((err as AiError).message).toContain("err_cbdb30af");
  });

  it("surfaces info.error from a textless 200 reply (provider auth failure)", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: {
        info: {
          error: {
            name: "ProviderAuthError",
            data: { providerID: "anthropic", message: "no API key configured" },
          },
        },
        parts: [{ type: "step-start" }],
      },
      error: undefined,
    });
    const err = await makeProvider()
      .generate({ prompt: "hello", sessionKey: "repo-6" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("unauthenticated");
    expect((err as AiError).message).toContain("no API key configured");
    expect((err as AiError).message).toContain("AI settings");
  });

  it("keeps the generic no-text error when info carries no error", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: SESSION, error: undefined });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: { info: {}, parts: [] },
      error: undefined,
    });
    await expect(
      makeProvider().generate({ prompt: "hello", sessionKey: "repo-7" }),
    ).rejects.toMatchObject({
      kind: "bad-response",
      message: expect.stringContaining("no text output"),
    });
  });
});

// ---------------------------------------------------------------------------
// v2 helpers (t3-style runtime routing)
// ---------------------------------------------------------------------------

describe("parseModelSlug / v2ModelsToInfos", () => {
  it("splits provider/model slugs", () => {
    expect(parseModelSlug("anthropic/claude-sonnet-4-5")).toEqual({
      providerID: "anthropic",
      modelID: "claude-sonnet-4-5",
    });
    expect(parseModelSlug("openai/gpt-5/mini")).toEqual({
      providerID: "openai",
      modelID: "gpt-5/mini",
    });
  });

  it("rejects malformed slugs", () => {
    expect(parseModelSlug(undefined)).toBeNull();
    expect(parseModelSlug("no-slash")).toBeNull();
    expect(parseModelSlug("/leading")).toBeNull();
    expect(parseModelSlug("trailing/")).toBeNull();
    expect(parseModelSlug("  ")).toBeNull();
  });

  it("flattens v2 model.list entries, decorating with provider names", () => {
    expect(
      v2ModelsToInfos(
        [
          { providerID: "anthropic", id: "claude-sonnet-4-5", name: "Claude Sonnet 4.5" },
          { providerID: "opencode", id: "big-pickle", name: "Big Pickle" },
          { providerID: "", id: "orphan" },
          { providerID: "x" },
        ],
        new Map([["anthropic", "Anthropic"]]),
      ),
    ).toEqual([
      {
        id: "anthropic/claude-sonnet-4-5",
        provider: "anthropic",
        label: "Claude Sonnet 4.5 (anthropic/claude-sonnet-4-5)",
      },
      { id: "opencode/big-pickle", provider: "opencode", label: "opencode/big-pickle" },
    ]);
  });

  it("tolerates empty input", () => {
    expect(v2ModelsToInfos([])).toEqual([]);
  });
});

describe("v2ErrorToAiError / withTimeout", () => {
  it("maps 401/UnauthorizedError to unauthenticated", () => {
    expect(v2ErrorToAiError({ name: "UnauthorizedError" }, "model.list")).toMatchObject({
      kind: "unauthenticated",
    });
    expect(v2ErrorToAiError({ status: 401 }, "session.create")).toMatchObject({
      kind: "unauthenticated",
    });
    expect(v2ErrorToAiError(new AiError("bad-response", "x", {}) as unknown, "y")).toMatchObject({
      kind: "bad-response",
    });
  });

  it("maps transport failures to unavailable", () => {
    expect(v2ErrorToAiError(new Error("fetch failed"), "model.list")).toMatchObject({
      kind: "unavailable",
    });
  });

  it("maps other failures to bad-response naming the operation", () => {
    const err = v2ErrorToAiError(new Error("boom"), "session.prompt");
    expect(err.kind).toBe("bad-response");
    expect(err.message).toContain("session.prompt");
  });

  it("withTimeout resolves before the deadline", async () => {
    await expect(withTimeout(Promise.resolve("ok"), 1000)).resolves.toBe("ok");
  });

  it("withTimeout rejects after the deadline and runs onTimeout", async () => {
    const onTimeout = vi.fn();
    await expect(
      withTimeout(new Promise(() => {}), 10, onTimeout),
    ).rejects.toMatchObject({ kind: "unavailable" });
    expect(onTimeout).toHaveBeenCalledTimes(1);
  });
});

// ---------------------------------------------------------------------------
// v2 provider paths (promise client mock)
// ---------------------------------------------------------------------------

/** One v2 SSE text part + execution end, optionally with a permission ask. */
function v2Events(options?: { askPermission?: boolean }) {
  const events: Array<{ type: string; data: unknown }> = [];
  if (options?.askPermission) {
    events.push({
      type: "permission.asked",
      data: { id: "req-1", sessionID: "sess-v2", action: "shell", resources: [] },
    });
  }
  events.push(
    {
      type: "session.text.ended",
      data: { sessionID: "sess-v2", assistantMessageID: "msg-1", ordinal: 0, text: "v2 says hi" },
    },
    { type: "session.execution.succeeded", data: { sessionID: "sess-v2" } },
  );
  return (async function* () {
    for (const event of events) yield event;
  })();
}

function makeV2Provider(fetchImpl?: FetchLike, password?: string): OpenCodeProvider {
  return new OpenCodeProvider({
    fetchImpl: fetchImpl ?? healthFetch(200, { v2: true }),
    ...(password !== undefined ? { password: async () => password } : {}),
  });
}

describe("OpenCodeProvider v2", () => {
  it("listModels reads model.list + provider.list via the v2 client", async () => {
    FAKE_V2.model.list.mockResolvedValue({
      location: { directory: "C:/repo" },
      data: [
        { providerID: "anthropic", id: "claude-sonnet-4-5", name: "Claude Sonnet 4.5" },
        { providerID: "opencode", id: "big-pickle", name: "Big Pickle" },
      ],
    });
    FAKE_V2.provider.list.mockResolvedValue({
      location: { directory: "C:/repo" },
      data: [{ id: "anthropic", name: "Anthropic" }],
    });
    const models = await makeV2Provider().listModels();
    expect(models).toEqual([
      {
        id: "anthropic/claude-sonnet-4-5",
        provider: "anthropic",
        label: "Claude Sonnet 4.5 (anthropic/claude-sonnet-4-5)",
      },
      { id: "opencode/big-pickle", provider: "opencode", label: "opencode/big-pickle" },
    ]);
    expect(OpenCodeV2.make).toHaveBeenCalledWith(
      expect.objectContaining({ baseUrl: "http://127.0.0.1:4096" }),
    );
    expect(FAKE_V2.model.list).toHaveBeenCalledTimes(1);
  });

  it("listModels still lists models when provider.list fails", async () => {
    FAKE_V2.model.list.mockResolvedValue({
      location: { directory: "C:/repo" },
      data: [{ providerID: "a", id: "m", name: "M" }],
    });
    FAKE_V2.provider.list.mockRejectedValue(new Error("slow"));
    const models = await makeV2Provider().listModels();
    expect(models).toEqual([{ id: "a/m", provider: "a", label: "a/m" }]);
  });

  it("re-reads an empty v2 model list until models arrive (t3 lazy catalog)", async () => {
    vi.useFakeTimers();
    try {
      FAKE_V2.model.list
        .mockResolvedValueOnce({ data: [] })
        .mockResolvedValueOnce({
          data: [{ providerID: "a", id: "m", name: "M" }],
        });
      FAKE_V2.provider.list.mockResolvedValue({ data: [] });
      const pending = makeV2Provider().listModels();
      await vi.advanceTimersByTimeAsync(V2_MODEL_LIST_RETRY_MS + 50);
      await expect(pending).resolves.toEqual([{ id: "a/m", provider: "a", label: "a/m" }]);
      expect(FAKE_V2.model.list).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the last non-empty v2 list when the catalog stays empty", async () => {
    vi.useFakeTimers();
    try {
      FAKE_V2.model.list.mockResolvedValue({
        data: [{ providerID: "a", id: "m", name: "M" }],
      });
      FAKE_V2.provider.list.mockResolvedValue({ data: [] });
      const provider = makeV2Provider();
      await expect(provider.listModels()).resolves.toEqual([
        { id: "a/m", provider: "a", label: "a/m" },
      ]);
      FAKE_V2.model.list.mockResolvedValue({ data: [] });
      const pending = provider.listModels();
      await vi.advanceTimersByTimeAsync(V2_MODEL_LIST_TIMEOUT_MS + 1_000);
      await expect(pending).resolves.toEqual([{ id: "a/m", provider: "a", label: "a/m" }]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("listModels maps v2 client errors to AiError", async () => {
    FAKE_V2.model.list.mockRejectedValue({ name: "UnauthorizedError" });
    const err = await makeV2Provider().listModels().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("unauthenticated");
  });

  it("generate prompts in a temp session and waits on the event stream", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockReturnValue(v2Events());

    const result = await makeV2Provider().generate({
      system: "sys",
      prompt: "hello",
      model: "anthropic/claude-sonnet-4-5",
      sessionKey: "repo-v2",
    });
    expect(result).toMatchObject({ text: "v2 says hi", backend: "opencode" });
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        title: SESSION_TITLE,
        model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
      }),
    );
    // system folds into the prompt text (v2 has no system field).
    expect(FAKE_V2.session.prompt).toHaveBeenCalledWith(
      expect.objectContaining({ sessionID: "sess-v2", text: "sys\n\nhello" }),
      expect.anything(),
    );
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
  });

  it("generate rejects permission asks and uses the server default model when unset", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.permission.reply.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockReturnValue(v2Events({ askPermission: true }));

    const result = await makeV2Provider().generate({ prompt: "hi" });
    expect(result.text).toBe("v2 says hi");
    expect(FAKE_V2.permission.reply).toHaveBeenCalledWith(
      expect.objectContaining({ decision: "reject" }),
    );
    const createArg = FAKE_V2.session.create.mock.calls[0][0];
    expect(createArg).not.toHaveProperty("model");
  });

  it("generate rejects malformed model slugs", async () => {
    const err = await makeV2Provider()
      .generate({ prompt: "hi", model: "no-slash" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("bad-response");
    expect((err as AiError).message).toContain("provider/model");
    expect(FAKE_V2.session.create).not.toHaveBeenCalled();
  });

  it("generate surfaces execution failures and cleans up the session", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockReturnValue(
      (async function* () {
        yield {
          type: "session.execution.failed",
          data: { sessionID: "sess-v2", error: { message: "no auth" } },
        };
      })(),
    );
    const err = await makeV2Provider()
      .generate({ prompt: "hi" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("bad-response");
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
  });

  it("generate maps session.create auth failures to unauthenticated", async () => {
    FAKE_V2.session.create.mockRejectedValue({ name: "UnauthorizedError" });
    const err = await makeV2Provider().generate({ prompt: "hi" }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("unauthenticated");
  });

  it("connection() returns the whole resolved server (base, built auth header, kind)", async () => {
    const conn = await makeV2Provider(healthFetch(200, { v2: true }), "pw").connection();
    expect(conn).toEqual({
      baseUrl: "http://127.0.0.1:4096",
      authHeader: `Basic ${btoa("opencode:pw")}`,
      serverKind: "v2",
    });
    // v1 servers carry no header when no password is configured.
    const v1 = await makeProvider(healthFetch(200)).connection();
    expect(v1).toEqual({
      baseUrl: "http://127.0.0.1:4096",
      authHeader: null,
      serverKind: "v1",
    });
    // Down: the AiError propagates (callers re-attempt per reconnection).
    await expect(
      makeV2Provider(healthFetch(0, { fail: true })).connection(),
    ).rejects.toBeInstanceOf(AiError);
  });

  it("managed mode prefers the generated 2.x password over the keyring", async () => {
    FAKE_V2.model.list.mockResolvedValue({ location: { directory: "x" }, data: [] });
    FAKE_V2.provider.list.mockResolvedValue({ location: { directory: "x" }, data: [] });
    const serve = serveMock({
      running: true,
      url: "http://127.0.0.1:51998",
      error: null,
      password: "managed-pw",
    });
    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve,
      password: async () => "keyring-pw",
      fetchImpl: healthFetch(200, { v2: true }),
    });
    const conn = await provider.connection();
    expect(conn).toEqual({
      baseUrl: "http://127.0.0.1:51998",
      authHeader: `Basic ${btoa("opencode:managed-pw")}`,
      serverKind: "v2",
    });
  });
});

// ---------------------------------------------------------------------------
// Provider-owned SSE liveness (subscribeLiveness)
// ---------------------------------------------------------------------------

/** An abort-aware SSE response: the stream errors when the signal fires
 * (what a real fetch's body does), so stop() surfaces as an ended stream. */
function sseResponse(frames: string[], signal?: AbortSignal | null): Response {
  const encoder = new TextEncoder();
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const frame of frames) controller.enqueue(encoder.encode(frame));
      signal?.addEventListener("abort", () =>
        controller.error(new DOMException("aborted", "AbortError")),
      );
    },
  });
  return new Response(stream, { status: 200 });
}

describe("OpenCodeProvider.subscribeLiveness", () => {
  it("streams a 1.x server at /event: handler(false) per event, handler(true) on stop", async () => {
    let call = 0;
    const urls: string[] = [];
    const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => {
      urls.push(String(input));
      call += 1;
      if (call <= 2) return jsonResponse(200, { healthy: true, version: "1.18.35" });
      return sseResponse(
        ['data: {"type":"session.updated","properties":{}}\n\n'],
        init?.signal,
      );
    }) as unknown as FetchLike;

    const signals: boolean[] = [];
    const provider = new OpenCodeProvider({ fetchImpl });
    const unsub = provider.subscribeLiveness((down) => signals.push(down));
    await vi.waitFor(() => expect(signals).toEqual([false]));
    // The path choice is the provider's: 1.x → /event.
    expect(urls[urls.length - 1]).toBe("http://127.0.0.1:4096/event");
    unsub();
    await vi.waitFor(() => expect(signals).toEqual([false, true]));
  });

  it("streams a 2.x server at /api/event and carries the built auth header", async () => {
    const inits: RequestInit[] = [];
    let call = 0;
    const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => {
      void input;
      inits.push(init ?? {});
      call += 1;
      if (call === 1) return jsonResponse(200, { version: "2.0.18", pid: 9 });
      return sseResponse(['data: {"type":"v2.event","data":{}}\n\n'], init?.signal);
    }) as unknown as FetchLike;

    const signals: boolean[] = [];
    const provider = new OpenCodeProvider({
      fetchImpl,
      password: async () => "sekrit",
    });
    const unsub = provider.subscribeLiveness((down) => signals.push(down));
    await vi.waitFor(() => expect(signals).toEqual([false]));
    // 2.x → /api/event, with the basic-auth header derived by the provider.
    expect(inits.length).toBe(2);
    expect(new Headers(inits[1].headers).get("Authorization")).toBe(
      `Basic ${btoa("opencode:sekrit")}`,
    );
    unsub();
  });

  it("reports down when the connection cannot be resolved (no stream fetch)", async () => {
    const fetchImpl = (async () => {
      throw new TypeError("fetch failed");
    }) as unknown as FetchLike;
    const signals: boolean[] = [];
    const provider = new OpenCodeProvider({ fetchImpl });
    const unsub = provider.subscribeLiveness((down) => signals.push(down));
    await vi.waitFor(() => expect(signals).toEqual([true]));
    unsub();
  });

  it("resolves the connection FRESH per attempt (restart-rotated password re-derived)", async () => {
    let registry = {
      running: true,
      url: "http://127.0.0.1:53001",
      error: null as string | null,
      password: "generated-one",
    };
    const serve = {
      status: vi.fn(async () => registry),
      start: vi.fn(async () => registry),
    };
    const streamAuth: string[] = [];
    let call = 0;
    const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => {
      void input;
      call += 1;
      if (call % 2 === 1) {
        // Probe /api/info → identifies a 2.x managed server.
        return jsonResponse(200, { version: "2.0.18", pid: 9 });
      }
      streamAuth.push(new Headers(init?.headers).get("Authorization") ?? "");
      return sseResponse([], init?.signal);
    }) as unknown as FetchLike;

    const provider = new OpenCodeProvider({
      resolve: () => "managed",
      managed: () => serve as never,
      fetchImpl,
    });

    const first = provider.subscribeLiveness(() => {});
    await vi.waitFor(() => expect(streamAuth.length).toBe(1));
    first();

    // Restart: new port + newly generated password in the serve registry.
    registry = {
      running: true,
      url: "http://127.0.0.1:53002",
      error: null,
      password: "generated-two",
    };
    const second = provider.subscribeLiveness(() => {});
    await vi.waitFor(() => expect(streamAuth.length).toBe(2));
    second();

    expect(streamAuth[0]).toBe(`Basic ${btoa("opencode:generated-one")}`);
    expect(streamAuth[1]).toBe(`Basic ${btoa("opencode:generated-two")}`);
  });
});

describe("OpenCodeProvider v2 generateStream (M13)", () => {
  function v2StreamEvents(parts: string[]) {
    const events: Array<{ type: string; data: unknown }> = parts.map((text, ordinal) => ({
      type: "session.text.ended",
      data: { sessionID: "sess-v2", assistantMessageID: "msg-1", ordinal, text },
    }));
    events.push({
      type: "session.execution.succeeded",
      // The REAL opencode `tokens` shape (sdk types.gen.d.ts): input/output
      // keys, not the AI SDK's inputTokens/… — usageFromSdk maps it.
      data: {
        sessionID: "sess-v2",
        usage: { input: 7, output: 3, reasoning: 0, cache: { read: 0, write: 0 } },
      },
    });
    return (async function* () {
      for (const event of events) yield event;
    })();
  }

  it("delivers one delta per session.text.ended part and reads usage", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockReturnValue(v2StreamEvents(["part one. ", "part two."]));

    const deltas: string[] = [];
    const result = await makeV2Provider().generateStream({ prompt: "hello" }, (d) => deltas.push(d));
    expect(deltas).toEqual(["part one. ", "part two."]);
    // Parts join with a newline in the final text (they are segments).
    expect(result).toMatchObject({
      text: "part one. \npart two.",
      backend: "opencode",
      usage: { inputTokens: 7, outputTokens: 3 },
    });
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
  });

  it("reports the requested model via onServing (default → null)", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockReturnValue(v2StreamEvents(["x"]));

    const serving: Array<[string, string | null]> = [];
    await makeV2Provider().generateStream(
      { prompt: "hi", onServing: (backend, model) => serving.push([backend, model]) },
      () => {},
    );
    // No explicit model → the server default serves → model is null.
    expect(serving).toEqual([["opencode", null]]);
  });

  it("falls back to one-shot generate for v1 (no generateStream capability loss)", async () => {
    // A 1.x server: the v1 client's blocking session.prompt answers once and
    // the provider surfaces the whole text as a single delta.
    FAKE_CLIENT.session.create.mockResolvedValue({ data: { id: "sess-1" } });
    FAKE_CLIENT.session.prompt.mockResolvedValue({
      data: { parts: [{ type: "text", text: "v1 whole answer" }] },
    });

    const deltas: string[] = [];
    const provider = new OpenCodeProvider({ fetchImpl: healthFetch(200) });
    const result = await provider.generateStream({ prompt: "hi" }, (d) => deltas.push(d));
    expect(deltas).toEqual(["v1 whole answer"]);
    expect(result.text).toBe("v1 whole answer");
  });
});

// ---------------------------------------------------------------------------
// Agentic runs (chunk 1): policy-injected sessions + the approval/budget
// controller wired into the shared v2 execution loop.
// ---------------------------------------------------------------------------

/** A pushable v2 event stream (tests drive the run's timeline). */
function v2EventQueue() {
  const queued: Array<{ type: string; data: unknown }> = [];
  const waiters: Array<{ resolve: () => void; reject: (err: Error) => void }> = [];
  let closed = false;
  const wake = (): void => waiters.splice(0).forEach((waiter) => waiter.resolve());
  const fail = (err: Error): void => waiters.splice(0).forEach((waiter) => waiter.reject(err));
  return {
    push(type: string, data: unknown): void {
      queued.push({ type, data });
      wake();
    },
    close(): void {
      closed = true;
      wake();
    },
    /**
     * The real client's stream throws when its signal aborts — mirror that
     * per generator, so an aborted first attempt cannot consume the
     * retry's events (each attempt subscribes afresh).
     */
    stream(signal?: AbortSignal): AsyncGenerator<{ type: string; data: unknown }> {
      return (async function* () {
        const onAbort = (): void => fail(new Error("aborted"));
        signal?.addEventListener("abort", onAbort, { once: true });
        try {
          for (;;) {
            const next = queued.shift();
            if (next !== undefined) {
              yield next;
              continue;
            }
            if (closed) return;
            await new Promise<void>((resolve, reject) => waiters.push({ resolve, reject }));
          }
        } finally {
          signal?.removeEventListener("abort", onAbort);
        }
      })();
    },
  };
}

describe("OpenCodeProvider.runAgentic (chunk 1)", () => {
  /** Default mocks for a run that ends via `execution.succeeded`. */
  function setupAgentic(sessionID = "sess-v2"): ReturnType<typeof v2EventQueue> {
    FAKE_V2.session.create.mockResolvedValue({ id: sessionID });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.session.interrupt.mockResolvedValue(undefined);
    FAKE_V2.permission.reply.mockResolvedValue(undefined);
    FAKE_V2.session.switchModel.mockResolvedValue(undefined);
    FAKE_V2.session.switchAgent.mockResolvedValue(undefined);
    FAKE_V2.session.update.mockResolvedValue(undefined);
    FAKE_V2.permission.saved.list.mockResolvedValue([]);
    const queue = v2EventQueue();
    // Each attempt subscribes afresh; the generator dies with its signal
    // so an aborted first attempt cannot consume the retry's events.
    FAKE_V2.event.subscribe.mockImplementation(({ signal }: { signal?: AbortSignal }) =>
      queue.stream(signal),
    );
    return queue;
  }

  /**
   * Starts a run and hands back a promise for its controller (resolved
   * from `onController`, which fires mid-run — after session.create, but
   * on pure microtasks, so plain awaits reach it even under fake timers).
   */
  function startRun(
    options?: Partial<Parameters<OpenCodeProvider["runAgentic"]>[0]>,
  ): {
    done: ReturnType<OpenCodeProvider["runAgentic"]>;
    controllerReady: Promise<AgenticRunController>;
  } {
    let resolveController: (controller: AgenticRunController) => void = () => {};
    const controllerReady = new Promise<AgenticRunController>((resolve) => {
      resolveController = resolve;
    });
    const done = makeV2Provider().runAgentic({
      prompt: "explore the repo",
      onController: resolveController,
      ...options,
    });
    return { done, controllerReady };
  }

  it("creates the session with the tool policy and keeps single-shot neutered", async () => {
    const queue = setupAgentic();
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "done",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    const { done, controllerReady } = startRun();
    await controllerReady;
    const result = await done;

    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        title: SESSION_TITLE,
        agent: "build",
        permissions: sessionRules(),
      }),
    );
    expect(result.text).toBe("done");
    expect(result.budgetStopped).toBe(false);
    expect(result.budgetReason).toBeNull();
    expect(result.sessionID).toBe("sess-v2");
    expect(result.approvals).toMatchObject({ asked: 0, autoRejected: 0 });
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
    // The run is over: nothing pending, no timers left in the controller.
    expect(result.controller.pending).toEqual([]);

    // Single-shot stays neutered: the one-shot path still sends the
    // ask-everything permission wall and rejects asks inline.
    FAKE_V2.session.create.mockClear();
    FAKE_V2.permission.reply.mockClear();
    FAKE_V2.event.subscribe.mockReturnValue(v2Events({ askPermission: true }));
    await makeV2Provider().generate({ prompt: "hi" });
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({ permissions: [{ action: "*", resource: "*", effect: "ask" }] }),
    );
    expect(FAKE_V2.permission.reply).toHaveBeenCalledWith(
      expect.objectContaining({
        decision: "reject",
        message: "Tools are not available while generating text.",
      }),
    );
  });

  it("forwards permission asks to the controller and applies the user's decision", async () => {
    const queue = setupAgentic();
    const { done, controllerReady } = startRun();
    const controller = await controllerReady;

    queue.push("permission.asked", {
      id: "req-1",
      sessionID: "sess-v2",
      action: "shell",
      resources: ["npm test"],
    });
    await vi.waitFor(() => expect(controller.pending).toHaveLength(1));
    expect(controller.pending[0]).toMatchObject({ requestID: "req-1", action: "shell" });

    await controller.respond("req-1", "once", "go ahead");
    expect(FAKE_V2.permission.reply).toHaveBeenCalledWith({
      sessionID: "sess-v2",
      requestID: "req-1",
      decision: "once",
      message: "go ahead",
    });

    queue.push("session.tool.called", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      id: "t1",
      input: { command: "npm test" },
      executed: true,
    });
    queue.push("session.tool.success", { sessionID: "sess-v2", id: "t1" });
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "tests pass",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });

    const result = await done;
    expect(result.text).toBe("tests pass");
    expect(result.steps).toEqual([
      {
        id: "t1",
        input: { command: "npm test" },
        executed: true,
        status: "ok",
        at: expect.any(Number),
        name: null,
        inputText: "",
        outputTail: "",
        sessionID: null,
      },
    ]);
    expect(result.approvals).toMatchObject({ asked: 1, approved: 1, autoRejected: 0 });
    expect(result.budgetStopped).toBe(false);
    expect(FAKE_V2.session.interrupt).not.toHaveBeenCalled();
  });

  it("surfaces even a git push ask to the user (no app-side deny list)", async () => {
    const queue = setupAgentic();
    const { done, controllerReady } = startRun();
    const controller = await controllerReady;

    queue.push("permission.asked", {
      id: "req-push",
      sessionID: "sess-v2",
      action: "shell",
      resources: ["git push --force origin main"],
    });
    await vi.waitFor(() => expect(controller.pending).toHaveLength(1));
    expect(FAKE_V2.permission.reply).not.toHaveBeenCalled();

    await controller.respond("req-push", "reject", "no pushes");
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "cannot push",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });

    const result = await done;
    expect(FAKE_V2.permission.reply).toHaveBeenCalledWith({
      sessionID: "sess-v2",
      requestID: "req-push",
      decision: "reject",
      message: "no pushes",
    });
    expect(controller.pending).toEqual([]);
    expect(result.approvals).toMatchObject({ asked: 1, autoRejected: 0, rejected: 1, approved: 0 });
    expect(result.text).toBe("cannot push");
  });

  it("reused sessions switch agent and update rules only when they changed", async () => {
    const queue = setupAgentic();
    // First run creates + keeps the session under approval-required.
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, text: "one",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    const first = startRun({ keepSession: true });
    await first.controllerReady;
    await first.done;
    expect(FAKE_V2.session.switchAgent).not.toHaveBeenCalled();
    expect(FAKE_V2.session.update).not.toHaveBeenCalled();
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled();

    // Second run REUSES the session: agent switches, rules unchanged
    // (same provider instance? no — startRun builds a new provider per
    // run, so applied-rules state is fresh and the update fires once).
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m2", ordinal: 0, text: "two",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    const second = startRun({ sessionID: "sess-v2", runtimeMode: "auto-accept-edits" });
    await second.controllerReady;
    const secondResult = await second.done;
    expect(secondResult.text).toBe("two");
    expect(FAKE_V2.session.switchAgent).toHaveBeenCalledWith({
      sessionID: "sess-v2",
      agent: "build",
    });
    expect(FAKE_V2.session.update).toHaveBeenCalledWith({
      sessionID: "sess-v2",
      permissions: sessionRules({ runtimeMode: "auto-accept-edits" }),
    });
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled();
  });

  it("full-access creates with the allow-all rules; plan names the plan agent", async () => {
    const queue = setupAgentic();
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, text: "x",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    const full = startRun({ runtimeMode: "full-access" });
    await full.controllerReady;
    await full.done;
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "build",
        permissions: sessionRules({ runtimeMode: "full-access" }),
      }),
    );

    FAKE_V2.session.create.mockClear();
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m2", ordinal: 0, text: "y",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    const plan = startRun({ plan: true });
    await plan.controllerReady;
    await plan.done;
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "plan",
        permissions: sessionRules({ plan: true }),
      }),
    );
  });

  it("preserves the agent's own path rules in the session rules", async () => {
    const queue = setupAgentic();
    FAKE_V2.agent.list.mockResolvedValue({
      data: [
        {
          id: "build",
          name: "build",
          permissions: [
            { action: "*", resource: "*", effect: "allow" },
            { action: "edit", resource: "docs/**", effect: "allow" },
            { action: "shell", resource: "*", effect: "ask" },
          ],
        },
      ],
    });
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, text: "x",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    const run = startRun();
    await run.controllerReady;
    await run.done;
    expect(FAKE_V2.agent.list).toHaveBeenCalledWith(undefined);
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        permissions: sessionRules({
          agentPaths: [{ action: "edit", resource: "docs/**", effect: "allow" }],
        }),
      }),
    );
  });

  it("streams progress events into the controller and the result snapshot", async () => {
    const queue = setupAgentic();
    const { done, controllerReady } = startRun();
    const controller = await controllerReady;

    queue.push("session.step.started", {
      sessionID: "sess-v2", assistantMessageID: "m1", agent: "build",
    });
    queue.push("session.reasoning.delta", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, delta: "think",
    });
    queue.push("session.tool.input.started", {
      sessionID: "sess-v2", assistantMessageID: "m1", id: "t1", name: "bash",
    });
    queue.push("session.tool.input.delta", {
      sessionID: "sess-v2", assistantMessageID: "m1", id: "t1", delta: '{"command":"ls"}',
    });
    queue.push("session.tool.called", {
      sessionID: "sess-v2", assistantMessageID: "m1", id: "t1",
      input: { command: "ls" }, executed: true,
    });
    queue.push("session.tool.progress", {
      sessionID: "sess-v2", assistantMessageID: "m1", id: "t1",
      metadata: { output: "listing…" },
    });
    queue.push("session.usage.updated", {
      sessionID: "sess-v2", cost: 0.01, tokens: { input: 100, output: 40, reasoning: 0, cache: { read: 0, write: 0 } },
    });
    queue.push("session.retry.scheduled", {
      sessionID: "sess-v2", assistantMessageID: "m1", attempt: 1, at: 999_999,
      error: { type: "x", message: "rate limited" },
    });
    queue.push("session.text.delta", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, delta: "par",
    });
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, text: "partial",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });

    const result = await done;
    expect(controller.reasoningParts[0]?.text).toBe("think");
    expect(controller.liveUsage).toMatchObject({ inputTokens: 100, outputTokens: 40 });
    // The retry was scheduled, then the resumed text delta cleared it.
    expect(controller.retry).toBeNull();
    expect(result.usage).toMatchObject({ inputTokens: 100, outputTokens: 40 });
    expect(result.progress.steps).toEqual([
      expect.objectContaining({ id: "t1", tool: "bash", outputTail: "listing…", status: "called" }),
    ]);
    expect(result.progress.reasoning).toBe("think");
    expect(result.progress.stepCount).toBe(1);
    expect(result.progress.retries).toBe(1);
  });

  it("child-session events feed the transcript prefixed and never settle the run", async () => {
    const queue = setupAgentic();
    const { done, controllerReady } = startRun();
    const controller = await controllerReady;

    queue.push("session.created", {
      sessionID: "child-1", parentID: "sess-v2", projectID: "p", slug: "c", version: "2",
    });
    queue.push("session.tool.called", {
      sessionID: "child-1", assistantMessageID: "cm1", id: "ct1",
      input: { command: "child ls" }, executed: true,
    });
    queue.push("session.execution.succeeded", { sessionID: "child-1" });
    queue.push("session.text.ended", {
      sessionID: "sess-v2", assistantMessageID: "m1", ordinal: 0, text: "root answer",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });

    const result = await done;
    expect(result.text).toBe("root answer");
    expect(result.steps).toEqual([
      expect.objectContaining({ id: "ct1", sessionID: "child-1" }),
    ]);
    expect(result.progress.steps[0]?.sessionID).toBe("child-1");
    expect(controller.steps).toHaveLength(1);
  });

  it("stops at the tool-call cap: interrupts and settles budget-stopped with partial text", async () => {
    const queue = setupAgentic();
    const { done, controllerReady } = startRun({ budget: { maxToolCalls: 2 } });
    const controller = await controllerReady;

    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "partial findings",
    });
    queue.push("session.tool.called", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      id: "t1",
      input: {},
      executed: true,
    });
    queue.push("session.tool.called", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      id: "t2",
      input: {},
      executed: true,
    });
    await vi.waitFor(() => expect(controller.budgetStopped).toBe(true));
    expect(FAKE_V2.session.interrupt).toHaveBeenCalledWith({ sessionID: "sess-v2" });

    // The server confirms the interrupt: the run settles, partial text kept.
    queue.push("session.execution.interrupted", { sessionID: "sess-v2" });
    const result = await done;
    expect(result.budgetStopped).toBe(true);
    expect(result.budgetReason).toBe("tool-calls");
    expect(result.text).toBe("partial findings");
    expect(result.steps).toHaveLength(2);
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
  });

  it("stops at the wall-clock cap (fake timers) and keeps the partial text", async () => {
    vi.useFakeTimers();
    try {
      const queue = setupAgentic();
      const { done, controllerReady } = startRun({ budget: { maxWallClockMs: 1_000 } });
      const controller = await controllerReady;

      queue.push("session.text.ended", {
        sessionID: "sess-v2",
        assistantMessageID: "m1",
        ordinal: 0,
        text: "so far",
      });
      await vi.advanceTimersByTimeAsync(1_000);
      expect(controller.budgetStopped).toBe(true);
      expect(FAKE_V2.session.interrupt).toHaveBeenCalledWith({ sessionID: "sess-v2" });

      queue.push("session.execution.interrupted", { sessionID: "sess-v2" });
      const result = await done;
      expect(result.budgetStopped).toBe(true);
      expect(result.budgetReason).toBe("wall-clock");
      expect(result.text).toBe("so far");
    } finally {
      vi.useRealTimers();
    }
  });

  it("falls back to the configured budget for unset per-run fields", async () => {
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.session.interrupt.mockResolvedValue(undefined);
    FAKE_V2.permission.reply.mockResolvedValue(undefined);
    const queue = v2EventQueue();
    FAKE_V2.event.subscribe.mockReturnValue(queue.stream());

    const provider = new OpenCodeProvider({
      fetchImpl: healthFetch(200, { v2: true }),
      agenticBudget: () => ({ maxWallClockMs: 60_000, maxToolCalls: 3 }),
    });
    let resolveController: (controller: AgenticRunController) => void = () => {};
    const controllerReady = new Promise<AgenticRunController>((resolve) => {
      resolveController = resolve;
    });
    const done = provider.runAgentic({
      prompt: "hi",
      onController: resolveController,
      // Only the tool-call cap is overridden per run; the wall clock comes
      // from the configured budget, not the types.ts default.
      budget: { maxToolCalls: 2 },
    });
    const controller = await controllerReady;
    expect(controller.budget).toEqual({ maxWallClockMs: 60_000, maxToolCalls: 2 });

    for (let i = 0; i < 2; i++) {
      queue.push("session.tool.called", {
        sessionID: "sess-v2",
        assistantMessageID: "m1",
        id: `t${i}`,
        input: {},
        executed: true,
      });
    }
    queue.push("session.execution.interrupted", { sessionID: "sess-v2" });
    const result = await done;
    expect(result.budgetReason).toBe("tool-calls");
  });

  it("rejects agentic runs against a 1.x server", async () => {
    const err = await new OpenCodeProvider({ fetchImpl: healthFetch(200) })
      .runAgentic({ prompt: "hi" })
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("unavailable");
    expect((err as AiError).message).toContain("2.x");
  });

  it("reports the resolved model via onServing (null for the server default)", async () => {
    const queue = setupAgentic();
    const serving: Array<[string, string | null]> = [];
    const { done, controllerReady } = startRun({
      model: "anthropic/claude-sonnet-4-5",
      onServing: (backend, model) => serving.push([backend, model]),
    });
    await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "x",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    await done;
    expect(serving).toEqual([["opencode", "anthropic/claude-sonnet-4-5"]]);

    const queue2 = setupAgentic();
    const serving2: Array<[string, string | null]> = [];
    const { done: done2, controllerReady: ready2 } = startRun({
      onServing: (backend, model) => serving2.push([backend, model]),
    });
    await ready2;
    queue2.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "y",
    });
    queue2.push("session.execution.succeeded", { sessionID: "sess-v2" });
    await done2;
    expect(serving2).toEqual([["opencode", null]]);
  });

  it("fires the session interrupt when the run's signal aborts (user cancel)", async () => {
    // The real client's event stream throws when its abort signal fires;
    // mirror that here so the abort path (not a stream end) is exercised.
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-v2" });
    FAKE_V2.session.prompt.mockResolvedValue({ id: "msg-1" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.session.interrupt.mockResolvedValue(undefined);
    FAKE_V2.permission.reply.mockResolvedValue(undefined);
    FAKE_V2.event.subscribe.mockImplementationOnce(({ signal }: { signal?: AbortSignal }) => {
      return (async function* () {
        await new Promise((_resolve, reject) => {
          signal?.addEventListener("abort", () => reject(new Error("aborted")), { once: true });
        });
      })();
    });

    const abort = new AbortController();
    let resolveController: (controller: AgenticRunController) => void = () => {};
    const controllerReady = new Promise<AgenticRunController>((resolve) => {
      resolveController = resolve;
    });
    const done = makeV2Provider().runAgentic({
      prompt: "explore",
      signal: abort.signal,
      onController: resolveController,
    });
    await controllerReady;
    abort.abort();

    await expect(done).rejects.toMatchObject({ kind: "cancelled" });
    // The cancel fired the server-side interrupt, then cleaned the session up.
    expect(FAKE_V2.session.interrupt).toHaveBeenCalledWith({ sessionID: "sess-v2" });
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
  });

  it("ignores events from another session (no cross-run leakage)", async () => {
    const queue = setupAgentic();
    const { done, controllerReady } = startRun();
    const controller = await controllerReady;

    // A foreign session's ask (deny-shaped: would be auto-rejected if it
    // ever reached this run's controller) and tool call.
    queue.push("permission.asked", {
      id: "req-foreign",
      sessionID: "sess-other",
      action: "shell",
      resources: ["git push origin main"],
    });
    queue.push("session.tool.called", {
      sessionID: "sess-other",
      assistantMessageID: "m1",
      id: "t-foreign",
      input: { command: "git push" },
      executed: true,
    });
    // This run's own ask and completion.
    queue.push("permission.asked", {
      id: "req-ours",
      sessionID: "sess-v2",
      action: "shell",
      resources: ["npm test"],
    });
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "ok",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });

    const result = await done;
    // Only the run's own session's events were dispatched.
    expect(result.approvals).toMatchObject({ asked: 1, autoRejected: 0 });
    expect(result.steps).toEqual([]);
    expect(FAKE_V2.permission.reply.mock.calls.every((call) => call[0].requestID !== "req-foreign")).toBe(
      true,
    );
    // The run's own ask was queued (and rejected again at disposal).
    expect(controller.pending).toEqual([]);
    expect(FAKE_V2.permission.reply).toHaveBeenCalledWith({
      sessionID: "sess-v2",
      requestID: "req-ours",
      decision: "reject",
      message: AGENTIC_ENDED_MESSAGE,
    });
  });
  it("reuses a bound session (no create/remove) and returns the same id", async () => {
    const queue = setupAgentic("sess-bound");
    const { done, controllerReady } = startRun({ sessionID: "sess-bound" });
    const controller = await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-bound",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "reused",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-bound" });
    const result = await done;

    expect(FAKE_V2.session.create).not.toHaveBeenCalled();
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled(); // the session stays alive
    expect(result.sessionID).toBe("sess-bound");
    expect(result.text).toBe("reused");
    expect(controller.sessionID).toBe("sess-bound");
    // The prompt went to the bound session.
    expect(FAKE_V2.session.prompt).toHaveBeenCalledWith(
      expect.objectContaining({ sessionID: "sess-bound" }),
      expect.anything(),
    );
  });

  it("switches a reused session's model before prompting (picker mid-thread)", async () => {
    const queue = setupAgentic("sess-bound");
    const { done, controllerReady } = startRun({
      sessionID: "sess-bound",
      model: "anthropic/claude-opus-4",
    });
    await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-bound",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "switched",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-bound" });
    await done;

    expect(FAKE_V2.session.switchModel).toHaveBeenCalledTimes(1);
    expect(FAKE_V2.session.switchModel).toHaveBeenCalledWith({
      sessionID: "sess-bound",
      model: { providerID: "anthropic", id: "claude-opus-4" },
    });
    expect(FAKE_V2.session.prompt).toHaveBeenCalledWith(
      expect.objectContaining({ sessionID: "sess-bound" }),
      expect.anything(),
    );

    // Throwaway runs do NOT switch — the model rides session.create.
    FAKE_V2.session.switchModel.mockClear();
    FAKE_V2.session.create.mockClear();
    FAKE_V2.session.prompt.mockClear();
    const queue2 = setupAgentic();
    const { done: done2, controllerReady: ready2 } = startRun({
      model: "anthropic/claude-opus-4",
    });
    await ready2;
    queue2.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "x",
    });
    queue2.push("session.execution.succeeded", { sessionID: "sess-v2" });
    await done2;
    expect(FAKE_V2.session.switchModel).not.toHaveBeenCalled();
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        model: { providerID: "anthropic", id: "claude-opus-4" },
      }),
    );
  });

  it("folds the system only into sessions the run creates", async () => {
    // Throwaway: the fresh session has no memory — fold.
    const queue = setupAgentic();
    const { done, controllerReady } = startRun({ system: "ADVISORY CONTRACT" });
    await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "x",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    await done;
    expect(FAKE_V2.session.prompt).toHaveBeenCalledWith(
      expect.objectContaining({ text: expect.stringContaining("ADVISORY CONTRACT") }),
      expect.anything(),
    );

    // Reused: the session remembers the system from its first turn — user
    // text only, and the transcript window is never re-sent.
    const queue2 = setupAgentic("sess-bound");
    const { done: done2, controllerReady: ready2 } = startRun({
      sessionID: "sess-bound",
      system: "ADVISORY CONTRACT",
    });
    await ready2;
    queue2.push("session.text.ended", {
      sessionID: "sess-bound",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "y",
    });
    queue2.push("session.execution.succeeded", { sessionID: "sess-bound" });
    await done2;
    expect(FAKE_V2.session.prompt).toHaveBeenCalledWith(
      expect.objectContaining({ text: "explore the repo" }),
      expect.anything(),
    );
  });

  it("re-creates a lost session and retries once (new id reported, kept alive)", async () => {
    const queue = setupAgentic("sess-gone");
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-new" });
    FAKE_V2.session.prompt
      .mockRejectedValueOnce({ name: "SessionNotFoundError" })
      .mockResolvedValue({ id: "msg-1" });
    const { done, controllerReady } = startRun({ sessionID: "sess-gone", system: "ADVISORY" });
    const controller = await controllerReady;
    // The retry consumes the same queue — push its events only after the
    // second prompt call is in flight.
    await vi.waitFor(() => expect(FAKE_V2.session.prompt).toHaveBeenCalledTimes(2));
    queue.push("session.text.ended", {
      sessionID: "sess-new",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "fresh",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-new" });
    const result = await done;

    // Exactly one re-create; the retry prompted into the NEW session with
    // the system folded (a fresh session has no memory); the session is
    // persistent, so nothing was removed.
    expect(FAKE_V2.session.create).toHaveBeenCalledTimes(1);
    expect(FAKE_V2.session.prompt).toHaveBeenCalledTimes(2);
    expect(FAKE_V2.session.prompt).toHaveBeenLastCalledWith(
      expect.objectContaining({ sessionID: "sess-new", text: expect.stringContaining("ADVISORY") }),
      expect.anything(),
    );
    expect(result.sessionID).toBe("sess-new");
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled();
    // L8: the controller late-binds to the replacement session (its
    // reply/interrupt closures target the new id from here on).
    expect(controller.sessionID).toBe("sess-new");
  });

  it("does not retry non-session-lost prompt failures", async () => {
    const queue = setupAgentic("sess-bound");
    FAKE_V2.session.prompt.mockRejectedValue({ name: "ProviderAuthError" });
    const err = await startRun({ sessionID: "sess-bound" }).done.catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("bad-response");
    expect(FAKE_V2.session.create).not.toHaveBeenCalled();
  });

  it("deleteAgenticSession removes the server session (thread deletion)", async () => {
    setupAgentic("sess-bound");
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    await makeV2Provider().deleteAgenticSession("sess-bound");
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-bound" });
  });
  it("keepSession creates-and-keeps: first message binds a LIVE session", async () => {
    const queue = setupAgentic("sess-fresh");
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    const { done, controllerReady } = startRun({ keepSession: true, system: "ADVISORY" });
    await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-fresh",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "first",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-fresh" });
    const result = await done;

    expect(result.sessionID).toBe("sess-fresh");
    // HIGH 1: the first message's session is NOT removed — the caller
    // binds a live session, not a tombstone.
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled();

    // Turn 2 reuses the bound id: prompts into it, no 404, no re-create.
    FAKE_V2.session.create.mockClear();
    FAKE_V2.session.prompt.mockClear();
    const queue2 = setupAgentic("sess-fresh");
    const { done: done2, controllerReady: ready2 } = startRun({
      sessionID: "sess-fresh",
    });
    await ready2;
    queue2.push("session.text.ended", {
      sessionID: "sess-fresh",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "second",
    });
    queue2.push("session.execution.succeeded", { sessionID: "sess-fresh" });
    const result2 = await done2;
    expect(FAKE_V2.session.create).not.toHaveBeenCalled();
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled();
    expect(result2.sessionID).toBe("sess-fresh");
    expect(FAKE_V2.session.prompt).toHaveBeenLastCalledWith(
      expect.objectContaining({ sessionID: "sess-fresh" }),
      expect.anything(),
    );
  });

  it("keepSession is implied by sessionID; neither flag = throwaway", async () => {
    // Throwaway (chunk 4's per-invocation path): create + remove.
    const queue = setupAgentic();
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    const { done, controllerReady } = startRun({});
    await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-v2",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "x",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-v2" });
    await done;
    expect(FAKE_V2.session.create).toHaveBeenCalledTimes(1);
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-v2" });
  });

  it("a ModelNotFoundError-class prompt failure fails honestly (no re-create)", async () => {
    const queue = setupAgentic("sess-bound");
    FAKE_V2.session.prompt.mockRejectedValue({
      name: "ModelNotFoundError",
      data: { message: "model anthropic/nope not found" },
    });
    const err = await startRun({ sessionID: "sess-bound" }).done.catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect((err as AiError).kind).toBe("bad-response");
    // HIGH 2: a "not found" that is NOT the session must not re-create
    // (which would orphan the bound history and duplicate the task).
    expect(FAKE_V2.session.create).not.toHaveBeenCalled();
  });

  it("the message fallback for session-lost must also name the session id", async () => {
    const queue = setupAgentic("sess-gone");
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-new" });
    FAKE_V2.session.prompt
      .mockRejectedValueOnce({ message: "session sess-gone not found" })
      .mockResolvedValue({ id: "msg-1" });
    const { done, controllerReady } = startRun({ sessionID: "sess-gone" });
    await controllerReady;
    await vi.waitFor(() => expect(FAKE_V2.session.prompt).toHaveBeenCalledTimes(2));
    queue.push("session.text.ended", {
      sessionID: "sess-new",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "fresh",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-new" });
    const result = await done;
    expect(FAKE_V2.session.create).toHaveBeenCalledTimes(1);
    expect(result.sessionID).toBe("sess-new");

    // A "not found" WITHOUT the session id is not a lost session.
    FAKE_V2.session.create.mockClear();
    const queue2 = setupAgentic("sess-bound");
    FAKE_V2.session.prompt.mockRejectedValue({ message: "API key not found" });
    const err = await startRun({ sessionID: "sess-bound" }).done.catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    expect(FAKE_V2.session.create).not.toHaveBeenCalled();
  });

  it("a stale binding fails the switch into recreate-with-model (retry boundary)", async () => {
    const queue = setupAgentic("sess-gone");
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-new" });
    FAKE_V2.session.switchModel.mockRejectedValue({ name: "SessionNotFoundError" });
    const { done, controllerReady } = startRun({
      sessionID: "sess-gone",
      model: "anthropic/claude-opus-4",
    });
    await controllerReady;
    queue.push("session.text.ended", {
      sessionID: "sess-new",
      assistantMessageID: "m1",
      ordinal: 0,
      text: "ok",
    });
    queue.push("session.execution.succeeded", { sessionID: "sess-new" });
    const result = await done;

    // MEDIUM 3: the switch failure is INSIDE the retry boundary — the run
    // re-created the session with the model at create and succeeded.
    expect(FAKE_V2.session.create).toHaveBeenCalledTimes(1);
    expect(FAKE_V2.session.create).toHaveBeenCalledWith(
      expect.objectContaining({
        model: { providerID: "anthropic", id: "claude-opus-4" },
      }),
    );
    expect(FAKE_V2.session.switchModel).toHaveBeenCalledTimes(1);
    expect(FAKE_V2.session.prompt).toHaveBeenCalledWith(
      expect.objectContaining({ sessionID: "sess-new" }),
      expect.anything(),
    );
    expect(result.sessionID).toBe("sess-new");
    expect(FAKE_V2.session.remove).not.toHaveBeenCalled();
  });

  it("a failed retry run tears down the session it created (no leak)", async () => {
    const queue = setupAgentic("sess-gone");
    FAKE_V2.session.create.mockResolvedValue({ id: "sess-new" });
    FAKE_V2.session.remove.mockResolvedValue(undefined);
    FAKE_V2.session.prompt
      .mockRejectedValueOnce({ name: "SessionNotFoundError" })
      .mockRejectedValue({ name: "ProviderAuthError" });
    const err = await startRun({ sessionID: "sess-gone" }).done.catch((e: unknown) => e);
    expect(err).toBeInstanceOf(AiError);
    // L7: the retry-created session is torn down — nothing will bind it.
    expect(FAKE_V2.session.remove).toHaveBeenCalledWith({ sessionID: "sess-new" });
  });
});

describe("OpenCodeProvider saved allow rules (chunk 5)", () => {
  it("listSavedPermissions maps the typed saved.list reply (v2)", async () => {
    FAKE_V2.permission.saved.list.mockResolvedValue([
      {
        id: "rule-1",
        projectID: "proj",
        action: "shell",
        resource: "npm test *",
        time: { created: 1, updated: 2 },
      },
      {
        id: "rule-2",
        projectID: "proj",
        action: "edit",
        resource: "src/*",
        time: { created: 3, updated: 4 },
      },
    ]);
    const rules = await makeV2Provider().listSavedPermissions();
    // projectID is surfaced (no client-side project filter — the server
    // resolves projects from the session directory; foreign rules stay
    // visible in the settings surface).
    expect(rules).toEqual([
      { id: "rule-1", projectID: "proj", action: "shell", resource: "npm test *" },
      { id: "rule-2", projectID: "proj", action: "edit", resource: "src/*" },
    ]);
    expect(FAKE_V2.permission.saved.list).toHaveBeenCalledWith({});
  });

  it("deleteSavedPermission removes by id (v2)", async () => {
    FAKE_V2.permission.saved.remove.mockResolvedValue(undefined);
    await makeV2Provider().deleteSavedPermission("rule-1");
    expect(FAKE_V2.permission.saved.remove).toHaveBeenCalledWith({ id: "rule-1" });
  });

  it("non-v2 servers list nothing (the settings section shows its quiet note)", async () => {
    FAKE_CLIENT.session.create.mockResolvedValue({ data: { id: "sess-1" } });
    const rules = await new OpenCodeProvider({ fetchImpl: healthFetch(200) }).listSavedPermissions();
    expect(rules).toEqual([]);
  });
});
