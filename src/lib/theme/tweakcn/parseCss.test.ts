import { describe, expect, it } from "vitest";
import { parseTweakcnCss } from "./parseCss";
import { normalizeColorToOklch } from "./color";

describe("normalizeColorToOklch", () => {
	it("preserves valid oklch strings", () => {
		expect(normalizeColorToOklch("oklch(0.62 0.18 250)")).toBe("oklch(0.62 0.18 250)");
		expect(normalizeColorToOklch("oklch(1 0 0 / 10%)")).toBe("oklch(1 0 0) / 0.1");
	});

	it("converts hex, rgb, hsl, and bare HSL triplets to oklch", () => {
		expect(normalizeColorToOklch("#ffffff")).toMatch(/^oklch\(1 0 0\)$/);
		expect(normalizeColorToOklch("#000000")).toMatch(/^oklch\(0 0 0\)$/);
		expect(normalizeColorToOklch("rgb(255, 255, 255)")).toMatch(/^oklch\(1 0 0\)$/);
		expect(normalizeColorToOklch("hsl(220 90% 56%)")).toMatch(/^oklch\(/);
		expect(normalizeColorToOklch("215 20.2% 65.1%")).toMatch(/^oklch\(/);
	});

	it("rejects unsafe or invalid values", () => {
		expect(normalizeColorToOklch("red; } body { display: none")).toBeNull();
		expect(normalizeColorToOklch("url(https://evil.example)")).toBeNull();
		expect(normalizeColorToOklch("not-a-color")).toBeNull();
	});
});

describe("parseTweakcnCss", () => {
	it("parses Tailwind v4 :root and .dark blocks with radius and font-sans", () => {
		const css = `
			:root {
				--background: oklch(1 0 0);
				--foreground: oklch(0.145 0 0);
				--primary: #3b82f6;
				--radius: 0.75rem;
				--font-sans: "Geist", sans-serif;
				--unknown-var: #123456;
			}
			.dark {
				--background: oklch(0.145 0 0);
				--foreground: oklch(0.985 0 0);
				--primary: hsl(217 91% 60%);
			}
		`;
		const parsed = parseTweakcnCss(css);
		expect(parsed).not.toBeNull();
		expect(parsed!.light.background).toBe("oklch(1 0 0)");
		expect(parsed!.light.primary).toMatch(/^oklch\(/);
		expect(parsed!.light["unknown-var"]).toBeUndefined();
		expect(parsed!.dark.background).toBe("oklch(0.145 0 0)");
		expect(parsed!.dark.primary).toMatch(/^oklch\(/);
		expect(parsed!.radius).toBe("0.75rem");
		expect(parsed!.fontSans).toBe("Geist, sans-serif");
	});

	it("parses Tailwind v3 bare HSL triplets and mirrors single-scheme input", () => {
		const css = `
			:root {
				--background: 0 0% 100%;
				--foreground: 222.2 84% 4.9%;
			}
		`;
		const parsed = parseTweakcnCss(css);
		expect(parsed).not.toBeNull();
		expect(parsed!.light.background).toBe("oklch(1 0 0)");
		expect(parsed!.dark.background).toBe("oklch(1 0 0)");
	});

	it("returns null for empty or malicious input", () => {
		expect(parseTweakcnCss("")).toBeNull();
		expect(parseTweakcnCss(":root { --background: url(javascript:alert(1)); }")).toBeNull();
	});
});
