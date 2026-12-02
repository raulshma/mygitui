/**
 * Color format normalizer for tweakcn themes: converts `#hex`, `rgb()/rgba()`,
 * `hsl()/hsla()`, bare HSL triplets (`215 20.2% 65.1%`), and `oklch()` into
 * canonical `oklch(L C H)` / `oklch(L C H / A)` strings.
 *
 * Normalizing on import ensures `lib/theme/contrast.ts` (`parseOklch`) and
 * `lib/components/graph/palette.ts` (`resolveColor`) work identically for
 * tweakcn themes and built-in shadcn-svelte presets.
 */
import { oklchToCss, parseOklch } from "../contrast.js";
import { isSafeCssValue } from "./types.js";

const HEX_RE = /^#([0-9a-f]{3}|[0-9a-f]{4}|[0-9a-f]{6}|[0-9a-f]{8})$/i;
const RGB_RE =
	/^rgba?\(\s*([\d.]+%?)\s*[,\s]\s*([\d.]+%?)\s*[,\s]\s*([\d.]+%?)(?:\s*[,/]\s*([\d.]+%?))?\s*\)$/i;
const HSL_RE =
	/^hsla?\(\s*([\d.]+)(?:deg)?\s*[,\s]\s*([\d.]+)%\s*[,\s]\s*([\d.]+)%(?:\s*[,/]\s*([\d.]+%?))?\s*\)$/i;
const BARE_HSL_RE =
	/^([\d.]+)(?:deg)?\s+([\d.]+)%\s+([\d.]+)%(?:\s*\/\s*([\d.]+%?))?$/i;

/**
 * Normalizes a CSS color string to `oklch(...)`. Returns `null` when the input
 * is unsafe or cannot be parsed as a color.
 */
export function normalizeColorToOklch(raw: string): string | null {
	const value = raw.trim();
	if (!isSafeCssValue(value)) return null;

	const existing = parseOklch(value);
	if (existing) {
		return oklchToCss(existing);
	}

	const hex = parseHex(value);
	if (hex) return srgbToOklchCss(hex);

	const rgb = parseRgb(value);
	if (rgb) return srgbToOklchCss(rgb);

	const hsl = parseHsl(value);
	if (hsl) return srgbToOklchCss(hsl);

	return null;
}

interface Rgba {
	r: number; // 0..1
	g: number; // 0..1
	b: number; // 0..1
	a: number | null; // 0..1 or null if omitted
}

function parseAlpha(raw: string | undefined): number | null {
	if (raw === undefined) return null;
	const n = raw.endsWith("%") ? Number(raw.slice(0, -1)) / 100 : Number(raw);
	if (!Number.isFinite(n)) return null;
	const clamped = Math.min(Math.max(n, 0), 1);
	return clamped >= 1 ? null : clamped;
}

function parseHex(value: string): Rgba | null {
	const m = HEX_RE.exec(value);
	if (!m) return null;
	const h = m[1];
	if (h.length === 3 || h.length === 4) {
		const r = parseInt(h[0] + h[0], 16) / 255;
		const g = parseInt(h[1] + h[1], 16) / 255;
		const b = parseInt(h[2] + h[2], 16) / 255;
		const a = h.length === 4 ? parseInt(h[3] + h[3], 16) / 255 : null;
		return { r, g, b, a: a !== null && a < 1 ? a : null };
	}
	const r = parseInt(h.slice(0, 2), 16) / 255;
	const g = parseInt(h.slice(2, 4), 16) / 255;
	const b = parseInt(h.slice(4, 6), 16) / 255;
	const a = h.length === 8 ? parseInt(h.slice(6, 8), 16) / 255 : null;
	return { r, g, b, a: a !== null && a < 1 ? a : null };
}

function parseRgbChannel(raw: string): number {
	const n = raw.endsWith("%") ? (Number(raw.slice(0, -1)) / 100) * 255 : Number(raw);
	return Math.min(Math.max(n / 255, 0), 1);
}

function parseRgb(value: string): Rgba | null {
	const m = RGB_RE.exec(value);
	if (!m) return null;
	return {
		r: parseRgbChannel(m[1]),
		g: parseRgbChannel(m[2]),
		b: parseRgbChannel(m[3]),
		a: parseAlpha(m[4]),
	};
}

function parseHsl(value: string): Rgba | null {
	const m = HSL_RE.exec(value) ?? BARE_HSL_RE.exec(value);
	if (!m) return null;
	const h = ((Number(m[1]) % 360) + 360) % 360;
	const s = Math.min(Math.max(Number(m[2]) / 100, 0), 1);
	const l = Math.min(Math.max(Number(m[3]) / 100, 0), 1);
	const a = parseAlpha(m[4]);

	const c = (1 - Math.abs(2 * l - 1)) * s;
	const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
	const m0 = l - c / 2;

	let r1 = 0;
	let g1 = 0;
	let b1 = 0;
	if (h < 60) [r1, g1, b1] = [c, x, 0];
	else if (h < 120) [r1, g1, b1] = [x, c, 0];
	else if (h < 180) [r1, g1, b1] = [0, c, x];
	else if (h < 240) [r1, g1, b1] = [0, x, c];
	else if (h < 300) [r1, g1, b1] = [x, 0, c];
	else [r1, g1, b1] = [c, 0, x];

	return { r: r1 + m0, g: g1 + m0, b: b1 + m0, a };
}

function srgbToLinear(c: number): number {
	return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

/** sRGB → linear sRGB → Oklab → OKLCH (Björn Ottosson's reference matrices). */
function srgbToOklchCss({ r, g, b, a }: Rgba): string {
	const lr = srgbToLinear(r);
	const lg = srgbToLinear(g);
	const lb = srgbToLinear(b);

	const l = Math.cbrt(0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb);
	const m = Math.cbrt(0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb);
	const s = Math.cbrt(0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb);

	const L = 0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s;
	const A = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
	const B = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;

	const C = Math.hypot(A, B);
	let H = C < 1e-6 ? 0 : (Math.atan2(B, A) * 180) / Math.PI;
	if (H < 0) H += 360;

	return oklchToCss({
		l: Math.min(Math.max(L, 0), 1),
		c: C < 1e-6 ? 0 : C,
		h: C < 1e-6 ? 0 : H,
		alpha: a,
	});
}
