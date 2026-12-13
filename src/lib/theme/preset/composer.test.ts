/**
 * Tests for the theme composer (src/lib/theme/preset/composer).
 *
 * Merge order must mirror upstream `buildRegistryTheme`: base color full
 * set → theme override → chart color → menu accent → radius (light only) →
 * contrast guardrails (fill/foreground repairs + primary-ink/-hover).
 */
import { describe, expect, it } from "vitest";

import { contrastRatio, parseOklch } from "../contrast";
import { DEFAULT_APPEARANCE, type AppearanceConfig } from "./codec";
import { buildFontVars, buildThemeVars } from "./composer";
import { getBaseColor, getTheme } from "./themes";

function config(overrides: Partial<AppearanceConfig>): AppearanceConfig {
  return { ...DEFAULT_APPEARANCE, ...overrides };
}

describe("buildThemeVars", () => {
  it("returns the base color's full sets for a plain config", () => {
    const base = getBaseColor("neutral")!;
    const { light, dark } = buildThemeVars(config({}));
    expect(light.background).toBe(base.cssVars.light.background);
    expect(light["muted-foreground"]).toBe(base.cssVars.light["muted-foreground"]);
    expect(dark.background).toBe(base.cssVars.dark.background);
    // Dark scheme keeps its own radius absence (never overridden there).
    expect(dark.radius).toBeUndefined();
  });

  it("lets the theme override the base color key-by-key", () => {
    const theme = getTheme("red")!;
    const { light, dark } = buildThemeVars(config({ theme: "red" }));
    expect(light.primary).toBe(theme.cssVars.light.primary);
    expect(dark.primary).toBe(theme.cssVars.dark.primary);
    // Non-overridden keys stay from the base color.
    expect(light.background).toBe(getBaseColor("neutral")!.cssVars.light.background);
  });

  it("applies the chart color ramp from the chart theme", () => {
    const chart = getTheme("blue")!;
    const { light, dark } = buildThemeVars(
      config({ theme: "red", chartColor: "blue" }),
    );
    expect(light["chart-1"]).toBe(chart.cssVars.light["chart-1"]);
    expect(dark["chart-5"]).toBe(chart.cssVars.dark["chart-5"]);
    // Primary still comes from the theme, not the chart theme.
    expect(light.primary).toBe(getTheme("red")!.cssVars.light.primary);
  });

  it("bold menu accent derives accent from primary in both schemes", () => {
    const subtle = buildThemeVars(config({ theme: "green" }));
    const bold = buildThemeVars(config({ theme: "green", menuAccent: "bold" }));
    expect(bold.light.accent).toBe(bold.light.primary);
    expect(bold.light["accent-foreground"]).toBe(bold.light["primary-foreground"]);
    expect(bold.dark.accent).toBe(bold.dark.primary);
    // Subtle leaves the base color's accent untouched.
    expect(subtle.light.accent).toBe(getBaseColor("neutral")!.cssVars.light.accent);
  });

  it("overrides --radius in the light set only, and only when non-default", () => {
    expect(buildThemeVars(config({ radius: "default" })).light.radius).toBe(
      getBaseColor("neutral")!.cssVars.light.radius,
    );
    expect(buildThemeVars(config({ radius: "large" })).light.radius).toBe("0.875rem");
    expect(buildThemeVars(config({ radius: "none" })).light.radius).toBe("0rem");
  });

  it("carries the T3 stock tokens for the neutral default (both schemes)", () => {
    // The neutral default mirrors T3 Code's stock theme (true-black dark
    // canvas, blue primary, zinc light surfaces) — see
    // docs/research/t3code-default-dark-theme.md. These literals pin the
    // contract with src/app.css's static token sets.
    const { light, dark } = buildThemeVars(config({}));
    expect(dark.background).toBe("oklch(0 0 0)");
    expect(dark.card).toBe("oklch(0.1776 0 0)");
    expect(dark.primary).toBe("oklch(0.571 0.21 264)");
    expect(dark["primary-foreground"]).toBe("oklch(1 0 0)");
    expect(dark.muted).toBe("oklch(1 0 0 / 3%)");
    expect(dark.border).toBe("oklch(1 0 0 / 8%)");
    expect(dark.ring).toBe(dark.primary);
    // Dark primary as ink is repaired lighter (3.5:1 raw on card); hover
    // steps down away from the white foreground. Both are composer-derived
    // and mirrored as literals in app.css.
    expect(dark["primary-ink"]).toBe("oklch(0.5961 0.21 264)");
    expect(dark["primary-hover"]).toBe("oklch(0.531 0.21 264)");
    expect(light.background).toBe("oklch(0.992 0 0)");
    expect(light.primary).toBe("oklch(0.488 0.217 264)");
    expect(light["primary-ink"]).toBe(light.primary);
    expect(light["primary-hover"]).toBe("oklch(0.448 0.217 264)");
    expect(light.radius).toBe("0.5rem");
    // The destructive pair passes the guardrail untouched in both schemes
    // (white on the light fill, near-black on the dark salmon fill).
    expect(light["destructive-foreground"]).toBe("oklch(1 0 0)");
    expect(dark["destructive-foreground"]).toBe("oklch(0.145 0 0)");
    for (const scheme of [light, dark]) {
      expect(contrastRatio(scheme.destructive, scheme["destructive-foreground"])).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(scheme.primary, scheme["primary-foreground"])).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(scheme["primary-ink"], scheme.background)).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(scheme["primary-ink"], scheme.card)).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("falls back to neutral when given an unknown base color", () => {
    const { light } = buildThemeVars(
      config({ baseColor: "nope" as never, theme: "nope" as never }),
    );
    expect(light.background).toBe(getBaseColor("neutral")!.cssVars.light.background);
  });
});

