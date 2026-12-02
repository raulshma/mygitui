/**
 * Reactive appearance store: the shadcn-svelte customizer state (style,
 * base color, theme, chart color, fonts, icon library, radius, menu) and
 * the runtime applier.
 *
 * Application mechanism mirrors the shadcn-svelte /create preview: a single
 * managed `<style>` element whose `:root` / `.dark` blocks override the
 * static token sets in app.css by cascade order, plus a `style-<name>` class
 * on <html> that selects the active style sheet. Both schemes are written
 * once per change; scheme switching stays class-based (see `./index.ts`) and
 * never recomputes tokens.
 *
 * Fonts load on demand: each fontsource package is a dynamic import that
 * Vite code-splits into its own CSS/font chunk, so only the selected faces
 * are ever fetched (and cached for the session). Inter ships statically —
 * it is the default body font and has no chunk at all.
 *
 * The config persists to localStorage "mygitui.appearance". Every mutation
 * normalizes through {@link normalizeAppearance}, so persisted or decoded
 * values can never put the store into an invalid state. Never throws.
 */
import {
	DEFAULT_APPEARANCE,
	decodeAppearance,
	encodeAppearance,
	normalizeAppearance,
	randomAppearance,
	type AppearanceConfig,
} from "./preset/codec.js";
import { getFont, type FontHeadingName } from "./preset/values.js";
import { hoverShift, inkFor } from "./contrast.js";
import { tweakcnThemes } from "./tweakcn/store.svelte.js";
import type { CustomTheme } from "./tweakcn/types.js";
import { appSettings } from "$lib/state/appSettings.svelte";

/** localStorage key holding the serialized {@link AppearanceConfig}. */
export const APPEARANCE_STORAGE_KEY = "mygitui.appearance";

/** localStorage key holding the precomposed CSS string keyed by preset code. */
export const APPEARANCE_CSS_CACHE_KEY = "mygitui.appearance.css";

/** Window event dispatched on every applied change (detail = config). */
export const APPEARANCE_EVENT = "mygitui:appearance";

/** id of the managed style element (stable: re-created, never duplicated). */
const STYLE_ELEMENT_ID = "mygitui-appearance";

/** id of the managed font-vars element (separate: swaps on face readiness). */
const FONT_ELEMENT_ID = "mygitui-appearance-fonts";

const FALLBACK_SANS = "'Inter Variable', sans-serif";
const CSS_CACHE_VERSION = 1;

/**
 * Preset code of the defaults. The default config's tokens and fonts are
 * exactly what app.css ships, so an exact-default store (first run, reset)
 * injects no runtime CSS at all.
 */
const DEFAULT_CODE = encodeAppearance(DEFAULT_APPEARANCE);

// ---------------------------------------------------------------------------
// Lazy theme composer: loaded only for non-default configs with a cold cache
// ---------------------------------------------------------------------------

type ComposerModule = typeof import("./preset/composer.js");
let composerModule: ComposerModule | null = null;
let composerPromise: Promise<ComposerModule> | null = null;

function loadComposer(): Promise<ComposerModule> {
	if (composerModule) return Promise.resolve(composerModule);
	if (!composerPromise) {
		composerPromise = import("./preset/composer.js").then(
			(mod) => {
				composerModule = mod;
				return mod;
			},
			(err) => {
				composerPromise = null; // allow retry on transient failure
				throw err;
			},
		);
	}
	return composerPromise;
}

// ---------------------------------------------------------------------------
// Font loading: dynamic per-font chunks (see module docstring)
// ---------------------------------------------------------------------------

const FONT_LOADERS: Record<string, () => Promise<unknown>> = {
	"noto-sans": () => import("@fontsource-variable/noto-sans"),
	"nunito-sans": () => import("@fontsource-variable/nunito-sans"),
	figtree: () => import("@fontsource-variable/figtree"),
	roboto: () => import("@fontsource-variable/roboto"),
	raleway: () => import("@fontsource-variable/raleway"),
	"dm-sans": () => import("@fontsource-variable/dm-sans"),
	"public-sans": () => import("@fontsource-variable/public-sans"),
	outfit: () => import("@fontsource-variable/outfit"),
	"jetbrains-mono": () => import("@fontsource-variable/jetbrains-mono"),
	geist: () => import("@fontsource-variable/geist"),
	"geist-mono": () => import("@fontsource-variable/geist-mono"),
	lora: () => import("@fontsource-variable/lora"),
	merriweather: () => import("@fontsource-variable/merriweather"),
	"playfair-display": () => import("@fontsource-variable/playfair-display"),
	"noto-serif": () => import("@fontsource-variable/noto-serif"),
	"roboto-slab": () => import("@fontsource-variable/roboto-slab"),
	oxanium: () => import("@fontsource-variable/oxanium"),
	manrope: () => import("@fontsource-variable/manrope"),
	"space-grotesk": () => import("@fontsource-variable/space-grotesk"),
	montserrat: () => import("@fontsource-variable/montserrat"),
	"ibm-plex-sans": () => import("@fontsource-variable/ibm-plex-sans"),
	"source-sans-3": () => import("@fontsource-variable/source-sans-3"),
	"instrument-sans": () => import("@fontsource-variable/instrument-sans"),
	"eb-garamond": () => import("@fontsource-variable/eb-garamond"),
	"instrument-serif": () => import("@fontsource/instrument-serif"),
};

