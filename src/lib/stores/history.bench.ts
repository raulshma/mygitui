// Run with npm exec vitest -- bench --run history.bench
// Synchronous history preparation and lookup, excluding IPC and canvas paint.
import { test } from "vitest";
import type { LogPage } from "$lib/ipc/types";
import { LogIndex, resolveJumpTarget } from "./history-logic";

const author = { name: "Ada", email: "ada@example.com", time: 1, offset_minutes: 0 };
const pages: LogPage[] = Array.from({ length: 200 }, (_, page) => {
  const commits = Array.from({ length: 500 }, (_, row) => ({
    sha: (500 * page + row).toString(16).padStart(8, "0").padEnd(40, "a"),
    parents: [],
    author,
    committer: author,
    summary: "Commit",
    refs: [],
  }));
  const rows = commits.map(({ sha }) => ({ sha, lane: 0, edges: [], lane_count: 1 }));
  return { commits, rows, generation: 1, next_cursor: page === 199 ? null : "more" };
});
const commits = pages.flatMap((page) => page.commits);
const last = commits[commits.length - 1]!.sha;
const prefix = last.slice(0, 10);

test("Large history", async ({ bench }) => {
  await bench("prepare 200 pages for the list and graph", () => {
    const index = new LogIndex();
    for (const page of pages) index.append(page);
    if (index.rows.length !== 100_000) throw new Error("Missing graph rows");
  }).run();

  await bench("resolve a unique short SHA in 100k commits", () => {
    const hit = resolveJumpTarget(prefix, commits, null);
    if (hit.kind !== "resolved" || hit.sha !== last) throw new Error("Wrong commit");
  }).run();
});
