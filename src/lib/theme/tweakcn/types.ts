/**
 * Types, token allowlist, and CSS value sanitization for tweakcn themes.
 *
 * tweakcn themes export the standard 29 shadcn/ui semantic color tokens in
 * light and dark sets plus optional `--radius` and `--font-sans`. Keeping a
 * strict allowlist and rejecting structural CSS characters prevents pasted or
 * fetched themes from injecting arbitrary CSS rules into `<style>`.
 */

export const TWEAKCN_THEMES_STORAGE_KEY = "mygitui.tweakcn.themes";

export const TWEAKCN_COLOR_TOKENS = [
	"background",
	"foreground",
	"card",
	"card-foreground",
	"popover",
	"popover-foreground",
	"primary",
	"primary-foreground",
	"secondary",
	"secondary-foreground",
	"muted",
	"muted-foreground",
	"accent",
	"accent-foreground",
	"destructive",
	"destructive-foreground",
	"border",
	"input",
	"ring",
	"chart-1",
	"chart-2",
	"chart-3",
	"chart-4",
	"chart-5",
	"sidebar",
	"sidebar-foreground",
	"sidebar-primary",
	"sidebar-primary-foreground",
	"sidebar-accent",
	"sidebar-accent-foreground",
	"sidebar-border",
	"sidebar-ring",
] as const;

export type TweakcnColorToken = (typeof TWEAKCN_COLOR_TOKENS)[number];

export const TWEAKCN_COLOR_TOKEN_SET: ReadonlySet<string> = new Set(TWEAKCN_COLOR_TOKENS);

export type CustomThemeSource = "url" | "css" | "preset";

export interface CustomTheme {
	id: string;
	name: string;
	source: CustomThemeSource;
	sourceUrl?: string;
	light: Record<string, string>;
	dark: Record<string, string>;
	radius?: string;
	fontSans?: string;
	createdAt: number;
}

export interface PersistedTweakcnThemes {
	themes: CustomTheme[];
	activeId: string | null;
}

/** Rejects structural/injection CSS characters in any token value. */
const UNSAFE_CSS_VALUE_RE = /[{}<>;"\\]|@import|url\s*\(|expression\s*\(|\/\*|\*\//i;

/** Valid CSS length for `--radius` (e.g. `0.5rem`, `8px`, `0`). */
const SAFE_RADIUS_RE = /^\d+(?:\.\d+)?(?:rem|px|em|%)?$|^0$/;

export function isSafeCssValue(value: string): boolean {
	const trimmed = value.trim();
	if (!trimmed || trimmed.length > 256) return false;
	return !UNSAFE_CSS_VALUE_RE.test(trimmed);
}

export function sanitizeRadius(value: string | undefined): string | undefined {
	if (!value) return undefined;
	const trimmed = value.trim();
	if (!SAFE_RADIUS_RE.test(trimmed)) return undefined;
	return trimmed;
}

export function sanitizeFontSans(value: string | undefined): string | undefined {
	if (!value) return undefined;
	const trimmed = value.trim().replace(/['"]/g, "");
	if (!trimmed || trimmed.length > 160) return undefined;
	if (UNSAFE_CSS_VALUE_RE.test(trimmed)) return undefined;
	return trimmed;
}