/**
 * Style sheets beyond the default load on demand (one code-split CSS chunk
 * per style, kept in the document once fetched). Nova ships with app.css —
 * see the `@import` there.
 */
const STYLE_LOADERS: Partial<Record<string, () => Promise<unknown>>> = {
	vega: () => import("./styles/style-vega.css"),
	maia: () => import("./styles/style-maia.css"),
	lyra: () => import("./styles/style-lyra.css"),
	mira: () => import("./styles/style-mira.css"),
	luma: () => import("./styles/style-luma.css"),
	sera: () => import("./styles/style-sera.css"),
	rhea: () => import("./styles/style-rhea.css"),
};

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

class AppearanceStore {
	#config = $state<AppearanceConfig>(DEFAULT_APPEARANCE);
	/** In-flight / landed chunk loads, keyed by font or style name. */
	#fontChunks = new Map<string, Promise<unknown>>();
	#styleChunks = new Map<string, Promise<unknown>>();
	/** Fonts whose chunks are in the document (Inter is static). */
	#readyFonts = new Set<string>(["inter"]);
	#initialized = false;
	/** Monotonic sequence guarding out-of-order async composer applications. */
	#applySeq = 0;
	/** Active async composer apply promise (null when applied synchronously). */
	#pendingApply: Promise<void> | null = null;

	/** The current customizer config (normalized; safe to persist/share). */
	get config(): AppearanceConfig {
		return this.#config;
	}

