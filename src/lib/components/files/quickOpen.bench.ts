// npm exec vitest -- bench --run quickOpen.bench
import { test } from "vitest";
import { buildIndex, createPathSearch } from "./quickOpenModel";

const index = buildIndex(Array.from({ length: 100_000 }, (_, i) => ({
  path: `src/packages/${i % 100 === 0 ? "QuickOpen" : "Component"}${i}/file${i}.ts`,
  is_dir: false,
  size: null,
})));

test("Quick Open typing across 100k paths", async ({ bench }) => {
  for (const query of ["quickopen", "component", "file123", "src"]) {
    const prefixes = Array.from(query, (_, i) => query.slice(0, i + 1));
    await bench(`type ${query}`, () => {
      const search = createPathSearch(index);
      for (const prefix of prefixes) search(prefix);
    }).run();
  }
});
