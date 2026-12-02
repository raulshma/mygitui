/**
 * Parses pasted CSS from tweakcn's Code tab (`:root { ... }` and `.dark { ... }`)
 * into normalized light/dark token maps.
 *
 * Accepts both Tailwind v4 full color values (`oklch(...)`, `#hex`, `rgb(...)`,
 * `hsl(...)`) and Tailwind v3 bare HSL triplets (`215 20.2% 65.1%`). Only
 * whitelisted shadcn/ui semantic color tokens plus `--radius` and `--font-sans`
 * are retained; unsafe declarations are dropped.
 */
import { normalizeColorToOklch } from "./color.js";
import {
	TWEAKCN_COLOR_TOKEN_SET,
	sanitizeFontSans,
	sanitizeRadius,
} from "./types.js";

export interface ParsedCssTheme {
	light: Record<string, string>;
	dark: Record<string, string>;
	radius?: string;
	fontSans?: string;
}

const ROOT_BLOCK_RE = /:root\s*\{([^}]*)\}/gi;
const DARK_BLOCK_RE = /\.dark\s*\{([^}]*)\}/gi;
const DECL_RE = /--([a-z0-9-]+)\s*:\s*([^;]+);?/gi;

function extractDecls(block: string): Map<string, string> {
	const cleaned = block.replace(/\/\*[\s\S]*?\*\//g, "");
	const map = new Map<string, string>();
	let match: RegExpExecArray | null;
	DECL_RE.lastIndex = 0;
	while ((match = DECL_RE.exec(cleaned)) !== null) {
		const name = match[1].trim().toLowerCase();
		const value = match[2].trim();
		if (name && value) {
			map.set(name, value);
		}
	}
	return map;
}

function collectBlocks(css: string, re: RegExp): Map<string, string> {
	const merged = new Map<string, string>();
	re.lastIndex = 0;
	let match: RegExpExecArray | null;
	while ((match = re.exec(css)) !== null) {
		for (const [k, v] of extractDecls(match[1])) {
			merged.set(k, v);
		}
	}
	return merged;
}

function normalizeTokenMap(raw: Map<string, string>): Record<string, string> {
	const out: Record<string, string> = {};
	for (const [key, value] of raw) {
		if (!TWEAKCN_COLOR_TOKEN_SET.has(key)) continue;
		const normalized = normalizeColorToOklch(value);
		if (normalized) {
			out[key] = normalized;
		}
	}
	return out;
}

/**
 * Parses tweakcn CSS into a `ParsedCssTheme`. Returns `null` if no valid
 * color tokens were found in either `:root` or `.dark`.
 */
export function parseTweakcnCss(css: string): ParsedCssTheme | null {
	if (!css || typeof css !== "string") return null;

	const rootRaw = collectBlocks(css, ROOT_BLOCK_RE);
	const darkRaw = collectBlocks(css, DARK_BLOCK_RE);

	// Fallback: if the user pasted bare `--background: ...;` lines without
	// wrapping them in `:root { ... }`, treat them as light tokens.
	if (rootRaw.size === 0 && darkRaw.size === 0) {
		for (const [k, v] of extractDecls(css)) {
			rootRaw.set(k, v);
		}
	}

	const light = normalizeTokenMap(rootRaw);
	const dark = normalizeTokenMap(darkRaw);

	if (Object.keys(light).length === 0 && Object.keys(dark).length === 0) {
		return null;
	}

	// If only one scheme was provided, mirror it as fallback for the other.
	const finalLight = Object.keys(light).length > 0 ? light : { ...dark };
	const finalDark = Object.keys(dark).length > 0 ? dark : { ...light };

	const radius = sanitizeRadius(rootRaw.get("radius") ?? darkRaw.get("radius"));
	const fontSans = sanitizeFontSans(rootRaw.get("font-sans") ?? darkRaw.get("font-sans"));

	return {
		light: finalLight,
		dark: finalDark,
		...(radius ? { radius } : {}),
		...(fontSans ? { fontSans } : {}),
	};
}
