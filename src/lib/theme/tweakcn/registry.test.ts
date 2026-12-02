import { describe, expect, it, vi } from "vitest";
import { fetchTweakcnTheme, resolveTweakcnUrl } from "./registry";

describe("resolveTweakcnUrl", () => {
	it("resolves editor, share, registry, and CLI command formats", () => {
		expect(resolveTweakcnUrl("https://tweakcn.com/editor/theme?theme=catppuccin")?.registryUrl).toBe(
			"https://tweakcn.com/r/themes/catppuccin.json",
		);
		expect(resolveTweakcnUrl("https://tweakcn.com/themes/cm123abc")?.registryUrl).toBe(
			"https://tweakcn.com/r/themes/cm123abc.json",
		);
		expect(resolveTweakcnUrl("https://tweakcn.com/editor/theme/cm123abc")?.registryUrl).toBe(
			"https://tweakcn.com/r/themes/cm123abc.json",
		);
		expect(
			resolveTweakcnUrl("npx shadcn@latest add https://tweakcn.com/r/themes/modern-minimal.json")
				?.registryUrl,
		).toBe("https://tweakcn.com/r/themes/modern-minimal.json");
	});

	it("rejects non-tweakcn domains and invalid paths", () => {
		expect(resolveTweakcnUrl("https://example.com/r/themes/foo.json")).toBeNull();
		expect(resolveTweakcnUrl("https://tweakcn.com/editor/theme")).toBeNull();
		expect(resolveTweakcnUrl("not a url")).toBeNull();
	});
});

describe("fetchTweakcnTheme", () => {
	it("fetches and normalizes a registry item payload", async () => {
		const mockFetch = vi.fn().mockResolvedValue(
			new Response(
				JSON.stringify({
					name: "modern-minimal",
					cssVars: {
						theme: { radius: "0.375rem", "font-sans": "Inter, sans-serif" },
						light: {
							background: "oklch(1 0 0)",
							foreground: "oklch(0.145 0 0)",
							primary: "#2563eb",
						},
						dark: {
							background: "oklch(0.145 0 0)",
							foreground: "oklch(0.985 0 0)",
							primary: "#60a5fa",
						},
					},
				}),
				{ status: 200 },
			),
		);

		const theme = await fetchTweakcnTheme(
			"https://tweakcn.com/editor/theme?theme=modern-minimal",
			mockFetch as unknown as typeof fetch,
		);

		expect(theme.id).toBe("tweakcn:modern-minimal");
		expect(theme.name).toBe("Modern Minimal");
		expect(theme.radius).toBe("0.375rem");
		expect(theme.light.primary).toMatch(/^oklch\(/);
		expect(theme.dark.primary).toMatch(/^oklch\(/);
	});
});
