import { describe, expect, it } from "vitest";
import type { StorageLike } from "$lib/state/persist";
import {
  MACHINE_FILES_KEY,
  MachineFilesPrefsStore,
  parseMachineFilesPrefs,
} from "./machineFilesPrefs.svelte";

class FakeStorage implements StorageLike {
  store = new Map<string, string>();
  getItem(key: string): string | null {
    return this.store.get(key) ?? null;
  }
  setItem(key: string, value: string): void {
    this.store.set(key, value);
  }
}

describe("MachineFilesPrefsStore", () => {
  it("defaults to local panes, screen hidden, no collapse", () => {
    const store = new MachineFilesPrefsStore(new FakeStorage());
    expect(store.enabled).toBe(false);
    expect(store.left).toEqual({ machine: { kind: "local" }, path: "" });
    expect(store.collapsed).toBe("none");
    expect(store.bookmarks).toEqual([]);
    expect(store.recents).toEqual([]);
  });

  it("parses field-by-field: malformed fields re-default, good ones survive", () => {
    const parsed = parseMachineFilesPrefs({
      enabled: true,
      left: { machine: { kind: "host", hostId: "h1" }, path: "/srv" },
      right: { machine: { kind: "bogus" }, path: 42 },
      collapsed: "sideways",
      lastPathByMachine: { "host:h1": "/srv", bad: 7 },
      bookmarks: [
        { machine: { kind: "device", deviceId: "d1" }, path: "/home/u", label: "Home" },
        { machine: { kind: "device" }, path: "/x" },
      ],
      recents: [{ machine: { kind: "local" }, path: "/tmp", at: 5 }],
    });
    expect(parsed.enabled).toBe(true);
    expect(parsed.left).toEqual({
      machine: { kind: "host", hostId: "h1" },
      path: "/srv",
      sortKey: "name",
      sortDesc: false,
      showHidden: true,
    });
    expect(parsed.right).toEqual({
      machine: { kind: "local" },
      path: "",
      sortKey: "name",
      sortDesc: false,
      showHidden: true,
    });
    expect(parsed.collapsed).toBe("none");
    expect(parsed.lastPathByMachine).toEqual({ "host:h1": "/srv" });
    expect(parsed.bookmarks).toEqual([
      { machine: { kind: "device", deviceId: "d1" }, path: "/home/u", label: "Home" },
    ]);
    expect(parsed.recents).toHaveLength(1);
  });

  it("persists panes, last paths, recents, bookmarks, and reloads them", () => {
    const storage = new FakeStorage();
    const store = new MachineFilesPrefsStore(storage);
    store.setEnabled(true);
    store.setPane("left", { machine: { kind: "host", hostId: "h1" }, path: "/srv/app" });
    store.setPane("right", { machine: { kind: "local" }, path: "/home/u/Downloads" });
    store.setCollapsed("right");
    expect(store.toggleBookmark({ kind: "local" }, "/home/u/Downloads")).toBe(true);
    expect(store.isBookmarked({ kind: "local" }, "/home/u/Downloads")).toBe(true);
    expect(store.lastPathFor({ kind: "host", hostId: "h1" })).toBe("/srv/app");
    expect(store.recentsFor({ kind: "host", hostId: "h1" })[0]?.path).toBe("/srv/app");
    expect(storage.store.has(MACHINE_FILES_KEY)).toBe(true);

    const reloaded = new MachineFilesPrefsStore(storage);
    expect(reloaded.enabled).toBe(true);
    expect(reloaded.left.path).toBe("/srv/app");
    expect(reloaded.collapsed).toBe("right");
    expect(reloaded.bookmarks).toHaveLength(1);

    expect(reloaded.toggleBookmark({ kind: "local" }, "/home/u/Downloads")).toBe(false);
    expect(reloaded.bookmarks).toHaveLength(0);
  });

  it("caps recents per Machine at 20 and dedupes by path", () => {
    const store = new MachineFilesPrefsStore(new FakeStorage());
    const machine = { kind: "local" } as const;
    for (let i = 0; i < 25; i++) {
      store.setPane("left", { machine, path: `/p${i}` });
    }
    store.setPane("left", { machine, path: "/p24" }); // re-visit: dedupe, newest
    const recents = store.recentsFor(machine);
    expect(recents.length).toBeLessThanOrEqual(20);
    expect(recents[0]?.path).toBe("/p24");
    store.clearRecents(machine);
    expect(store.recentsFor(machine)).toEqual([]);
  });
});
