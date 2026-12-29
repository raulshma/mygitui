// Run with npm exec vitest -- bench --run fileTree.bench
import { test } from "vitest";
import { buildStatusBadges, createRoot, flattenVisible, insertListing, insertPendingDestinationRows } from "./fileTreeModel";

const root = createRoot();
insertListing(root, {
  path: "",
  truncated: false,
  entries: Array.from({ length: 10_000 }, (_, i) => ({
    name: `file${i}`, path: `file${i}`, kind: "file", size: 1,
  })),
});
const rows = flattenVisible(root);
const incoming = Array.from({ length: 200 }, (_, i) => ({
  path: `file${i * 50}.new`, kind: "file" as const, transferId: "copy",
}));
const changes = Array.from({ length: 100_000 }, (_, i) => ({
  path: `packages/app/src/lib/group${Math.floor(i / 100)}/file${i}.ts`,
  old_path: null,
  index: "unmodified" as const,
  worktree: "modified" as const,
}));

test("Files panel on a large repository", async ({ bench }) => {
  await bench("200 incoming files among 10k siblings", () => {
    insertPendingDestinationRows(root, rows, incoming);
  }).run();
  await bench("roll up badges for 100k changes", () => {
    buildStatusBadges(changes);
  }).run();
});
