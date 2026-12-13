/**
 * ExportDestinationStore: one pending picker request at a time,
 * settle resolves the picker's promise with the path or null.
 */
import { describe, expect, it } from "vitest";
import { ExportDestinationStore } from "./exportDestination.svelte";

const REQUEST = {
  hostId: "host_a",
  label: "minipc",
  suggestedPath: "/home/u/archive.zip",
  title: "Export archive",
};

describe("ExportDestinationStore", () => {
  it("resolve flow: pick exposes the request, settle delivers the path", async () => {
    const store = new ExportDestinationStore();
    const pending = store.pick(REQUEST);
    expect(store.request).toEqual(REQUEST);

    store.settle("/home/u/archive.zip");
    await expect(pending).resolves.toBe("/home/u/archive.zip");
    expect(store.request).toBeNull();
  });

  it("cancel settles null", async () => {
    const store = new ExportDestinationStore();
    const pending = store.pick(REQUEST);
    store.settle(null);
    await expect(pending).resolves.toBeNull();
    expect(store.request).toBeNull();
  });

  it("a second pick while one is pending resolves null and keeps the first", async () => {
    const store = new ExportDestinationStore();
    const first = store.pick(REQUEST);
    await expect(store.pick({ ...REQUEST, hostId: "host_b" })).resolves.toBeNull();
    expect(store.request).toEqual(REQUEST);

    store.settle("/chosen.zip");
    await expect(first).resolves.toBe("/chosen.zip");
  });

  it("settle with nothing pending is a no-op", () => {
    const store = new ExportDestinationStore();
    store.settle("/nowhere.zip");
    expect(store.request).toBeNull();
  });
});