	/** The current preset code — paste-able on shadcn-svelte.com/create. */
	get presetCode(): string {
		return encodeAppearance(this.#config);
	}

	/** True when no async token-composer load is still pending. */
	get ready(): boolean {
		return this.#pendingApply === null;
	}

	/** Resolves once the latest applied appearance's CSS is in the DOM. */
	whenReady(): Promise<void> {
		return this.#pendingApply ?? Promise.resolve();
	}

	/** Warms the theme composer chunk (e.g. when AppearanceDialog opens). */
	preloadComposer(): void {
		void loadComposer().catch(() => {});
	}

	/**
	 * Warms a font chunk without applying anything (customizer hover).
	 * Selecting the font afterwards then swaps families instantly.
	 */
	preloadFont(name: string): void {
		this.#fontChunk(name);
	}

	/**
	 * Warms a style sheet chunk without applying anything (customizer
	 * hover). Selecting the style afterwards then applies on click.
	 */
	preloadStyle(name: string): void {
		this.#styleChunk(name);
	}

	/** Init from storage and apply. Safe to call again (re-applies). */
	init(): void {
		this.#initialized = true;
		tweakcnThemes.init();
		const stored = loadStoredConfig();
		if (stored) {
			this.#config = stored;
		}
		this.#applyToDocument();
	}

	/** Currently active tweakcn custom theme, if any. */
	get activeCustomTheme(): CustomTheme | null {
		return tweakcnThemes.activeTheme;
	}

	/** Id of the currently active tweakcn custom theme, if any. */
	get activeCustomThemeId(): string | null {
		return tweakcnThemes.activeId;
	}

	/**
	 * Saves (if new/updated) and activates a tweakcn custom theme.
	 * If the theme declares a `--font-sans` matching one of the bundled fonts,
	 * it is selected automatically; style, icons, menu, and UI scale are preserved.
	 */
	applyCustomTheme(theme: CustomTheme): void {
		tweakcnThemes.upsert(theme);
		tweakcnThemes.setActive(theme.id);
		const matchedFont = matchBundledFont(theme.fontSans);
		if (matchedFont && this.#config.font !== matchedFont) {
			this.#config = normalizeAppearance({ ...this.#config, font: matchedFont });
		}
		this.#persistAndApply();
	}

	/** Activates an already-saved custom theme by id. */
	selectCustomTheme(id: string): boolean {
		const theme = tweakcnThemes.getById(id);
		if (!theme) return false;
		tweakcnThemes.setActive(id);
		const matchedFont = matchBundledFont(theme.fontSans);
		if (matchedFont && this.#config.font !== matchedFont) {
			this.#config = normalizeAppearance({ ...this.#config, font: matchedFont });
		}
		this.#persistAndApply();
		return true;
	}

	/** Clears the active custom theme and returns to the /create customizer tokens. */
	clearCustomTheme(): void {
		if (tweakcnThemes.activeId === null) return;
		tweakcnThemes.setActive(null);
		this.#persistAndApply();
	}

	/** Removes a saved custom theme; falls back to /create tokens if it was active. */
	removeCustomTheme(id: string): void {
		const wasActive = tweakcnThemes.activeId === id;
		if (!tweakcnThemes.remove(id)) return;
		if (wasActive) {
			this.#persistAndApply();
		}
	}

	/**
	 * Patches the config (a picker writes one field; the customizer may
	 * write several). Normalizes, persists, applies. Returns the effective
	 * config after normalization.
	 */
	set(patch: Partial<AppearanceConfig>): AppearanceConfig {
		// Picking a /create color or radius control returns from any active
		// tweakcn theme so the user's click takes effect immediately.
		if (
			tweakcnThemes.activeId !== null &&
			("baseColor" in patch || "theme" in patch || "chartColor" in patch)
		) {
			tweakcnThemes.setActive(null);
		}
		this.#config = normalizeAppearance({ ...this.#config, ...patch });
		this.#persistAndApply();
		return this.#config;
	}

	/**
	 * Applies a preset code (from /create or the app's own copy action).
	 * Returns false (unchanged) when the code is malformed.
	 */
	applyPresetCode(code: string): boolean {
		const config = decodeAppearance(code.trim());
		if (!config) return false;
		if (tweakcnThemes.activeId !== null) {
			tweakcnThemes.setActive(null);
		}
		this.#config = config;
		this.#persistAndApply();
		return true;
	}

	/** Randomizes everything (the "Shuffle" button). */
	shuffle(): void {
		if (tweakcnThemes.activeId !== null) {
			tweakcnThemes.setActive(null);
		}
		this.#config = randomAppearance();
		this.#persistAndApply();
	}

	/** Resets to the app's default appearance. */
	reset(): void {
		if (tweakcnThemes.activeId !== null) {
			tweakcnThemes.setActive(null);
		}
		this.#config = DEFAULT_APPEARANCE;
		this.#persistAndApply();
	}

	/**
	 * Re-applies the current state to the document without a config change.
	 * The root font-size multiplier lives in appSettings (a settings-dialog
	 * field), not the preset codec (whose codes round-trip with
	 * shadcn-svelte.com/create) — after the slider moves, this re-renders
	 * the managed style element with the new `html` font-size rule.
	 */
	refresh(): void {
		this.#applyToDocument();
	}

	#persistAndApply(): void {
		if (this.#initialized) {
			saveConfig(this.#config);
		}
		this.#applyToDocument();
		notify(this.#config);
	}

	/**
	 * Loads a chunk once per key, cached in `cache`; a failure is forgotten
	 * so a later call retries the load. `onLanded` fires once, when the chunk
	 * first succeeds.
	 */
	#chunk(
		cache: Map<string, Promise<unknown>>,
		key: string,
		load: () => Promise<unknown>,
		onLanded?: () => void,
	): Promise<unknown> {
		let chunk = cache.get(key);
		if (!chunk) {
			chunk = load();
			cache.set(key, chunk);
			void chunk.then(
				() => onLanded?.(),
				() => cache.delete(key), // forget failures so a later selection retries
			);
		}
		return chunk;
	}

	/** The font chunk for a font (null: static like Inter, or unknown). */
	#fontChunk(name: string): Promise<unknown> | null {
		const fontLoader = FONT_LOADERS[name];
		if (!fontLoader) return null;
		return this.#chunk(this.#fontChunks, name, fontLoader, () => {
			this.#readyFonts.add(name);
			// The face is in the document: if the current config was
			// waiting on it, its family swap lands now (single reflow).
			this.#applyFontVars();
		});
	}

	/** The style sheet chunk for a style (null: static like nova, unknown). */
	#styleChunk(name: string): Promise<unknown> | null {
		const styleLoader = STYLE_LOADERS[name];
		if (!styleLoader) return null;
		return this.#chunk(this.#styleChunks, name, styleLoader);
	}

	/**
	 * Writes the `--font-sans` / `--font-heading` overrides — but only once
	 * every face the current config needs is in the document. Until then the
	 * previous write (or app.css's Inter default) keeps rendering, so picking
	 * a font swaps straight to the real face with one reflow instead of a
	 * fallback flash plus a swap reflow. A font whose chunk never lands
	 * (offline) simply keeps the previous family.
	 */
	#applyFontVars(): void {
		try {
			const config = this.#config;
			for (const name of fontNames(config)) {
				if (!this.#readyFonts.has(name)) return; // previous family keeps rendering
			}
			const element = document.getElementById(FONT_ELEMENT_ID);
			const css = buildFontCss(config);
			if (!css) {
				element?.remove(); // defaults: app.css already ships these vars
			} else if (element) {
				element.textContent = css;
			} else {
				const created = document.createElement("style");
				created.id = FONT_ELEMENT_ID;
				created.textContent = css;
				document.head.appendChild(created);
			}
		} catch {
			// A theming failure must never propagate to the caller.
		}
	}

	/** Applies the current config to the DOM (fonts, tokens, style sheet). */
	#applyToDocument(): void {
		if (typeof document === "undefined") return;
		try {
			const seq = ++this.#applySeq;
			const root = document.documentElement;
			const config = this.#config;

			// Token overrides — one style element, rebuilt per change. The
			// exact default needs no element: app.css already ships those
			// tokens, and injecting them again only adds matching work. The
			// root font-size multiplier (item 42) rides the same element —
			// for the default config it is the ONLY rule injected (the
			// default tokens must not be duplicated), and it keeps the
			// element alive whenever it differs from 100%.
			const scaleCss = buildScaleCss(appSettings.uiScalePercent);
			const customTheme = tweakcnThemes.activeTheme;
			const code = encodeAppearance(config);
			const isDefaultTokens = customTheme === null && code === DEFAULT_CODE;
			if (customTheme !== null) {
				this.#pendingApply = null;
				const tokenCss = formatThemeCss(buildCustomThemeVars(customTheme, config));
				if (this.#initialized) saveCachedCss(`custom:${customTheme.id}:${config.menuAccent}`, tokenCss);
				writeStyleElement(
					STYLE_ELEMENT_ID,
					[tokenCss, scaleCss].filter((block) => block !== "").join("\n"),
				);
			} else if (isDefaultTokens) {
				this.#pendingApply = null;
				if (this.#initialized) clearCachedCss();
				writeStyleElement(STYLE_ELEMENT_ID, scaleCss);
			} else {
				let tokenCss: string | null = null;
				if (composerModule !== null) {
					tokenCss = formatThemeCss(composerModule.buildThemeVars(config));
					if (this.#initialized) saveCachedCss(code, tokenCss);
				} else {
					tokenCss = loadCachedCss(code);
				}

				if (tokenCss !== null) {
					this.#pendingApply = null;
					writeStyleElement(
						STYLE_ELEMENT_ID,
						[tokenCss, scaleCss].filter((block) => block !== "").join("\n"),
					);
				} else {
					// Cold cache and composer not yet loaded: keep any previous
					// tokens (or apply scale-only if absent) until the dynamic
					// composer chunk lands.
					if (scaleCss !== "" && !document.getElementById(STYLE_ELEMENT_ID)) {
						writeStyleElement(STYLE_ELEMENT_ID, scaleCss);
					}
					const pending = loadComposer()
						.then((mod) => {
							if (this.#applySeq !== seq) return;
							const composed = formatThemeCss(mod.buildThemeVars(config));
							if (this.#initialized) saveCachedCss(code, composed);
							const currentScaleCss = buildScaleCss(appSettings.uiScalePercent);
								writeStyleElement(
									STYLE_ELEMENT_ID,
									[composed, currentScaleCss].filter((block) => block !== "").join("\n"),
								);
								notify(config);
							})
						.catch(() => {
							// A theming failure must never propagate to the caller.
						})
						.finally(() => {
							if (this.#pendingApply === pending) {
								this.#pendingApply = null;
							}
						});
					this.#pendingApply = pending;
				}
			}

			// Fonts: kick the chunk loads; the family vars swap in through
			// #applyFontVars when the faces land (see it for the reasoning).
			for (const name of fontNames(config)) void this.#fontChunk(name);
			this.#applyFontVars();

			// Style sheet: the class activates a sheet, so defer it until that
			// sheet's chunk is in the document (nova is static, others load on
			// demand once and stay — preloads share the same in-flight chunk).
			// Last selection wins the race.
			const chunk = this.#styleChunk(config.style);
			if (chunk) {
				void chunk
					.then(() => {
						if (this.#config.style === config.style) {
							setStyleClass(root, config.style);
						}
					})
					.catch(() => {
						// Chunk failed (offline, stubbed env): select the style
						// anyway — tokens/fonts still apply, sheet rules are
						// degraded — and let a later change retry the chunk.
						if (this.#config.style === config.style) {
							setStyleClass(root, config.style);
						}
					});
				return; // Class arrives with the chunk; tokens/fonts applied.
			}
			setStyleClass(root, config.style);
		} catch {
			// A theming failure must never propagate to the caller.
		}
	}
}

export const appearance = new AppearanceStore();

// ---------------------------------------------------------------------------
// Persistence (defensive like ./index.ts: corrupt values fall back to defaults)
// ---------------------------------------------------------------------------

function loadStoredConfig(): AppearanceConfig | null {
	try {
		if (typeof localStorage === "undefined") return null;
		const raw = localStorage.getItem(APPEARANCE_STORAGE_KEY);
		if (!raw) return null;
		const parsed = JSON.parse(raw);
		if (typeof parsed !== "object" || parsed === null) return null;
		return normalizeAppearance(parsed as Partial<AppearanceConfig>);
	} catch {
		return null;
	}
}

function saveConfig(config: AppearanceConfig): void {
	try {
		if (typeof localStorage === "undefined") return;
		localStorage.setItem(APPEARANCE_STORAGE_KEY, JSON.stringify(config));
	} catch {
		// Storage may be full or unavailable; the choice stays in memory.
	}
}

function loadCachedCss(code: string): string | null {
	try {
		if (typeof localStorage === "undefined") return null;
		const raw = localStorage.getItem(APPEARANCE_CSS_CACHE_KEY);
		if (!raw) return null;
		const parsed = JSON.parse(raw) as { v?: unknown; code?: unknown; css?: unknown } | null;
		if (
			typeof parsed !== "object" ||
			parsed === null ||
			parsed.v !== CSS_CACHE_VERSION ||
			parsed.code !== code ||
			typeof parsed.css !== "string"
		) {
			return null;
		}
		return parsed.css;
	} catch {
		return null;
	}
}

function saveCachedCss(code: string, css: string): void {
	try {
		if (typeof localStorage === "undefined") return;
		localStorage.setItem(
			APPEARANCE_CSS_CACHE_KEY,
			JSON.stringify({ v: CSS_CACHE_VERSION, code, css }),
		);
	} catch {
		// Storage may be full or unavailable; the live DOM still has the CSS.
	}
}

function clearCachedCss(): void {
	try {
		if (typeof localStorage === "undefined") return;
		localStorage.removeItem(APPEARANCE_CSS_CACHE_KEY);
	} catch {
		// Best-effort hygiene.
	}
}

function notify(config: AppearanceConfig): void {
	try {
		if (typeof window === "undefined") return;
		window.dispatchEvent(new CustomEvent<AppearanceConfig>(APPEARANCE_EVENT, { detail: config }));
	} catch {
		// CustomEvent/window may be unavailable in tests; the state is set.
	}
}

// ---------------------------------------------------------------------------
// Application helpers
// ---------------------------------------------------------------------------

function writeStyleElement(id: string, css: string): void {
	const element = document.getElementById(id) as HTMLStyleElement | null;
	if (!css) {
		element?.remove();
	} else if (element) {
		element.textContent = css;
	} else {
		const created = document.createElement("style");
		created.id = id;
		created.textContent = css;
		document.head.appendChild(created);
	}
}

/** Root class selecting the active style sheet (`.style-<name>`). */
function setStyleClass(root: HTMLElement, style: string): void {
	for (const cls of Array.from(root.classList)) {
		if (cls.startsWith("style-")) root.classList.remove(cls);
	}
	root.classList.add(`style-${style}`);
}

function fontNames(config: AppearanceConfig): string[] {
	const names = [config.font];
	if (config.fontHeading !== "inherit") names.push(config.fontHeading);
	return names;
}

function formatThemeCss(composed: {
	light: Record<string, string>;
	dark: Record<string, string>;
}): string {
	return `${schemeBlock(":root", composed.light)}\n${schemeBlock(".dark", composed.dark)}`;
}

/** Builds the `:root` / `.dark` token override block for a config (lazy composer). */
export async function buildCss(config: AppearanceConfig): Promise<string> {
	const { buildThemeVars } = await loadComposer();
	return formatThemeCss(buildThemeVars(config));
}

/**
 * The root font-size multiplier rule (batch B item 42): `html { font-size:
 * calc(100% * m/100) }` scales every rem-based size (the whole Tailwind
 * spacing/typography scale) without touching app.css, which sets no html
 * font-size of its own. Empty string at 100% — the default injects no CSS.
 * The xterm font size is independent (its own px setting) and unaffected.
 */
export function buildScaleCss(percent: number): string {
	if (!Number.isFinite(percent) || percent === 100) return "";
	const safe = Math.round(percent) / 100;
	return `html {\n\tfont-size: calc(100% * ${safe});\n}`;
}

/**
 * The `--font-sans` / `--font-heading` override block for a config. Null for
 * the defaults: app.css ships those exact vars, so nothing gets injected.
 */
export function buildFontCss(config: AppearanceConfig): string | null {
	if (config.font === "inter" && config.fontHeading === "inherit") return null;
	const body = getFont(config.font);
	const heading = getFont(config.fontHeading);
	const sans = body?.family ?? FALLBACK_SANS;
	const headingFamily = heading?.family ?? sans;
	return schemeBlock(":root", { "--font-sans": sans, "--font-heading": headingFamily });
}

function schemeBlock(selector: string, vars: Record<string, string>): string {
	const lines = Object.entries(vars)
		.map(([name, value]) => `\t--${name}: ${value};`)
		.join("\n");
	return `${selector} {\n${lines}\n}`;
}

/** The CSS font-family value for a heading choice (UI preview labels). */
export function fontPreviewFamily(name: FontHeadingName): string {
	return getFont(name)?.family ?? FALLBACK_SANS;
}

const CUSTOM_CONTRAST_FILLS = ["primary", "secondary", "accent", "sidebar-primary"] as const;

/**
 * Composes `:root` / `.dark` vars for a tweakcn custom theme, honoring the
 * user's menuAccent ("bold" mirrors primary onto accent) and running the same
 * WCAG 4.5:1 contrast guardrails and `--primary-ink` / `--primary-hover`
 * derivation as the built-in composer.
 */
export function buildCustomThemeVars(
	theme: CustomTheme,
	config: AppearanceConfig,
): { light: Record<string, string>; dark: Record<string, string> } {
	const light: Record<string, string> = { ...theme.light };
	const dark: Record<string, string> = { ...theme.dark };

	if (theme.radius) {
		light.radius = theme.radius;
	}

	if (config.menuAccent === "bold") {
		if (light.primary) light.accent = light.primary;
		if (light["primary-foreground"]) light["accent-foreground"] = light["primary-foreground"];
		if (dark.primary) dark.accent = dark.primary;
		if (dark["primary-foreground"]) dark["accent-foreground"] = dark["primary-foreground"];
	}

	for (const scheme of [light, dark]) {
		for (const fill of CUSTOM_CONTRAST_FILLS) {
			const fgKey = `${fill}-foreground`;
			if (scheme[fill] && scheme[fgKey]) {
				scheme[fgKey] = inkFor(scheme[fgKey], scheme[fill]);
			}
		}
		if (scheme.primary && scheme.background) {
			scheme["primary-ink"] = inkFor(scheme.primary, scheme.background);
		}
		if (scheme.primary && scheme["primary-foreground"]) {
			scheme["primary-hover"] = hoverShift(scheme.primary, scheme["primary-foreground"]);
		}
	}

	return { light, dark };
}

/** Matches the primary family in a CSS `--font-sans` stack to a bundled font id. */
function matchBundledFont(fontSans: string | undefined): AppearanceConfig["font"] | null {
	if (!fontSans) return null;
	const first = fontSans.split(",")[0]?.trim().replace(/^['"]+|['"]+$/g, "");
	if (!first) return null;
	const slug = first
		.toLowerCase()
		.replace(/\s+variable$/i, "")
		.replace(/[^a-z0-9]+/g, "-")
		.replace(/^-|-$/g, "");
	if (slug === "inter" || slug in FONT_LOADERS) {
		return slug as AppearanceConfig["font"];
	}
	return null;
}
