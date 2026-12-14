/**
 * Unit tests for the T3-style session rules (ADR 0001 amendment):
 * `agentFor` (build/plan naming), `sessionRules` per runtime mode
 * (full-access catch-all; approval-required vs auto-accept-edits base
 * asks; extra-root allows; plan edit deny; saved grants then agent
 * path rules appended last), `agentPathRules` filtering, and
 * `sameRules` diffing. Rule effects are evaluated server-style: the
 * LAST rule whose action AND resource both wildcard-match wins.
 */

import { describe, expect, it } from "vitest";
import { agentFor, agentPathRules, sameRules, sessionRules } from "./toolPolicy";
import type { SessionPermissionRule } from "./toolPolicy";

/** Minimal server-style wildcard (`*` → `.*`, everything else literal). */
function wildcard(pattern: string, value: string): boolean {
  const rx = pattern
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, ".*")
    .replace(/\?/g, ".");
  return new RegExp(`^${rx}$`, "s").test(value);
}

/** Server rule pick over one rule list (last match wins). */
function effectOf(rules: readonly SessionPermissionRule[], action: string, resource: string) {
  let effect: string | null = null;
  for (const rule of rules) {
    if (wildcard(rule.action, action) && wildcard(rule.resource, resource)) {
      effect = rule.effect;
    }
  }
  return effect;
}

describe("agentFor", () => {
  it("names build by default and plan in plan mode", () => {
    expect(agentFor(undefined)).toBe("build");
    expect(agentFor(false)).toBe("build");
    expect(agentFor(true)).toBe("plan");
  });
});

describe("sessionRules — approval-required (the default)", () => {
  it("opens with the catch-all ask, then re-allows read-like tools", () => {
    const rules = sessionRules();
    expect(rules[0]).toEqual({ action: "*", resource: "*", effect: "ask" });
    expect(effectOf(rules, "read", "src/a.ts")).toBe("allow");
    expect(effectOf(rules, "glob", "src/**")).toBe("allow");
    expect(effectOf(rules, "grep", "TODO")).toBe("allow");
  });

  it("asks for shell/edit/external and unlisted actions", () => {
    const rules = sessionRules({ runtimeMode: "approval-required" });
    expect(effectOf(rules, "shell", "git push origin main")).toBe("ask");
    expect(effectOf(rules, "shell", "git status > ~/.bashrc")).toBe("ask");
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("ask");
    expect(effectOf(rules, "external_directory", "/etc")).toBe("ask");
    expect(effectOf(rules, "todowrite", "*")).toBe("ask");
    expect(effectOf(rules, "mcp_fs_write_file", "/etc/hosts")).toBe("ask");
    expect(effectOf(rules, "webfetch", "https://example.com")).toBe("ask");
  });

  it("allows configured extra roots for external_directory only", () => {
    const rules = sessionRules({ extraRoots: ["/home/u/shared"] });
    expect(effectOf(rules, "external_directory", "/home/u/shared")).toBe("allow");
    expect(effectOf(rules, "external_directory", "/home/u/shared/x.txt")).toBe("allow");
    expect(effectOf(rules, "external_directory", "/etc")).toBe("ask");
    expect(effectOf(rules, "read", "/home/u/shared/x.txt")).toBe("allow");
  });

  it("denies edit in plan mode (after the edit ask, so deny wins)", () => {
    const rules = sessionRules({ plan: true });
    expect(rules).toContainEqual({ action: "edit", resource: "*", effect: "deny" });
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("deny");
    expect(effectOf(rules, "shell", "ls")).toBe("ask");
    expect(effectOf(rules, "read", "src/a.ts")).toBe("allow");
  });
});

