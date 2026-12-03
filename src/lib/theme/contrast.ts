/**
 * Contrast guardrails for the appearance engine: WCAG 2.x contrast ratios
 * computed straight from the oklch token strings the customizer emits, with
 * lightness-only repair passes that keep a token's hue (and its look) while
 * making it readable.
 *
 * The customizer's hand-tuned presets assume paired use — `--primary` fills
 * always sit under `--primary-foreground` text, etc. — but nothing enforced
 * it: several theme ramps pair a near-white yellow fill with a light
 * foreground (≈1.6:1), and colored primaries used as *ink* on the background
 * (chips, links, ref badges) fall far below 4.5:1 for light yellows and
 * dark reds alike. The composer runs these helpers over the composed token
 * sets so every fill/foreground pair and the derived `--primary-ink` /
 * `--primary-hover` variants are readable in both schemes, whatever theme
 * colors the user picks.
 *
 * Pure string-in/string-out: unparsable values (color-mix, named colors,
 * alpha-carrying overlays) pass through untouched — a missed repair must
 * never corrupt a working token.
 */

/** One parsed `oklch(L C H[/A])` color. Alpha `null` means "not specified". */
export interface Oklch {
	l: number;
	c: number;
	h: number;
	alpha: number | null;
}

const OKLCH_RE =
	/^oklch\(\s*([\d.]+)(%?)\s+([\d.]+)\s+([\d.]+)(?:\s*\/\s*([\d.]+%?)\s*)?\)$/i;

/** Parses the oklch subset the theme tokens use; `null` for anything else. */
export function parseOklch(value: string): Oklch | null {
	const match = OKLCH_RE.exec(value.trim());
	if (!match) return null;
	let l = Number(match[1]);
	if (match[2] === "%") l /= 100;
	let alpha: number | null = null;
	if (match[5] !== undefined) {
		alpha = match[5].endsWith("%")
			? Number(match[5].slice(0, -1)) / 100
			: Number(match[5]);
	}
	return { l, c: Number(match[3]), h: Number(match[4]), alpha };
}

/** Renders back to the `oklch()` string form the token sets use. */
export function oklchToCss(color: Oklch): string {
	const { l, c, h, alpha } = color;
	const base = `oklch(${round(l, 4)} ${round(c, 4)} ${round(h, 2)})`;
	return alpha === null ? base : `${base} / ${round(alpha, 4)}`;
}

function round(value: number, digits: number): string {
	return String(Number(value.toFixed(digits)));
}

/** oklch → linear-light sRGB (Björn Ottosson's oklab matrices). */
function oklchToLinearSrgb({ l, c, h }: Oklch): [number, number, number] {
	const cosH = Math.cos((h * Math.PI) / 180);
	const sinH = Math.sin((h * Math.PI) / 180);
	const la = l + 0.3963377774 * c * cosH + 0.2158037573 * c * sinH;
	const mb = l - 0.1055613458 * c * cosH - 0.0638541728 * c * sinH;
	const sc = l - 0.0894841775 * c * cosH - 1.291485548 * c * sinH;
	const L = la ** 3;
	const M = mb ** 3;
	const S = sc ** 3;
	return [
		4.0767416621 * L - 3.3077115913 * M + 0.2309699292 * S,
		-1.2684380046 * L + 2.6097574011 * M - 0.3413193965 * S,
		-0.0041960863 * L - 0.7034186147 * M + 1.707614701 * S,
	];
}

function clamp01(channel: number): number {
	return Math.min(Math.max(channel, 0), 1);
}

/** WCAG 2.x relative luminance of an oklch color (linear-light sRGB channels). */
export function relativeLuminance(color: Oklch): number {
	const [r, g, b] = oklchToLinearSrgb(color);
	return 0.2126 * clamp01(r) + 0.7152 * clamp01(g) + 0.0722 * clamp01(b);
}

/** WCAG 2.x contrast ratio; `null` when either side is not oklch. */
export function contrastRatio(a: string, b: string): number | null {
	const ca = parseOklch(a);
	const cb = parseOklch(b);
	if (!ca || !cb) return null;
	const la = luminanceOf(ca);
	const lb = luminanceOf(cb);
	const [hi, lo] = la >= lb ? [la, lb] : [lb, la];
	return (hi + 0.05) / (lo + 0.05);
}

/** Contrast of `color` (defaulting its alpha over black, like CSS does). */
function luminanceOf(color: Oklch): number {
	return color.alpha !== null && color.alpha < 1
		? relativeLuminance(color) * color.alpha
		: relativeLuminance(color);
}

function contrastLuminance(lumA: number, lumB: number): number {
	const hi = Math.max(lumA, lumB);
	const lo = Math.min(lumA, lumB);
	return (hi + 0.05) / (lo + 0.05);
}

/**
 * The best achievable contrast for a hue/chroma pair against `bgs`: scan the
 * lightness axis finely and take the max minimum-contrast across all surfaces.
 */
