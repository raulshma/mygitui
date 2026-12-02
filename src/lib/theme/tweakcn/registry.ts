/**
 * tweakcn URL & registry importer.
 *
 * Accepts any of the formats a user can copy from tweakcn.com:
 *   - Share URL:    https://tweakcn.com/themes/<id>
 *   - Editor URL:   https://tweakcn.com/editor/theme?theme=<slug>
 *   - Editor saved: https://tweakcn.com/editor/theme/<id>
 *   - Registry URL: https://tweakcn.com/r/themes/<id>.json (or without .json)
 *   - CLI command:  npx shadcn@latest add https://tweakcn.com/r/themes/<id>.json
 *
 * Resolves to the public CORS-enabled shadcn registry item endpoint
 * `https://tweakcn.com/r/themes/<id>.json`, validates and normalizes all
 * tokens, and returns a `CustomTheme`.
 */
import { normalizeColorToOklch } from "./color.js";
import {
	TWEAKCN_COLOR_TOKEN_SET,
	sanitizeFontSans,
	sanitizeRadius,
	type CustomTheme,
} from "./types.js";

const FETCH_TIMEOUT_MS = 10_000;
const MAX_RESPONSE_BYTES = 256 * 1024;
const THEME_ID_RE = /^[a-zA-Z0-9_-]{1,80}$/;

export interface ResolvedTweakcnTarget {
	id: string;
	registryUrl: string;
	sourceUrl: string;
}

/**
 * Extracts a tweakcn theme id and registry JSON URL from a URL or CLI command.
 * Returns `null` when the input does not match a recognized tweakcn target.
 */
export function resolveTweakcnUrl(input: string): ResolvedTweakcnTarget | null {
	const trimmed = input.trim();
	if (!trimmed) return null;

	// Extract the URL from a CLI command like `npx shadcn@latest add <url>`
	const urlMatch = trimmed.match(/https?:\/\/[^\s"'`]+/i);
	const candidate = urlMatch ? urlMatch[0] : trimmed;

	let parsed: URL;
	try {
		parsed = new URL(candidate);
	} catch {
		return null;
	}

	if (parsed.protocol !== "https:" && parsed.protocol !== "http:") {
		return null;
	}
	const host = parsed.hostname.toLowerCase();
	if (host !== "tweakcn.com" && host !== "www.tweakcn.com") {
		return null;
	}

	const path = parsed.pathname.replace(/\/+$/, "");
	let id: string | null = null;

	// /r/themes/<id>.json or /r/themes/<id>
	const registryMatch = /^\/r\/themes\/([^/]+?)(?:\.json)?$/i.exec(path);
	if (registryMatch) {
		id = registryMatch[1];
	}

	// /themes/<id>
	if (!id) {
		const shareMatch = /^\/themes\/([^/]+)$/i.exec(path);
		if (shareMatch) id = shareMatch[1];
	}

	// /editor/theme/<id>
	if (!id) {
		const editorPathMatch = /^\/editor\/theme\/([^/]+)$/i.exec(path);
		if (editorPathMatch) id = editorPathMatch[1];
	}

	// /editor/theme?theme=<slug>
	if (!id && path === "/editor/theme") {
		id = parsed.searchParams.get("theme");
	}

	if (!id || !THEME_ID_RE.test(id)) return null;

	return {
		id,
		registryUrl: `https://tweakcn.com/r/themes/${encodeURIComponent(id)}.json`,
		sourceUrl: candidate,
	};
}

interface RegistryItemPayload {
	name?: unknown;
	title?: unknown;
	cssVars?: {
		theme?: Record<string, unknown>;
		light?: Record<string, unknown>;
		dark?: Record<string, unknown>;
	};
}

function normalizeRegistryScheme(raw: Record<string, unknown> | undefined): Record<string, string> {
	const out: Record<string, string> = {};
	if (!raw || typeof raw !== "object") return out;
	for (const [key, value] of Object.entries(raw)) {
		if (!TWEAKCN_COLOR_TOKEN_SET.has(key) || typeof value !== "string") continue;
		const normalized = normalizeColorToOklch(value);
		if (normalized) {
			out[key] = normalized;
		}
	}
	return out;
}

function formatThemeTitle(id: string, title?: unknown, name?: unknown): string {
	if (typeof title === "string" && title.trim()) return title.trim();
	if (typeof name === "string" && name.trim()) {
		return name
			.trim()
			.split(/[-_]+/)
			.map((w) => (w ? w[0].toUpperCase() + w.slice(1) : ""))
			.join(" ");
	}
	return id
		.split(/[-_]+/)
		.map((w) => (w ? w[0].toUpperCase() + w.slice(1) : ""))
		.join(" ");
}

/**
 * Fetches and parses a tweakcn theme from a URL or CLI command.
 * Throws a user-friendly Error on invalid URL, network failure, or bad payload.
 */
export async function fetchTweakcnTheme(
	input: string,
	fetchImpl: typeof fetch = fetch,
): Promise<CustomTheme> {
	const target = resolveTweakcnUrl(input);
	if (!target) {
		throw new Error("Enter a valid tweakcn.com theme URL or shadcn add command");
	}

	const controller = new AbortController();
	const timer = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);

	let response: Response;
	try {
		response = await fetchImpl(target.registryUrl, {
			headers: { Accept: "application/json" },
			signal: controller.signal,
		});
	} catch (err) {
		if (err instanceof Error && err.name === "AbortError") {
			throw new Error("Timed out fetching theme from tweakcn.com");
		}
		throw new Error("Could not reach tweakcn.com");
	} finally {
		clearTimeout(timer);
	}

	if (!response.ok) {
		throw new Error(
			response.status === 404
				? "Theme not found on tweakcn.com"
				: `tweakcn.com returned HTTP ${response.status}`,
		);
	}

	const text = await response.text();
	if (text.length > MAX_RESPONSE_BYTES) {
		throw new Error("Theme payload is unexpectedly large");
	}

	let payload: RegistryItemPayload;
	try {
		payload = JSON.parse(text) as RegistryItemPayload;
	} catch {
		throw new Error("tweakcn.com returned invalid JSON");
	}

	const light = normalizeRegistryScheme(payload.cssVars?.light);
	const dark = normalizeRegistryScheme(payload.cssVars?.dark);
	if (Object.keys(light).length === 0 && Object.keys(dark).length === 0) {
		throw new Error("No valid theme color tokens found in response");
	}

	const themeVars = payload.cssVars?.theme;
	const rawRadius =
		(typeof themeVars?.radius === "string" ? themeVars.radius : undefined) ??
		(typeof payload.cssVars?.light?.radius === "string"
			? payload.cssVars.light.radius
			: undefined);
	const rawFontSans =
		(typeof themeVars?.["font-sans"] === "string" ? themeVars["font-sans"] : undefined) ??
		(typeof payload.cssVars?.light?.["font-sans"] === "string"
			? payload.cssVars.light["font-sans"]
			: undefined);

	const radius = sanitizeRadius(rawRadius);
	const fontSans = sanitizeFontSans(rawFontSans);

	return {
		id: `tweakcn:${target.id}`,
		name: formatThemeTitle(target.id, payload.title, payload.name),
		source: "url",
		sourceUrl: target.sourceUrl,
		light: Object.keys(light).length > 0 ? light : { ...dark },
		dark: Object.keys(dark).length > 0 ? dark : { ...light },
		...(radius ? { radius } : {}),
		...(fontSans ? { fontSans } : {}),
		createdAt: Date.now(),
	};
}
