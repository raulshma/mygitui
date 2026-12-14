/**
 * Agentic-run session rules (ADR 0001 amendment — T3 parity).
 *
 * The transport stays native opencode v2 (`@opencode/client` HTTP RPC +
 * SSE against `opencode serve`, managed or attach) — explicitly NOT
 * ACP. What changed is how permissions are shaped: instead of an
 * app-owned ceiling (`buildToolPolicy`, removed), runs name an
 * opencode agent ("build", or "plan" in plan mode) and hand the server
 * a T3-style rule list built from the chat runtime mode:
 *
 *   - full-access → a single `{*, *, allow}`;
 *   - otherwise read/glob/grep re-allow (after the catch-all, so the
 *     agent's read baseline survives), shell asks, edit asks
 *     (auto-allowed in auto-accept-edits), external_directory asks
 *     (auto-allowed for configured extra roots); a plan interaction
 *     denies edit;
 *   - then the server's saved "always" grants;
 *   - then the named agent's own path rules, preserved verbatim
 *     ({@link agentPathRules}) so a user's opencode agent config keeps
 *     working — appended AFTER the base asks because the server keeps
 *     the LAST match across agent+session rules.
 *
 * The rule list opens with a `{*, *, ask}` catch-all (except in
 * full-access): session rules concatenate AFTER the agent's own rules
 * and the default "build" agent opens with `{action:"*", resource:"*",
 * effect:"allow"}`, so without the catch-all every unlisted action
 * (MCP tools as `<server>_<tool>`, `todowrite`, `execute`, …) would
 * replay as allow. Approval cards gate from here — there is no
 * app-side deny duplicate anymore; a `git push` or a redirect asks
 * like everything else and the user decides.
 *
 * Pure, no store, no IO — the provider (`opencode.ts`) gathers saved
 * grants and agent paths and hands them in.
 */

import type { AiRuntimeMode } from "./types";

/** One opencode session permission rule (v2 `session.create` shape). */
export interface SessionPermissionRule {
  /** Tool action: read, edit, glob, grep, shell, … (or `<server>_<tool>`). */
  action: string;
  /** Resource pattern the action applies to (path, shell command, `*`). */
  resource: string;
  /** `allow` auto-runs, `ask` forwards to the user, `deny` refuses. */
  effect: "allow" | "ask" | "deny";
}

/** The opencode agent an agentic turn names (`session.switchAgent`). */
export function agentFor(plan: boolean | undefined): string {
  return plan === true ? "plan" : "build";
}

/** Options for {@link sessionRules}. */
export interface SessionRulesOptions {
  /** Chat runtime mode; absent = approval-required. */
  runtimeMode?: AiRuntimeMode;
  /** Plan interaction: the agent is "plan" and edits deny outright. */
  plan?: boolean;
  /** Saved "always" allow rules (server-side, project-scoped). */
  grants?: readonly SessionPermissionRule[];
  /**
   * The named agent's preserved path rules (see {@link agentPathRules});
   * appended after the base asks so the user's own agent config wins.
   */
  agentPaths?: readonly SessionPermissionRule[];
  /**
   * Extra roots auto-allowed for `external_directory` (the user
   * configured them as trusted workspaces).
   */
  extraRoots?: readonly string[];
}

/**
 * Builds the session permission rules for one agentic run, in
 * last-match-wins order:
 *   1. `{*, *, ask}` catch-all (out-votes the build agent's `*` allow
 *      for unlisted actions) — or the single `{*, *, allow}` in
 *      full-access mode;
 *   2. base asks: shell, edit (allow in auto-accept-edits),
 *      external_directory; configured extra roots allow;
 *   3. plan interactions deny edit (after the edit rule, so deny wins);
 *   4. saved grants;
 *   5. agent path rules (the user's opencode agent config, preserved).
 */
export function sessionRules(options: SessionRulesOptions = {}): SessionPermissionRule[] {
  const mode = options.runtimeMode ?? "approval-required";
  if (mode === "full-access") {
    return [
      { action: "*", resource: "*", effect: "allow" },
      ...(options.grants ?? []),
      ...(options.agentPaths ?? []),
    ];
  }
  const rules: SessionPermissionRule[] = [
    { action: "*", resource: "*", effect: "ask" },
    // Read-like tools re-allow AFTER the catch-all: session rules sit
    // after the agent's own, so without these the catch-all would turn
    // the build agent's read/glob/grep allows into asks.
    { action: "read", resource: "*", effect: "allow" },
    { action: "glob", resource: "*", effect: "allow" },
    { action: "grep", resource: "*", effect: "allow" },
    { action: "shell", resource: "*", effect: "ask" },
    {
      action: "edit",
      resource: "*",
      effect: mode === "auto-accept-edits" ? "allow" : "ask",
    },
    { action: "external_directory", resource: "*", effect: "ask" },
  ];
  for (const root of options.extraRoots ?? []) {
    const trimmed = root.trim();
    if (trimmed.length === 0) continue;
    // Exact root plus everything below it (`*` crosses `/` server-side,
    // but the bare root itself needs its own rule).
    rules.push({ action: "external_directory", resource: trimmed, effect: "allow" });
    rules.push({
      action: "external_directory",
      resource: `${trimmed.replace(/\/+$/, "")}/*`,
      effect: "allow",
    });
  }
  if (options.plan === true) {
    rules.push({ action: "edit", resource: "*", effect: "deny" });
  }
  for (const grant of options.grants ?? []) {
    rules.push({ action: grant.action, resource: grant.resource, effect: grant.effect });
  }
  for (const pathRule of options.agentPaths ?? []) {
    rules.push({
      action: pathRule.action,
      resource: pathRule.resource,
      effect: pathRule.effect,
    });
  }
  return rules;
}

/** Structural equality for two rule lists (session.update diffing). */
export function sameRules(
  a: readonly SessionPermissionRule[],
  b: readonly SessionPermissionRule[],
): boolean {
  if (a.length !== b.length) return false;
  return a.every(
    (rule, i) =>
      rule.action === b[i]?.action &&
      rule.resource === b[i]?.resource &&
      rule.effect === b[i]?.effect,
  );
}

/**
 * The named agent's own path rules worth preserving in the session
 * rules: allow rules for `edit` / `external_directory` with a concrete
 * (non-`*`) resource — e.g. an opencode.json agent config that allows
 * editing `docs/**`. Everything else is the agent's baseline posture
 * (reads allowed, shell asks, …) which the server already applies from
 * the agent itself; re-asserting it here would only fight the runtime
 * mode. Appended after the base asks, so these allows win.
 */
export function agentPathRules(
  agentPermissions: readonly SessionPermissionRule[],
): SessionPermissionRule[] {
  return agentPermissions
    .filter(
      (rule) =>
        rule.effect === "allow" &&
        rule.resource !== "*" &&
        (rule.action === "edit" || rule.action === "external_directory"),
    )
    .map((rule) => ({ action: rule.action, resource: rule.resource, effect: rule.effect }));
}
