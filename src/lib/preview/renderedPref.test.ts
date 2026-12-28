/**
 * renderedPref (rendered-HTML preview persistence): default is source,
 * per-path overrides round-trip and win over the global default, the
 * store survives module re-init (localStorage envelope), the override
 * map is bounded to 500 entries, and malformed payloads are dropped.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderedPrefs, resetRenderedPrefs } from "./renderedPref.svelte";

beforeEach(() => {
  localStorage.clear();
  resetRenderedPrefs();
});

afterEach(() => {
  localStorage.clear();
  resetRenderedPrefs();
});

describe("renderedPrefs.htmlFor", () => {
  it("defaults to source (false) with nothing stored", () => {
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);
    expect(renderedPrefs.htmlDefault).toBe(false);
  });

  it("round-trips per-path overrides", () => {
    renderedPrefs.setHtml("a.html", true);
    expect(renderedPrefs.htmlFor("a.html")).toBe(true);
    expect(renderedPrefs.htmlFor("b.html")).toBe(false);

    renderedPrefs.setHtml("a.html", false);
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);
  });

  it("the global default applies where no override exists", () => {
    renderedPrefs.setHtml("a.html", false);
    renderedPrefs.setHtmlDefault(true);
    expect(renderedPrefs.htmlFor("b.html")).toBe(true);
    // The per-path override wins over the default in both directions.
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);
    renderedPrefs.setHtml("a.html", true);
    expect(renderedPrefs.htmlFor("a.html")).toBe(true);

    renderedPrefs.setHtmlDefault(false);
    expect(renderedPrefs.htmlFor("b.html")).toBe(false);
    expect(renderedPrefs.htmlFor("a.html")).toBe(true);
  });

  it("writes the versioned envelope under mygitui.preview.rendered", () => {
    renderedPrefs.setHtml("a.html", true);
    const stored = JSON.parse(localStorage.getItem("mygitui.preview.rendered") ?? "");
    expect(stored).toEqual({ v: 1, data: { html: { "a.html": true } } });
  });
});

describe("renderedPrefs persistence", () => {
  it("a re-initialized module reads the stored choices back", async () => {
    renderedPrefs.setHtml("a.html", true);
    renderedPrefs.setHtmlDefault(true);

    // Fresh module instance = a fresh session; localStorage carries over.
    vi.resetModules();
    const fresh = await import("./renderedPref.svelte");
    expect(fresh.renderedPrefs.htmlFor("a.html")).toBe(true);
    expect(fresh.renderedPrefs.htmlFor("b.html")).toBe(true);
    expect(fresh.renderedPrefs.htmlDefault).toBe(true);
  });
});

describe("renderedPrefs bounds and malformed payloads", () => {
  it("bounds the override map to the 500 most recently written paths", () => {
    for (let i = 0; i < 501; i++) {
      renderedPrefs.setHtml(`p${i}.html`, true);
    }
    // The oldest entry dropped; the newest stays.
    expect(renderedPrefs.htmlFor("p0.html")).toBe(false);
    expect(renderedPrefs.htmlFor("p1.html")).toBe(true);
    expect(renderedPrefs.htmlFor("p500.html")).toBe(true);

    const stored = JSON.parse(localStorage.getItem("mygitui.preview.rendered") ?? "");
    expect(Object.keys(stored.data.html)).toHaveLength(500);
  });

  it("drops malformed override payloads instead of acting on them", () => {
    localStorage.setItem("mygitui.preview.rendered", "{not json");
    resetRenderedPrefs();
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);

    localStorage.setItem(
      "mygitui.preview.rendered",
      JSON.stringify({ v: 1, data: { html: "nope" } }),
    );
    resetRenderedPrefs();
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);

    // Non-boolean entries are filtered; valid ones in the same payload stay.
    localStorage.setItem(
      "mygitui.preview.rendered",
      JSON.stringify({ v: 1, data: { html: { "a.html": "yes", "b.html": true } } }),
    );
    resetRenderedPrefs();
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);
    expect(renderedPrefs.htmlFor("b.html")).toBe(true);
  });

  it("drops a future-version envelope (unknown shape)", () => {
    localStorage.setItem(
      "mygitui.preview.rendered",
      JSON.stringify({ v: 99, data: { html: { "a.html": true } } }),
    );
    resetRenderedPrefs();
    expect(renderedPrefs.htmlFor("a.html")).toBe(false);
  });

  it("drops a garbled stored default", async () => {
    localStorage.setItem("mygitui.preview.html-default", JSON.stringify("yes"));
    vi.resetModules();
    const fresh = await import("./renderedPref.svelte");
    expect(fresh.renderedPrefs.htmlDefault).toBe(false);

    // A stored boolean still loads on a fresh init.
    localStorage.setItem("mygitui.preview.html-default", JSON.stringify(true));
    vi.resetModules();
    const fresh2 = await import("./renderedPref.svelte");
    expect(fresh2.renderedPrefs.htmlDefault).toBe(true);
  });
});
