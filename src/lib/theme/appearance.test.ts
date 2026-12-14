/**
 * Tests for the appearance store (src/lib/theme/appearance.svelte).
 *
 * The store normalizes every mutation, persists to localStorage, applies
 * tokens through one managed <style> element, selects the style sheet via a
 * `style-<name>` root class, and round-trips preset codes.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  APPEARANCE_CSS_CACHE_KEY,
  APPEARANCE_EVENT,
  APPEARANCE_STORAGE_KEY,
  appearance,
  buildCss,
  buildFontCss,
  buildScaleCss,
} from "./appearance.svelte";
import { appSettings } from "$lib/state/appSettings.svelte";
import { DEFAULT_APPEARANCE, encodeAppearance, normalizeAppearance } from "./preset/codec";
import { getBaseColor } from "./preset/themes";

function resetDom() {
  window.localStorage.clear();
  document.documentElement.className = "";
  document.getElementById("mygitui-appearance")?.remove();
  document.getElementById("mygitui-appearance-fonts")?.remove();
}

describe("appearance store", () => {
  beforeEach(() => {
    resetDom();
    // Fresh module state per test: init() re-reads storage.
    appearance.init();
  });

  it("init() injects no CSS for the default config, but selects the style", async () => {
    // The defaults are exactly what app.css ships — a token element would
    // only duplicate work. The style class still selects nova's sheet
    // (nova loads on demand like every style now, so the class lands
    // with its chunk).
    expect(document.getElementById("mygitui-appearance")).toBeNull();
    await vi.waitFor(
      () => {
        expect(document.documentElement.classList.contains("style-nova")).toBe(true);
      },
      { timeout: 15_000 },
    );
  });

  it("set() writes the token element; reset() drops it again", async () => {
    appearance.set({ baseColor: "taupe" });
    await appearance.whenReady();
    const style = document.getElementById("mygitui-appearance");
    expect(style).not.toBeNull();
    expect(style!.textContent).toContain("--background:");
    expect(style!.textContent).toContain(".dark");
    expect(window.localStorage.getItem(APPEARANCE_CSS_CACHE_KEY)).not.toBeNull();

    appearance.reset();
    expect(document.getElementById("mygitui-appearance")).toBeNull();
    expect(window.localStorage.getItem(APPEARANCE_CSS_CACHE_KEY)).toBeNull();
    await vi.waitFor(
      () => {
        expect(document.documentElement.classList.contains("style-nova")).toBe(true);
      },
      { timeout: 15_000 },
    );
  });

  it("set() normalizes, persists, and applies live", async () => {
    const effective = appearance.set({ baseColor: "taupe", theme: "violet" });
    expect(effective.baseColor).toBe("taupe");
    expect(effective.theme).toBe("violet");

    expect(JSON.parse(window.localStorage.getItem(APPEARANCE_STORAGE_KEY)!)).toMatchObject({
      baseColor: "taupe",
    });

    await appearance.whenReady();
    const css = document.getElementById("mygitui-appearance")!.textContent!;
    const taupe = getBaseColor("taupe")!;
    expect(css).toContain(`--background: ${taupe.cssVars.light.background}`);
  });

  it("coerces invalid fields through normalization", () => {
    const effective = appearance.set({ radius: "nonsense" as never, style: "lyra" });
    // lyra forces square corners; an unknown radius falls back to default.
    expect(effective.radius).toBe("none");
    expect(effective.style).toBe("lyra");
  });

  it("swaps the style class when the style changes", async () => {
    appearance.set({ style: "vega" });
    const root = document.documentElement;
    // Non-default sheets load on demand; the class lands with the chunk.
    // The first compile of a sheet is slow (Tailwind), hence the timeout.
    await vi.waitFor(
      () => {
        expect(root.classList.contains("style-vega")).toBe(true);
      },
      { timeout: 15_000 },
    );
    expect(root.classList.contains("style-nova")).toBe(false);
    expect(root.classList.toString().match(/style-/g)).toHaveLength(1);
  });

  it("writes font vars once the face lands, and drops them on reset", async () => {
    appearance.set({ font: "lora" });
    await vi.waitFor(
      () => {
        // The element appears only when the chunk is in the document — the
        // previous family keeps rendering until then (single-reflow swap).
        expect(document.getElementById("mygitui-appearance-fonts")?.textContent).toContain(
          "--font-sans: 'Lora Variable', serif",
        );
      },
      { timeout: 15_000 },
    );

    appearance.reset();
    expect(document.getElementById("mygitui-appearance-fonts")).toBeNull();
  });

  it("round-trips preset codes and rejects junk", () => {
    expect(appearance.applyPresetCode(encodeAppearance({ theme: "amber" }))).toBe(true);
    expect(appearance.config.theme).toBe("amber");

    expect(appearance.applyPresetCode("not-a-code")).toBe(false);
    expect(appearance.config.theme).toBe("amber");
  });

  it("reset() restores the defaults and persists", () => {
    appearance.set({ menuAccent: "bold", font: "lora" });
    appearance.reset();
    expect(appearance.config).toEqual(DEFAULT_APPEARANCE);
    expect(JSON.parse(window.localStorage.getItem(APPEARANCE_STORAGE_KEY)!)).toEqual(
      DEFAULT_APPEARANCE,
    );
  });

  it("init() restores a persisted config", () => {
    appearance.set({ chartColor: "rose", menuColor: "inverted" });
    // Simulate a reload: fresh DOM, storage intact.
    resetDom();
    appearance.init();
    expect(appearance.config.chartColor).toBe("rose");
    expect(appearance.config.menuColor).toBe("inverted");
  });

  it("announces changes on the typed window event", () => {
    let seen: unknown = null;
    const listener = (event: Event) => (seen = (event as CustomEvent).detail);
    window.addEventListener(APPEARANCE_EVENT, listener);
    try {
      appearance.set({ radius: "small" });
      expect(seen).toMatchObject({ radius: "small" });
    } finally {
      window.removeEventListener(APPEARANCE_EVENT, listener);
    }
  });
});

describe("buildCss / buildFontCss", () => {
  it("buildCss writes only token blocks (font vars live in their own element)", async () => {
    const css = await buildCss(DEFAULT_APPEARANCE);
    expect(css).toMatch(/^:root \{/);
    expect(css).toContain(".dark {");
    expect(css).not.toContain("--font-sans");
  });

  it("buildFontCss returns null for the defaults", () => {
    expect(buildFontCss(DEFAULT_APPEARANCE)).toBeNull();
  });

  it("buildFontCss drives the heading font and falls back to the body font", () => {
    const heading = buildFontCss({ ...DEFAULT_APPEARANCE, fontHeading: "lora" });
    expect(heading).toContain("--font-sans: 'Inter Variable', sans-serif");
    expect(heading).toContain("--font-heading: 'Lora Variable', serif");

    const body = buildFontCss({ ...DEFAULT_APPEARANCE, font: "lora" });
    expect(body).toContain("--font-sans: 'Lora Variable', serif");
    expect(body).toContain("--font-heading: 'Lora Variable', serif");
  });
});

describe("buildScaleCss (root font-size multiplier, item 42)", () => {
  it("injects nothing at the default 100%", () => {
    expect(buildScaleCss(100)).toBe("");
    // Junk is treated as the default too.
    expect(buildScaleCss(Number.NaN)).toBe("");
  });

  it("serializes a multiplier rule for off-default scales", () => {
    expect(buildScaleCss(85)).toContain("font-size: calc(100% * 0.85)");
    expect(buildScaleCss(125)).toContain("font-size: calc(100% * 1.25)");
    expect(buildScaleCss(105)).toContain("font-size: calc(100% * 1.05)");
    // The rule targets the root element so every rem-based size scales.
    expect(buildScaleCss(110)).toMatch(/^html \{/);
  });
});

describe("ui scale application (managed style element)", () => {
  beforeEach(() => {
    resetDom();
    // Each scale test starts from the defaults on BOTH surfaces: the
    // multiplier (appSettings) and the config (earlier tests in this file
    // mutate the shared store singleton — reset() re-defaults and applies).
    appSettings.update({ uiScalePercent: 100 });
    appearance.reset();
  });

  it("keeps the default (no element) when the scale is 100", () => {
    appearance.refresh();
    expect(document.getElementById("mygitui-appearance")).toBeNull();
  });

  it("keeps the style element alive for a scale-only change and drops it at 100", () => {
    appSettings.update({ uiScalePercent: 125 });
    appearance.refresh();
    const element = document.getElementById("mygitui-appearance");
    expect(element).not.toBeNull();
    expect(element!.textContent).toContain("font-size: calc(100% * 1.25)");
    // No token overrides: the default tokens must not be re-injected.
    expect(element!.textContent).not.toContain("--background:");

    appSettings.update({ uiScalePercent: 100 });
    appearance.refresh();
    expect(document.getElementById("mygitui-appearance")).toBeNull();
  });
});

describe("lazy composer & CSS cache (cold module boot)", () => {
  beforeEach(() => {
    resetDom();
    appSettings.update({ uiScalePercent: 100 });
  });

  it("applies cached CSS synchronously on cold init without waiting for the composer", async () => {
    vi.resetModules();
    const customConfig = normalizeAppearance({ baseColor: "taupe", theme: "violet" });
    const code = encodeAppearance(customConfig);
    const cachedCss = ":root {\n\t--background: oklch(0.99 0 0);\n}\n.dark {\n\t--background: oklch(0.15 0 0);\n}";
    window.localStorage.setItem(APPEARANCE_STORAGE_KEY, JSON.stringify(customConfig));
    window.localStorage.setItem(
      APPEARANCE_CSS_CACHE_KEY,
      JSON.stringify({ v: 2, code, css: cachedCss }),
    );

    const fresh = await import("./appearance.svelte");
    fresh.appearance.init();

    // Zero-FOUC invariant: style is in the DOM synchronously and ready is true.
    expect(fresh.appearance.ready).toBe(true);
    expect(document.getElementById("mygitui-appearance")?.textContent).toBe(cachedCss);
  });

  it("falls back to async composer on cold cache, writes style, and populates cache", async () => {
    vi.resetModules();
    const customConfig = normalizeAppearance({ baseColor: "taupe" });
    const code = encodeAppearance(customConfig);
    window.localStorage.setItem(APPEARANCE_STORAGE_KEY, JSON.stringify(customConfig));
    // Seed a mismatched cache entry to verify stale caches are ignored.
    window.localStorage.setItem(
      APPEARANCE_CSS_CACHE_KEY,
      JSON.stringify({ v: 1, code: "stale-code", css: ":root { --background: red; }" }),
    );

    const fresh = await import("./appearance.svelte");
    fresh.appearance.init();
    expect(fresh.appearance.ready).toBe(false);

    await fresh.appearance.whenReady();
    expect(fresh.appearance.ready).toBe(true);

    const taupe = getBaseColor("taupe")!;
    const applied = document.getElementById("mygitui-appearance")?.textContent ?? "";
    expect(applied).toContain(`--background: ${taupe.cssVars.light.background}`);
    expect(applied).not.toContain("red");

    const storedCache = JSON.parse(window.localStorage.getItem(APPEARANCE_CSS_CACHE_KEY)!);
    expect(storedCache.code).toBe(code);
    expect(storedCache.css).toBe(applied);
  });

  it("drops stale async apply if reset() runs before the composer resolves", async () => {
    vi.resetModules();
    const fresh = await import("./appearance.svelte");
    fresh.appearance.init();

    fresh.appearance.set({ baseColor: "taupe" });
    const inFlight = fresh.appearance.whenReady();
    fresh.appearance.reset();

    await inFlight;
    expect(document.getElementById("mygitui-appearance")).toBeNull();
    expect(window.localStorage.getItem(APPEARANCE_CSS_CACHE_KEY)).toBeNull();
  });

  it("dispatches APPEARANCE_EVENT after the async composer writes <style> on a cold cache", async () => {
    vi.resetModules();
    const customConfig = normalizeAppearance({ baseColor: "taupe", theme: "violet" });
    window.localStorage.setItem(APPEARANCE_STORAGE_KEY, JSON.stringify(customConfig));

    const fresh = await import("./appearance.svelte");
    const observed: Array<{ detail: unknown; styleAtEvent: string | null }> = [];
    const listener = (event: Event) => {
      observed.push({
        detail: (event as CustomEvent).detail,
        styleAtEvent: document.getElementById("mygitui-appearance")?.textContent ?? null,
      });
    };
    window.addEventListener(APPEARANCE_EVENT, listener);
    try {
      fresh.appearance.init();
      expect(fresh.appearance.ready).toBe(false);
      expect(observed).toHaveLength(0);

      await fresh.appearance.whenReady();
      expect(observed).toHaveLength(1);
      expect(observed[0]!.detail).toEqual(customConfig);
      const taupe = getBaseColor("taupe")!;
      expect(observed[0]!.styleAtEvent).toContain(`--background: ${taupe.cssVars.light.background}`);
    } finally {
      window.removeEventListener(APPEARANCE_EVENT, listener);
    }
  });
});
