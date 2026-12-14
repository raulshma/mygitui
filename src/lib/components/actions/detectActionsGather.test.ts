/**
 * Unit tests for the AI detect-actions evidence gatherer + save planner.
 * The IPC client is fully mocked (in-memory file map) — no Tauri runtime.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import { listDir, readFile } from "$lib/ipc/client";
import type { DirEntryInfo, ProjectInfo } from "$lib/ipc/types";
import type { DetectedAction } from "$lib/ai/features";
import {
  buildDetectContext,
  classifyDetectedActions,
  extractWorkflowRunCommands,
  gatherDetectContext,
  planDetectedSaves,
  staticDetectionSummary,
} from "./detectActionsGather";

vi.mock("$lib/ipc/client", () => ({
  listDir: vi.fn(),
  readFile: vi.fn(),
}));

const mockListDir = vi.mocked(listDir);
const mockReadFile = vi.mocked(readFile);

const enc = (text: string): Uint8Array<ArrayBuffer> =>
  new TextEncoder().encode(text) as Uint8Array<ArrayBuffer>;

function entry(name: string, path: string, kind: DirEntryInfo["kind"], size: number | null = 10): DirEntryInfo {
  return { name, path, kind, size };
}

const NODE: ProjectInfo = {
  kind: "node",
  name: "web",
  path: ".",
  detected_from: ["package.json"],
  scripts: [
    { id: "node:.:dev", label: "dev", command: "npm run dev", kind: "run", watch: true },
    { id: "node:.:test", label: "test", command: "npm test", kind: "test", watch: false },
  ],
};

function fakeRepo(files: Record<string, string>, extraRoot: DirEntryInfo[] = []): void {
  const rootEntries: DirEntryInfo[] = [
    entry("package.json", "package.json", "file"),
    entry("Makefile", "Makefile", "file"),
    entry("README.md", "README.md", "file"),
    entry("scripts", "scripts", "dir", null),
    entry(".github", ".github", "dir", null),
    entry("src", "src", "dir", null),
    ...extraRoot,
  ];
  mockListDir.mockImplementation(async (_repoId: string, path: string) => {
    if (path === "") return { path, entries: rootEntries, truncated: false };
    if (path === "scripts") {
      return {
        path,
        entries: [entry("test.sh", "scripts/test.sh", "file", 120), entry("notes.md", "scripts/notes.md", "file", 40)],
        truncated: false,
      };
    }
    if (path === ".github/workflows") {
      return { path, entries: [entry("ci.yml", ".github/workflows/ci.yml", "file", 500)], truncated: false };
    }
    return { path, entries: [], truncated: false };
  });
  mockReadFile.mockImplementation(async (_repoId: string, path: string) => {
    const text = files[path];
    if (text === undefined) throw new Error(`missing ${path}`);
    return enc(text);
  });
}

beforeEach(() => {
  vi.resetAllMocks();
});

describe("staticDetectionSummary", () => {
  it("states the empty detection honestly", () => {
    expect(staticDetectionSummary([])).toContain("No projects were detected statically");
  });

  it("renders projects with exact commands and watch flags", () => {
    const summary = staticDetectionSummary([
      NODE,
      { ...NODE, kind: "rust", name: "core", path: "crates/core", detected_from: ["Cargo.toml"], scripts: [] },
    ]);
    expect(summary).toContain('node project "web", detected from package.json:');
    expect(summary).toContain("- dev [run, watch]: npm run dev");
    expect(summary).toContain("- test [test]: npm test");
    expect(summary).toContain('rust project "core" (crates/core)');
    expect(summary).toContain("(no statically detected scripts)");
  });
});

describe("extractWorkflowRunCommands", () => {
  it("extracts inline and block run commands in order", () => {
    const yaml = [
      "jobs:",
      "  build:",
      "    steps:",
      "      - run: npm ci",
      "      - name: Test",
      "        run: |",
      "          npm run build",
      "          npm test",
      "      - run: echo done",
    ].join("\n");
    expect(extractWorkflowRunCommands(yaml)).toEqual([
      "npm ci",
      "npm run build; npm test",
      "echo done",
    ]);
  });

  it("returns [] when the workflow runs nothing", () => {
    expect(extractWorkflowRunCommands("name: x\non: push\n")).toEqual([]);
  });
});

describe("buildDetectContext", () => {
  it("keeps sections whole under the cap", () => {
    const out = buildDetectContext([
      { title: "A", body: "alpha" },
      { title: "B", body: "beta" },
    ]);
    expect(out).toBe("## A\nalpha\n\n## B\nbeta");
  });

  it("drops later sections first and notes the truncation", () => {
    const big = "x".repeat(30_000);
    const out = buildDetectContext([
      { title: "First", body: "keep me" },
      { title: "Big", body: big },
      { title: "Dropped", body: "never appears" },
    ]);
    expect(out).toContain("keep me");
    expect(out).toContain("[context truncated]");
    expect(out).not.toContain("never appears");
    expect(out.length).toBeLessThan(24_000);
  });
});

describe("classifyDetectedActions", () => {
  const act = (command: string): DetectedAction => ({
    name: command,
    command,
    kind: "run",
    watch: false,
    why: "",
  });

  it("flags saved, detected and fresh proposals (saved wins ties)", () => {
    const rows = classifyDetectedActions(
      [act("make dev"), act("npm test"), act("make lint")],
      ["make dev"],
      ["npm  test", "make dev"],
    );
    expect(rows.map((r) => r.duplicate)).toEqual(["saved", "detected", null]);
  });
});

describe("planDetectedSaves", () => {
  it("trims, validates and dedupes against saved + within the batch", () => {
    const plan = planDetectedSaves(
      [
        { name: " Dev ", command: " make dev ", scope: "repo", selected: true },
        { name: "Off", command: "make off", scope: "repo", selected: false },
        { name: "Dup saved", command: "make saved", scope: "global", selected: true },
        { name: "Dup batch", command: "make  dev", scope: "global", selected: true },
        { name: "", command: "make x", scope: "repo", selected: true },
        { name: "Multi", command: "echo a\necho b", scope: "repo", selected: true },
        { name: "Lint", command: "make lint", scope: "global", selected: true },
      ],
      ["make saved"],
    );
    expect(plan.accepted).toEqual([
      { name: "Dev", command: "make dev", scope: "repo" },
      { name: "Lint", command: "make lint", scope: "global" },
    ]);
    expect(plan.skippedDuplicate).toBe(2);
    expect(plan.skippedInvalid).toBe(2);
  });
});

describe("gatherDetectContext", () => {
  it("assembles static summary, manifests, scripts and CI evidence with bounded reads", async () => {
    fakeRepo({
      "package.json": '{"scripts":{"dev":"vite","e2e":"playwright test"}}',
      "packages/web/package.json": '{"scripts":{"e2e":"playwright test --project=webkit"}}',
      Makefile: "dev:\n\tvite\n\nseed:\n\t./scripts/test.sh --seed",
      "scripts/test.sh": "#!/bin/sh\nnpm run test:e2e\n",
      ".github/workflows/ci.yml": "steps:\n  - run: npm ci\n  - run: npm run e2e\n",
      "README.md": "# Web\nRun `make seed` after install.",
    });
    const nestedWeb: ProjectInfo = {
      ...NODE,
      name: "web-client",
      path: "packages/web",
      scripts: [
        { id: "node:packages/web:e2e", label: "e2e", command: "npm --prefix \"packages/web\" run e2e", kind: "test", watch: false },
      ],
    };
    const context = await gatherDetectContext("r1", [NODE, nestedWeb]);
    // Static do-not-duplicate list first.
    expect(context).toContain("## Already detected statically");
    expect(context).toContain("npm run dev");
    // Manifest + script + workflow evidence.
    expect(context).toContain("## package.json");
    expect(context).toContain("playwright test");
    // Nested member manifest head joins the evidence (bounded to 4 projects).
    expect(context).toContain("## packages/web/package.json");
    expect(context).toContain("playwright test --project=webkit");
    expect(context).toContain("## Makefile");
    expect(context).toContain("./scripts/test.sh --seed");
    expect(context).toContain("## scripts/test.sh");
    expect(context).toContain("npm run test:e2e");
    expect(context).toContain("## CI workflow .github/workflows/ci.yml");
    expect(context).toContain("- npm ci");
    expect(context).toContain("- npm run e2e");
    // Absent manifests are never read; docs in scripts/ are skipped.
    const readPaths = mockReadFile.mock.calls.map((c) => c[1]);
    expect(readPaths).not.toContain("Cargo.toml");
    expect(readPaths).not.toContain("scripts/notes.md");
  });

  it("degrades per section when sub-listings fail", async () => {
    fakeRepo({ Makefile: "dev:\n\tvite" });
    mockListDir.mockImplementation(async (_repoId: string, path: string) => {
      if (path === "scripts") throw new Error("boom");
      if (path === "") {
        return {
          path,
          entries: [entry("Makefile", "Makefile", "file")],
          truncated: false,
        };
      }
      return { path, entries: [], truncated: false };
    });
    const context = await gatherDetectContext("r1", []);
    expect(context).toContain("## Makefile");
    expect(context).not.toContain("scripts/test.sh");
  });

  it("returns the honest empty-context line when nothing is readable", async () => {
    mockListDir.mockResolvedValue({ path: "", entries: [], truncated: false });
    const context = await gatherDetectContext("r1", []);
    expect(context).toBe("No project files could be read from this repository.");
  });
});
