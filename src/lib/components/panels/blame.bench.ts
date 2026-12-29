// Run with npm exec vitest -- bench --run blame.bench
import { test } from "vitest";
import { blameRows } from "./blameModel";

test("Blame on a 100k-line file", async ({ bench }) => {
  for (const size of [20, 1]) {
    const lines = Array.from({ length: 100_000 }, (_, i) => {
      const commit = Math.floor(i / size) % 5000;
      const sha = commit.toString(16).padStart(40, "0");
      const signature = { name: "Ada", email: "a@example.com", time: commit, offset_minutes: 0 };
      return {
        line_no: i + 1, text: "line", ignored: false,
        sha, signature, final_sha: sha, final_signature: signature,
      };
    });
    await bench(`prepare first window, group size ${size}`, () => {
      blameRows(lines).slice(0, 60);
    }).run();
    const rows = blameRows(lines);
    await bench(`100 windows, group size ${size}`, () => {
      for (let i = 0; i < 100_000; i += 1000) rows.slice(i, i + 60);
    }).run();
  }
});