function bestContrast(c: number, h: number, bgLums: number[]): { l: number; ratio: number } {
	let best = { l: 0, ratio: 0 };
	for (let i = 0; i <= 100; i++) {
		const l = i / 100;
		const lum = relativeLuminance({ l, c, h, alpha: null });
		let minRatio = Infinity;
		for (const bgLum of bgLums) {
			const ratio = contrastLuminance(lum, bgLum);
			if (ratio < minRatio) minRatio = ratio;
		}
		if (minRatio > best.ratio) best = { l, ratio: minRatio };
	}
	return best;
}

/**
 * The readable variant of `color` against `bg`: the same hue at the closest
 * lightness that reaches `target` contrast — a foreground pair that already
 * passes is returned untouched (hand-tuned presets keep their exact
 * strings), one that falls short is repaired; when chroma makes the target
 * unreachable the fallback desaturates toward gray. Used both to pair
 * `*-foreground` tokens with their fills and to derive `--primary-ink`
 * (chips, links and badges that paint `--primary` as TEXT stay legible for
 * any theme color). Unparsable inputs pass through.
 */
export function inkFor(color: string, bg: string, target = 4.5): string {
	return inkForSurfaces(color, [bg], target);
}

/**
 * Like {@link inkFor}, but ensures `color` reaches `target` contrast against
 * every valid oklch surface in `surfaces` simultaneously (e.g. `muted-foreground`
 * on `background`, `card`, `popover`, and `muted`).
 */
export function inkForSurfaces(color: string, surfaces: readonly string[], target = 4.5): string {
	const parsed = parseOklch(color);
	if (!parsed) return color;
	const bgLums: number[] = [];
	for (const surface of surfaces) {
		const bgParsed = parseOklch(surface);
		if (bgParsed) bgLums.push(luminanceOf(bgParsed));
	}
	if (bgLums.length === 0) return color;
	const fgLum = luminanceOf(parsed);
	if (bgLums.every((bgLum) => contrastLuminance(fgLum, bgLum) >= target)) {
		return color;
	}
	const repaired = repair(parsed, bgLums, target);
	return repaired === null ? color : oklchToCss(repaired);
}

function searchDirection(
	color: Oklch,
	bgLums: number[],
	target: number,
	towardLight: boolean,
	startL: number,
): Oklch | null {
	const passes = (cand: Oklch): boolean => {
		const lum = relativeLuminance(cand);
		return bgLums.every((bgLum) => contrastLuminance(lum, bgLum) >= target);
	};
	let lo = towardLight ? startL : 0;
	let hi = towardLight ? 1 : startL;
	let best: Oklch | null = null;
	for (let i = 0; i < 24; i++) {
		const mid = (lo + hi) / 2;
		const cand: Oklch = { ...color, l: mid };
		if (passes(cand)) {
			best = cand;
			// Keep moving toward startL (smaller change wins).
			if (towardLight) hi = mid;
			else lo = mid;
		} else if (towardLight) {
			lo = mid;
		} else {
			hi = mid;
		}
		if (hi - lo < 0.002) break;
	}
	return best;
}

function repair(color: Oklch, bgLums: number[], target: number): Oklch | null {
	const avgBgLum = bgLums.reduce((sum, l) => sum + l, 0) / bgLums.length;
	const primaryTowardLight = luminanceOf(color) >= avgBgLum;

	// First try moving away from the background in the original polarity.
	const sameSide = searchDirection(color, bgLums, target, primaryTowardLight, color.l);
	if (sameSide) return sameSide;

	// If the original polarity cannot reach `target` (e.g. white text on a bright
	// midtone fill), search the opposite polarity from the boundary inward.
	const oppositeSide = searchDirection(
		color,
		bgLums,
		target,
		!primaryTowardLight,
		primaryTowardLight ? 0.5 : 0.5,
	);
	if (oppositeSide) return oppositeSide;

	// Chroma fallback: gray-ward at the best-scan lightness until it passes.
	const { l } = bestContrast(color.c, color.h, bgLums);
	const passes = (cand: Oklch): boolean => {
		const lum = relativeLuminance(cand);
		return bgLums.every((bgLum) => contrastLuminance(lum, bgLum) >= target);
	};
	for (let k = 0; k <= 20; k++) {
		const cand: Oklch = { l, c: color.c * (1 - k / 20), h: color.h, alpha: color.alpha };
		if (passes(cand)) return cand;
	}
	return null;
}

const CONTRAST_PAIRS: ReadonlyArray<readonly [fill: string, fg: string]> = [
	["background", "foreground"],
	["card", "card-foreground"],
	["popover", "popover-foreground"],
	["primary", "primary-foreground"],
	["secondary", "secondary-foreground"],
	["accent", "accent-foreground"],
	["destructive", "destructive-foreground"],
	["sidebar", "sidebar-foreground"],
	["sidebar-primary", "sidebar-primary-foreground"],
	["sidebar-accent", "sidebar-accent-foreground"],
];

