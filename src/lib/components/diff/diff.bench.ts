// Run with npm exec vitest -- bench --run diff.bench
import { test } from "vitest";
import { adjacentHeader, findMatches, matchesForRow, type DiffRow } from "./rowModel";

const rows: DiffRow[] = Array.from({ length: 100_000 }, (_, i) => ({
  kind: "line",
  fileIndex: 0,
  hunkIndex: 0,
  lineIndex: i,
  line: { origin: "+", old_no: null, new_no: i + 1, text: `item ${i}`, highlights: [] },
}));
const headers = Array.from({ length: 10_000 }, (_, i) => 10 * i + 1);

function search() {
  const hits = findMatches(rows, "item");
  let visible = 0;
  for (let i = 99_940; i < 100_000; i++) visible += matchesForRow(hits, i)?.length ?? 0;
  return visible;
}

function jump() {
  let row = 98_000;
  for (let i = 0; i < 100; i++) row = adjacentHeader(headers, row, true)!;
  return row;
}

test("Large diff navigation", async ({ bench }) => {
  await bench("search 100k lines and prepare 60 rows of highlights", () => {
    if (search() !== 60) throw new Error("Missing hits");
  }).run();
  await bench("100 jumps near the end of 10k hunks", () => {
    if (jump() !== 98_991) throw new Error("Wrong header");
  }).run();
});
