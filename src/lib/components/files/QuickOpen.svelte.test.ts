import { cleanup, fireEvent, render } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, expect, it, vi } from "vitest";
import QuickOpen from "./QuickOpen.svelte";
import { buildIndex, evictFileIndex, getCachedIndex, setCachedIndex } from "./quickOpenModel";

const fileIndex = vi.hoisted(() => vi.fn());
vi.mock("$lib/ipc/client", () => ({ fileIndex }));

afterEach(() => {
  cleanup();
  evictFileIndex("demo");
});

const entries = Array.from({ length: 20 }, (_, i) => ({
  path: `file${i}.ts`, is_dir: false, size: null,
}));

it("keeps the keyboard target visible and resets selection when typing", async () => {
  setCachedIndex("demo", buildIndex(entries));
  const onPick = vi.fn();
  const view = render(QuickOpen, { props: { repoId: "demo", onPick, onClose: vi.fn() } });
  const input = view.getByRole("textbox");
  await fireEvent.keyDown(input, { key: "End" });
  expect(view.getByRole("option", { selected: true }).textContent).toContain("file19.ts");
  await fireEvent.input(input, { target: { value: "file" } });
  await fireEvent.keyDown(input, { key: "Enter" });
  expect(onPick).toHaveBeenCalledWith("file0.ts");
});

it("drops a late index response after closing", async () => {
  let finish!: (result: { entries: typeof entries }) => void;
  fileIndex.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
  const view = render(QuickOpen, { props: { repoId: "demo", onPick: vi.fn(), onClose: vi.fn() } });
  await tick();
  expect(fileIndex).toHaveBeenCalledWith("demo");
  view.unmount();
  finish({ entries });
  await tick();
  expect(getCachedIndex("demo", 60_000)).toBeNull();
});
