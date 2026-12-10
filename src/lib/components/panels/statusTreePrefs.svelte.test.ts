/**
 * Tests for the persisted per-repo status-tree collapse state
 * (`statusTreePrefs`): parse validation, load/save round-trips through
 * the versioned localStorage envelope, per-root independence, and the
 * debounced write (last write wins).
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  STATUS_TREE_PREFS_DEBOUNCE_MS,
  STATUS_VIEW_PREFS_DEFAULTS,
  STATUS_VIEW_PREFS_KEY,
  parseCollapsedMap,
  parseStatusViewPrefs,
  StatusTreePrefs,
  StatusViewPrefs,
} from "./statusTreePrefs.svelte";

const KEY = "mygitui.status.collapsed./repo";

describe("parseCollapsedMap", () => {
  it("returns an empty map for empty or malformed payloads", () => {
    expect(parseCollapsedMap(null)).toEqual({});
    expect(parseCollapsedMap("not json")).toEqual({});
    expect(parseCollapsedMap(42)).toEqual({});
    expect(parseCollapsedMap(["staged"])).toEqual({});
  });

  it("keeps boolean values and drops everything else", () => {
    expect(
      parseCollapsedMap({
        "section:staged": true,
        "section:changes": false,
        "mod:vendor/foo": 1,
        "sub:vendor/foo:changes": "yes",
      }),
    ).toEqual({ "section:staged": true, "section:changes": false });
  });
});

describe("StatusTreePrefs", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("snapshots default to all-expanded when nothing is stored", () => {
    const prefs = new StatusTreePrefs();
    expect(prefs.snapshot("/repo")).toEqual({});
  });

  it("round-trips collapsed keys through the versioned envelope", () => {
    const prefs = new StatusTreePrefs();
    prefs.set("/repo", "section:staged", true);
    prefs.set("/repo", "section:changes", false);
    vi.advanceTimersByTime(STATUS_TREE_PREFS_DEBOUNCE_MS);

    const raw = localStorage.getItem(KEY);
    expect(JSON.parse(raw!)).toMatchObject({ v: 1 });
    expect(prefs.snapshot("/repo")).toEqual({
      "section:staged": true,
      "section:changes": false,
    });

    // A fresh instance (app relaunch) reads the persisted state back.
    expect(new StatusTreePrefs().snapshot("/repo")).toEqual({
      "section:staged": true,
      "section:changes": false,
    });
  });

  it("keys storage by root so repos stay independent", () => {
    const prefs = new StatusTreePrefs();
    prefs.set("/a", "section:changes", true);
    prefs.set("/b", "section:staged", true);
    vi.advanceTimersByTime(STATUS_TREE_PREFS_DEBOUNCE_MS);

    expect(new StatusTreePrefs().snapshot("/a")).toEqual({
      "section:changes": true,
    });
    expect(new StatusTreePrefs().snapshot("/b")).toEqual({
      "section:staged": true,
    });
  });

  it("debounces writes per root: only the last state lands", () => {
    const prefs = new StatusTreePrefs();
    prefs.set("/repo", "section:changes", true);
    prefs.set("/repo", "section:changes", false);
    prefs.set("/repo", "section:staged", true);
    vi.advanceTimersByTime(STATUS_TREE_PREFS_DEBOUNCE_MS - 1);
    expect(localStorage.getItem(KEY)).toBeNull();
    vi.advanceTimersByTime(1);
    const envelope = JSON.parse(localStorage.getItem(KEY)!);
    expect(envelope.data).toEqual({
      "section:changes": false,
      "section:staged": true,
    });
  });

  it("drops a malformed stored payload instead of throwing", () => {
    localStorage.setItem(KEY, "{not json");
    const prefs = new StatusTreePrefs();
    expect(prefs.snapshot("/repo")).toEqual({});
  });
});

describe("parseStatusViewPrefs", () => {
  it("defaults to list/path/substring for empty or malformed payloads", () => {
    expect(parseStatusViewPrefs(null)).toEqual(STATUS_VIEW_PREFS_DEFAULTS);
    expect(parseStatusViewPrefs("tree")).toEqual(STATUS_VIEW_PREFS_DEFAULTS);
    expect(parseStatusViewPrefs(42)).toEqual(STATUS_VIEW_PREFS_DEFAULTS);
    expect(parseStatusViewPrefs(["tree"])).toEqual(STATUS_VIEW_PREFS_DEFAULTS);
    expect(parseStatusViewPrefs({})).toEqual(STATUS_VIEW_PREFS_DEFAULTS);
  });

  it("keeps valid values and re-defaults junk fields independently", () => {
    expect(
      parseStatusViewPrefs({ view: "tree", sort: "status", filterMode: "fuzzy" }),
    ).toEqual({ view: "tree", sort: "status", filterMode: "fuzzy" });
    expect(
      parseStatusViewPrefs({ view: "grid", sort: "name", filterMode: "nope" }),
    ).toEqual({ view: "list", sort: "name", filterMode: "substring" });
    expect(
      parseStatusViewPrefs({ view: 1, sort: null, filterMode: "regex", extra: true }),
    ).toEqual({ view: "list", sort: "path", filterMode: "regex" });
  });
});

describe("StatusViewPrefs", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("defaults to list/path/substring when nothing is stored", () => {
    const prefs = new StatusViewPrefs();
    expect(prefs.view).toBe("list");
    expect(prefs.sort).toBe("path");
    expect(prefs.filterMode).toBe("substring");
  });

  it("round-trips view/sort/filterMode through the versioned envelope", () => {
    const prefs = new StatusViewPrefs();
    prefs.setView("tree");
    prefs.setSort("status");
    prefs.setFilterMode("regex");

    const raw = localStorage.getItem(STATUS_VIEW_PREFS_KEY);
    expect(JSON.parse(raw!)).toMatchObject({ v: 1 });
    expect(JSON.parse(raw!).data).toEqual({
      view: "tree",
      sort: "status",
      filterMode: "regex",
    });

    // A fresh instance (app relaunch) reads the persisted state back.
    const relaunched = new StatusViewPrefs();
    expect(relaunched.view).toBe("tree");
    expect(relaunched.sort).toBe("status");
    expect(relaunched.filterMode).toBe("regex");
  });

  it("each setter persists the whole current state", () => {
    const prefs = new StatusViewPrefs();
    prefs.setSort("name");
    expect(JSON.parse(localStorage.getItem(STATUS_VIEW_PREFS_KEY)!).data).toEqual({
      view: "list",
      sort: "name",
      filterMode: "substring",
    });
  });

  it("drops a malformed stored payload instead of throwing", () => {
    localStorage.setItem(STATUS_VIEW_PREFS_KEY, "{not json");
    const prefs = new StatusViewPrefs();
    expect(prefs.view).toBe("list");
    expect(prefs.sort).toBe("path");
    expect(prefs.filterMode).toBe("substring");
  });

  it("re-defaults junk fields but keeps valid siblings from storage", () => {
    localStorage.setItem(
      STATUS_VIEW_PREFS_KEY,
      JSON.stringify({
        v: 1,
        data: { view: "tree", sort: "bogus", filterMode: "fuzzy" },
      }),
    );
    const prefs = new StatusViewPrefs();
    expect(prefs.view).toBe("tree");
    expect(prefs.sort).toBe("path");
    expect(prefs.filterMode).toBe("fuzzy");
  });
});