describe("contrast guardrails", () => {
  it("repair below-threshold fill/foreground pairs (yellow, both schemes)", () => {
    for (const scheme of ["light", "dark"] as const) {
      const vars = buildThemeVars(config({ theme: "yellow" }))[scheme];
      const raw = getTheme("yellow")!.cssVars[scheme];
      // sidebar-primary ships with a near-white fg on yellow (< 4.5:1 in both schemes)…
      expect(
        contrastRatio(raw["sidebar-primary-foreground"], raw["sidebar-primary"]),
      ).toBeLessThan(4.5);
      // …and the guardrail repairs both primary and sidebar-primary past 4.5:1.
      expect(contrastRatio(vars["primary-foreground"], vars.primary)).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(vars["sidebar-primary-foreground"], vars["sidebar-primary"]),
      ).toBeGreaterThanOrEqual(4.5);
      // The fill itself keeps the theme's identity (only the fg moves).
      expect(vars.primary).toBe(raw.primary);
    }
  });

  it("derives readable --syntax-* tokens against card/background in both schemes", () => {
    const { light, dark } = buildThemeVars(config({ baseColor: "stone", theme: "orange" }));
    for (const vars of [light, dark]) {
      for (const token of [
        "syntax-string",
        "syntax-number",
        "syntax-function",
        "syntax-type",
        "syntax-constant",
      ]) {
        expect(vars[token]).toBeDefined();
        expect(contrastRatio(vars[token], vars.card)).toBeGreaterThanOrEqual(4.5);
        expect(contrastRatio(vars[token], vars.background)).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it("leave passing pairs byte-identical (red dark, neutral base)", () => {
    const red = buildThemeVars(config({ theme: "red" }));
    expect(red.dark["primary-foreground"]).toBe(
      getTheme("red")!.cssVars.dark["primary-foreground"],
    );
    const neutral = buildThemeVars(config({}));
    const base = getBaseColor("neutral")!;
    expect(neutral.light["accent-foreground"]).toBe(base.cssVars.light["accent-foreground"]);
    expect(neutral.dark["primary-foreground"]).toBe(base.cssVars.dark["primary-foreground"]);
  });

  it("derive a readable --primary-ink against the background in both schemes", () => {
    for (const scheme of ["light", "dark"] as const) {
      const vars = buildThemeVars(config({ theme: "yellow" }))[scheme];
      const ink = parseOklch(vars["primary-ink"])!;
      expect(contrastRatio(vars["primary-ink"], vars.background)).toBeGreaterThanOrEqual(4.5);
      // Hue preserved: the ink stays the theme color, not a gray.
      expect(ink.h).toBeCloseTo(parseOklch(vars.primary)!.h, 0);
    }
  });

  it("derive --primary-hover stepping away from the foreground", () => {
    const { light, dark } = buildThemeVars(config({ theme: "yellow" }));
    // Direction follows the pair, not the scheme: yellow's foreground is
    // darker than its fill in both schemes — hover lightens both fills
    // (away from the fg).
    const lightHover = parseOklch(light["primary-hover"])!;
    expect(lightHover.l).toBeGreaterThan(parseOklch(light.primary)!.l);
    const darkHover = parseOklch(dark["primary-hover"])!;
    expect(darkHover.l).toBeGreaterThan(parseOklch(dark.primary)!.l);
    // The neutral default is T3's blue primary with a WHITE foreground in
    // both schemes, so hover steps DOWN (away from the fg) there.
    const neutral = buildThemeVars(config({}));
    expect(parseOklch(neutral.light["primary-hover"])!.l).toBeLessThan(
      parseOklch(neutral.light.primary)!.l,
    );
    expect(parseOklch(neutral.dark["primary-hover"])!.l).toBeLessThan(
      parseOklch(neutral.dark.primary)!.l,
    );
  });

  it("guard the bold accent pair after accent := primary", () => {
    const bold = buildThemeVars(config({ theme: "yellow", menuAccent: "bold" }));
    expect(bold.light.accent).toBe(bold.light.primary);
    expect(
      contrastRatio(bold.light["accent-foreground"], bold.light.accent),
    ).toBeGreaterThanOrEqual(4.5);
    expect(
      contrastRatio(bold.dark["accent-foreground"], bold.dark.accent),
    ).toBeGreaterThanOrEqual(4.5);
  });
});

describe("buildFontVars", () => {
  it("uses the body font for --font-sans and inherit falls back to it", () => {
    const fonts = buildFontVars({ font: "figtree", fontHeading: "inherit" });
    expect(fonts.sans).toBe("'Figtree Variable', sans-serif");
    expect(fonts.heading).toBe(fonts.sans);
  });

  it("resolves an explicit heading font independently", () => {
    const fonts = buildFontVars({ font: "inter", fontHeading: "playfair-display" });
    expect(fonts.sans).toBe("'Inter Variable', sans-serif");
    expect(fonts.heading).toBe("'Playfair Display Variable', serif");
  });

  it("treats mono body fonts as the UI face (upstream applies them to html)", () => {
    const fonts = buildFontVars({ font: "jetbrains-mono", fontHeading: "inherit" });
    expect(fonts.sans).toBe("'JetBrains Mono Variable', monospace");
  });
});