const LIGHT_SYNTAX_TOKENS: Readonly<Record<string, string>> = {
	"syntax-string": "oklch(0.45 0.14 148)",
	"syntax-number": "oklch(0.45 0.17 255)",
	"syntax-function": "oklch(0.46 0.19 295)",
	"syntax-type": "oklch(0.47 0.15 48)",
	"syntax-constant": "oklch(0.45 0.16 215)",
};

const DARK_SYNTAX_TOKENS: Readonly<Record<string, string>> = {
	"syntax-string": "oklch(0.79 0.14 148)",
	"syntax-number": "oklch(0.79 0.12 240)",
	"syntax-function": "oklch(0.79 0.13 295)",
	"syntax-type": "oklch(0.80 0.13 60)",
	"syntax-constant": "oklch(0.80 0.11 200)",
};

/**
 * Returns surfaces from `candidates` that exist on `scheme` and share the same
 * dark/light polarity as `anchor` (preventing impossible simultaneous targets
 * if a custom theme uses an inverted surface token).
 */
function samePolaritySurfaces(
	scheme: Record<string, string>,
	anchorKey: string,
	candidates: readonly string[],
): string[] {
	const anchorRaw = scheme[anchorKey];
	const anchor = anchorRaw ? parseOklch(anchorRaw) : null;
	const anchorIsDark = anchor ? luminanceOf(anchor) < 0.35 : null;
	const out: string[] = [];
	for (const key of candidates) {
		const raw = scheme[key];
		if (!raw) continue;
		const parsed = parseOklch(raw);
		if (!parsed) continue;
		if (anchorIsDark !== null && (luminanceOf(parsed) < 0.35) !== anchorIsDark) continue;
		out.push(raw);
	}
	return out;
}

/**
 * Shared contrast guardrails applied to both built-in presets and tweakcn
 * custom themes:
 * - repairs every fill/foreground token pair below 4.5:1
 * - ensures `muted-foreground` reads ≥4.5:1 on same-polarity container surfaces
 * - derives readable `--primary-ink` and press-in `--primary-hover`
 * - derives contrast-checked `--syntax-*` tokens for the code editor & markdown
 */
export function applySchemeContrastGuardrails(scheme: Record<string, string>): void {
	for (const [fill, fg] of CONTRAST_PAIRS) {
		if (scheme[fill] && scheme[fg]) {
			scheme[fg] = inkFor(scheme[fg], scheme[fill]);
		}
	}

	const primaryAnchor = scheme.background ? "background" : "card";
	const textSurfaces = samePolaritySurfaces(scheme, primaryAnchor, [
		"background",
		"card",
		"popover",
		"muted",
	]);
	if (scheme["muted-foreground"] && textSurfaces.length > 0) {
		scheme["muted-foreground"] = inkForSurfaces(scheme["muted-foreground"], textSurfaces);
	}

	const inkSurfaces = samePolaritySurfaces(scheme, primaryAnchor, [
		"background",
		"card",
		"popover",
	]);
	if (scheme.primary && inkSurfaces.length > 0) {
		scheme["primary-ink"] = inkForSurfaces(scheme.primary, inkSurfaces);
	}

	if (scheme.primary && scheme["primary-foreground"]) {
		scheme["primary-hover"] = hoverShift(scheme.primary, scheme["primary-foreground"]);
	}

	const codeAnchor = scheme.card ? "card" : "background";
	const codeSurfaces = samePolaritySurfaces(scheme, codeAnchor, ["card", "background", "muted"]);
	if (codeSurfaces.length > 0) {
		const anchorParsed = parseOklch(codeSurfaces[0]);
		const isDark = anchorParsed ? luminanceOf(anchorParsed) < 0.35 : false;
		const defaults = isDark ? DARK_SYNTAX_TOKENS : LIGHT_SYNTAX_TOKENS;
		for (const [key, fallback] of Object.entries(defaults)) {
			const base = scheme[key] ?? fallback;
			scheme[key] = inkForSurfaces(base, codeSurfaces);
		}
	}
}

/**
 * The hover variant of a fill: one lightness step away from its own
 * foreground, so hover grows text contrast instead of eating it — the old
 * `bg-primary/80` / `brightness-110` hovers composited light fills (yellow)
 * toward white and away from their dark text, dropping the pair below 4.5:1.
 * Light-mode buttons darken on hover, dark-mode buttons lighten — the
 * standard GitHub/Bootstrap press-in look, and hue and chroma are untouched.
 * Unparsable inputs pass through.
 */
export function hoverShift(color: string, fg: string, step = 0.04): string {
	const parsed = parseOklch(color);
	const fgParsed = parseOklch(fg);
	if (!parsed || !fgParsed) return color;
	const l = Math.min(1, Math.max(0, parsed.l + (fgParsed.l >= parsed.l ? -step : step)));
	return oklchToCss({ ...parsed, l });
}
