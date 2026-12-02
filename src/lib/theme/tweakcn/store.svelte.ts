/**
 * Reactive store for user-imported tweakcn custom themes.
 *
 * Persisted to `localStorage["mygitui.tweakcn.themes"]` using the app's
 * versioned envelope (`loadVersioned` / `writeEnvelope` from `$lib/state/persist`).
 * Parse-and-drop on corrupt payloads; never throws.
 */
import { loadVersioned, writeEnvelope, type StorageLike } from "$lib/state/persist";
import {
	TWEAKCN_THEMES_STORAGE_KEY,
	isSafeCssValue,
	sanitizeFontSans,
	sanitizeRadius,
	type CustomTheme,
	type PersistedTweakcnThemes,
} from "./types.js";

const DEFAULT_DATA: PersistedTweakcnThemes = {
	themes: [],
	activeId: null,
};

function parseColorRecord(raw: unknown): Record<string, string> | null {
	if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return null;
	const out: Record<string, string> = {};
	for (const [k, v] of Object.entries(raw)) {
		if (typeof v === "string" && isSafeCssValue(v)) {
			out[k] = v.trim();
		}
	}
	return Object.keys(out).length > 0 ? out : null;
}

function parseCustomTheme(raw: unknown): CustomTheme | null {
	if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return null;
	const obj = raw as Record<string, unknown>;
	if (typeof obj.id !== "string" || !obj.id.trim()) return null;
	if (typeof obj.name !== "string" || !obj.name.trim()) return null;
	const source =
		obj.source === "url" || obj.source === "css" || obj.source === "preset"
			? obj.source
			: "css";
	const light = parseColorRecord(obj.light);
	const dark = parseColorRecord(obj.dark);
	if (!light || !dark) return null;

	const radius = typeof obj.radius === "string" ? sanitizeRadius(obj.radius) : undefined;
	const fontSans = typeof obj.fontSans === "string" ? sanitizeFontSans(obj.fontSans) : undefined;
	const sourceUrl = typeof obj.sourceUrl === "string" && obj.sourceUrl.trim() ? obj.sourceUrl.trim() : undefined;
	const createdAt = typeof obj.createdAt === "number" && Number.isFinite(obj.createdAt) ? obj.createdAt : Date.now();

	return {
		id: obj.id.trim(),
		name: obj.name.trim(),
		source,
		...(sourceUrl ? { sourceUrl } : {}),
		light,
		dark,
		...(radius ? { radius } : {}),
		...(fontSans ? { fontSans } : {}),
		createdAt,
	};
}

export function parsePersistedTweakcnThemes(raw: unknown): PersistedTweakcnThemes | null {
	if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return null;
	const obj = raw as Record<string, unknown>;
	if (!Array.isArray(obj.themes)) return null;

	const themes: CustomTheme[] = [];
	const seen = new Set<string>();
	for (const entry of obj.themes) {
		const parsed = parseCustomTheme(entry);
		if (parsed && !seen.has(parsed.id)) {
			seen.add(parsed.id);
			themes.push(parsed);
		}
	}

	const activeId =
		typeof obj.activeId === "string" && seen.has(obj.activeId) ? obj.activeId : null;

	return { themes, activeId };
}

export class TweakcnThemesStore {
	#themes = $state<CustomTheme[]>([]);
	#activeId = $state<string | null>(null);
	#storage: StorageLike | null | undefined;
	#loaded = false;

	constructor(storage?: StorageLike | null) {
		this.#storage = storage;
	}

	#resolveStorage(): StorageLike | null {
		if (this.#storage !== undefined) return this.#storage;
		try {
			return typeof localStorage === "undefined" ? null : localStorage;
		} catch {
			return null;
		}
	}

	#ensureLoaded(): void {
		if (this.#loaded) return;
		this.#loaded = true;
		const storage = this.#resolveStorage();
		if (!storage) return;
		const loaded =
			loadVersioned<PersistedTweakcnThemes>({
				storage,
				key: TWEAKCN_THEMES_STORAGE_KEY,
				parse: parsePersistedTweakcnThemes,
			}) ?? DEFAULT_DATA;
		this.#themes = loaded.themes;
		this.#activeId = loaded.activeId;
	}

	#save(): void {
		const storage = this.#resolveStorage();
		if (!storage) return;
		writeEnvelope(storage, TWEAKCN_THEMES_STORAGE_KEY, {
			themes: this.#themes,
			activeId: this.#activeId,
		});
	}

	init(): void {
		this.#loaded = false;
		this.#ensureLoaded();
	}

	get themes(): readonly CustomTheme[] {
		this.#ensureLoaded();
		return this.#themes;
	}

	get activeId(): string | null {
		this.#ensureLoaded();
		return this.#activeId;
	}

	get activeTheme(): CustomTheme | null {
		this.#ensureLoaded();
		if (!this.#activeId) return null;
		return this.#themes.find((t) => t.id === this.#activeId) ?? null;
	}

	getById(id: string): CustomTheme | null {
		this.#ensureLoaded();
		return this.#themes.find((t) => t.id === id) ?? null;
	}

	/** Adds or replaces a theme by id, returning the stored theme. */
	upsert(theme: CustomTheme): CustomTheme {
		this.#ensureLoaded();
		const idx = this.#themes.findIndex((t) => t.id === theme.id);
		if (idx >= 0) {
			this.#themes = [
				...this.#themes.slice(0, idx),
				theme,
				...this.#themes.slice(idx + 1),
			];
		} else {
			this.#themes = [theme, ...this.#themes];
		}
		this.#save();
		return theme;
	}

	setActive(id: string | null): void {
		this.#ensureLoaded();
		if (id !== null && !this.#themes.some((t) => t.id === id)) return;
		if (this.#activeId === id) return;
		this.#activeId = id;
		this.#save();
	}

	remove(id: string): boolean {
		this.#ensureLoaded();
		const next = this.#themes.filter((t) => t.id !== id);
		if (next.length === this.#themes.length) return false;
		this.#themes = next;
		if (this.#activeId === id) {
			this.#activeId = null;
		}
		this.#save();
		return true;
	}
}

export const tweakcnThemes = new TweakcnThemesStore();
