// Run with npm exec vitest -- bench --run status.bench
// Measures synchronous work between status refreshes. Excludes IPC and DOM.
import { test } from "vitest";
import type { RepoStatus } from "$lib/ipc/types";
import { ensure, resetStatusCountsCache } from "./statusCounts.svelte";
import { pruneSelection } from "./statusSelection";

const snapshot: RepoStatus = {
  branch: "main",
  head: "abc123",
  detached: false,
  ahead: 0,
  behind: 0,
  merging: false,
  rebasing: false,
  sequencer: false,
  bisecting: false,
  entries: Array.from({ length: 100_000 }, (_, i) => ({
    path: `src/file-${i}.ts`,
    old_path: null,
    index: "unmodified",
    worktree: "modified",
  })),
};
const rows = snapshot.entries.map(({ path }) => ({ key: `changes:${path}` }));

test("Status panel on a large repository", async ({ bench }) => {
  await bench("100 overlapping 40-file windows in 100k changes", () => {
    resetStatusCountsCache();
    for (let i = 0; i < 100; i++) {
      ensure("repo", snapshot, snapshot.entries.slice(i * 5, i * 5 + 40));
    }
    resetStatusCountsCache();
  }).run();

  await bench("100 selection checks in 100k changes, including one index build", () => {
    const live = new Set<string>();
    for (const row of rows) live.add(row.key);
    for (let i = 0; i < 100; i++) {
      const key = rows[rows.length - 1 - i]!.key;
      if (pruneSelection([key], live)[0] !== key) throw new Error("Lost selection");
    }
  }).run();
});