describe("sessionRules — auto-accept-edits", () => {
  it("allows edits but still asks for shell and external access", () => {
    const rules = sessionRules({ runtimeMode: "auto-accept-edits" });
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("allow");
    expect(effectOf(rules, "shell", "npm test")).toBe("ask");
    expect(effectOf(rules, "external_directory", "/etc")).toBe("ask");
    expect(effectOf(rules, "read", "src/a.ts")).toBe("allow");
  });

  it("plan still denies edit over the auto-allow", () => {
    const rules = sessionRules({ runtimeMode: "auto-accept-edits", plan: true });
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("deny");
  });
});

describe("sessionRules — full-access", () => {
  it("is a single catch-all allow (grants/paths may append after)", () => {
    const rules = sessionRules({ runtimeMode: "full-access" });
    expect(rules).toEqual([{ action: "*", resource: "*", effect: "allow" }]);
    expect(effectOf(rules, "shell", "rm -rf /")).toBe("allow");
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("allow");
  });
});

describe("sessionRules — grants and agent paths", () => {
  const grants: SessionPermissionRule[] = [
    { action: "shell", resource: "git status *", effect: "allow" },
  ];
  const paths: SessionPermissionRule[] = [
    { action: "edit", resource: "docs/**", effect: "allow" },
    { action: "external_directory", resource: "/home/u/notes", effect: "allow" },
  ];

  it("appends saved grants after the base asks (they win)", () => {
    const rules = sessionRules({ grants });
    expect(effectOf(rules, "shell", "git status -sb")).toBe("allow");
    expect(effectOf(rules, "shell", "npm publish")).toBe("ask");
  });

  it("appends agent path rules after grants (user agent config wins)", () => {
    const rules = sessionRules({ grants, agentPaths: paths });
    expect(effectOf(rules, "edit", "docs/guide.md")).toBe("allow");
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("ask");
    expect(effectOf(rules, "external_directory", "/home/u/notes")).toBe("allow");
    // Ordering: grants before paths before nothing else after.
    expect(rules.slice(-3)).toEqual([...grants, ...paths]);
  });

  it("agent path allows override the plan edit deny for their resources", () => {
    const rules = sessionRules({ plan: true, agentPaths: paths });
    expect(effectOf(rules, "edit", "docs/guide.md")).toBe("allow");
    expect(effectOf(rules, "edit", "src/a.ts")).toBe("deny");
  });

  it("copies rules instead of aliasing the caller's objects", () => {
    const rules = sessionRules({ grants, agentPaths: paths });
    const grantCopy = rules[rules.length - 3];
    expect(grantCopy).toEqual(grants[0]);
    expect(grantCopy).not.toBe(grants[0]);
  });
});

describe("agentPathRules", () => {
  it("keeps only allow rules for edit/external_directory with concrete resources", () => {
    const agent: SessionPermissionRule[] = [
      { action: "*", resource: "*", effect: "allow" },
      { action: "read", resource: "*", effect: "allow" },
      { action: "edit", resource: "*", effect: "allow" },
      { action: "edit", resource: "docs/**", effect: "allow" },
      { action: "external_directory", resource: "/home/u/notes", effect: "allow" },
      { action: "external_directory", resource: "*", effect: "ask" },
      { action: "edit", resource: "src/**", effect: "deny" },
      { action: "shell", resource: "git status *", effect: "allow" },
    ];
    expect(agentPathRules(agent)).toEqual([
      { action: "edit", resource: "docs/**", effect: "allow" },
      { action: "external_directory", resource: "/home/u/notes", effect: "allow" },
    ]);
  });

  it("returns [] for an empty ruleset", () => {
    expect(agentPathRules([])).toEqual([]);
  });
});

describe("sameRules", () => {
  it("compares structurally, order included", () => {
    const a = sessionRules();
    expect(sameRules(a, sessionRules())).toBe(true);
    expect(sameRules(a, sessionRules({ runtimeMode: "auto-accept-edits" }))).toBe(false);
    expect(sameRules(a, [...a].reverse())).toBe(false);
    expect(sameRules([], [])).toBe(true);
    expect(sameRules(a, [])).toBe(false);
  });
});
