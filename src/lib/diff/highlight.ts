/**
 * Syntax highlighting for the diff viewer (M11) — async Shiki, render-safe.
 *
 * Model: the virtualized DiffRow render path must never await. So:
 *  - `cachedTokens(text, path)` returns token spans SYNCHRONOUSLY when the
 *    (lang, line-text) pair is already in the memo cache — rows that were
 *    highlighted once render instantly on re-scroll;
 *  - `requestTokens(path, texts)` kicks a background parse (idle-ish: one
 *    batch per animation frame window) and bumps `version` when tokens land,
 *    which subscribers (DiffViewer) use to re-render the visible window;
 *  - unknown languages / oversize lines never enter the cache (plain text).
 *
 * The highlighter is lazily created on first use with the `github-light` +
 * `github-dark` themes; languages load on demand and are memoized. Failures
 * (no WASM, unsupported grammar) degrade to plain text permanently — never
 * throw into the render path.
 *
 * Color scheme: `setScheme("light" | "dark")` selects the theme (a no-op
 * when unchanged); tokens are re-requested by the owner on scheme change
 * (cache is theme-keyed only via a full reset — diffs re-request what is
 * visible).
 */

import type { HighlighterCore, LanguageRegistration } from "shiki/core";
import { registerRepoEvictor } from "$lib/state/repoEvictors";

let version = 0;

/** Bumped whenever new tokens land (subscribers re-render). */
export function syntaxVersion(): number {
  return version;
}

export function setScheme(scheme: "light" | "dark"): void {
  if (scheme === currentScheme) return; // safe to call on every mount
  currentScheme = scheme;
  schemeGeneration++;
  cache.clear();
  version++;
  // In-flight parses belong to the old theme; they drop out at their next
  // yield. Their keys are theme-scoped, so clearing cannot collide with a
  // fresh request under the new scheme.
  inFlight.clear();
}

let currentScheme: "light" | "dark" = "dark";
/** Bumped on scheme change so parses started under the old theme stop. */
let schemeGeneration = 0;

export type TokenSpan = { text: string; color: string | null };

/**
 * Explicit dynamic loaders for the 25 supported languages. Keeping this map
 * closed lets Vite bundle only these grammars instead of shiki's full ~300
 * grammar registry.
 */
const LANG_LOADERS = {
  typescript: () => import("shiki/langs/typescript.mjs"),
  tsx: () => import("shiki/langs/tsx.mjs"),
  javascript: () => import("shiki/langs/javascript.mjs"),
  jsx: () => import("shiki/langs/jsx.mjs"),
  rust: () => import("shiki/langs/rust.mjs"),
  python: () => import("shiki/langs/python.mjs"),
  go: () => import("shiki/langs/go.mjs"),
  java: () => import("shiki/langs/java.mjs"),
  kotlin: () => import("shiki/langs/kotlin.mjs"),
  c: () => import("shiki/langs/c.mjs"),
  cpp: () => import("shiki/langs/cpp.mjs"),
  csharp: () => import("shiki/langs/csharp.mjs"),
  ruby: () => import("shiki/langs/ruby.mjs"),
  php: () => import("shiki/langs/php.mjs"),
  swift: () => import("shiki/langs/swift.mjs"),
  markdown: () => import("shiki/langs/markdown.mjs"),
  json: () => import("shiki/langs/json.mjs"),
  yaml: () => import("shiki/langs/yaml.mjs"),
  toml: () => import("shiki/langs/toml.mjs"),
  html: () => import("shiki/langs/html.mjs"),
  css: () => import("shiki/langs/css.mjs"),
  scss: () => import("shiki/langs/scss.mjs"),
  shellscript: () => import("shiki/langs/shellscript.mjs"),
  sql: () => import("shiki/langs/sql.mjs"),
  xml: () => import("shiki/langs/xml.mjs"),
} satisfies Record<string, () => Promise<{ default: LanguageRegistration[] }>>;

type SupportedLang = keyof typeof LANG_LOADERS;

/** Extension → Shiki language id (small, high-signal map). */
const LANG_BY_EXT: Record<string, SupportedLang> = {
  ts: "typescript",
  tsx: "tsx",
  js: "javascript",
  jsx: "jsx",
  mjs: "javascript",
  cjs: "javascript",
  rs: "rust",
  py: "python",
  go: "go",
  java: "java",
  kt: "kotlin",
  c: "c",
  h: "c",
  cpp: "cpp",
  cc: "cpp",
  hpp: "cpp",
  cs: "csharp",
  rb: "ruby",
  php: "php",
  swift: "swift",
  md: "markdown",
  json: "json",
  yml: "yaml",
  yaml: "yaml",
  toml: "toml",
  html: "html",
  css: "css",
  scss: "scss",
  sh: "shellscript",
  bash: "shellscript",
  sql: "sql",
  xml: "xml",
};

/** Lines longer than this are not highlighted (grammar cost guard). */
const MAX_LINE_CHARS = 800;
/** Distinct cache entries cap (LRU-ish by insertion; oldest dropped). */
const CACHE_CAP = 5_000;
/** Bounded memo cap for path → language lookups (rows share paths heavily). */
const LANG_CACHE_CAP = 2_048;
/** Parse this many lines between yields to keep the main thread responsive. */
const YIELD_EVERY = 200;
/** Coalesce token-landed notifications (avoids a full owner re-scan per file). */
const NOTIFY_DELAY_MS = 50;

/** Removes the oldest `count` entries in insertion order without array allocs. */
export function evictOldest<K>(map: Map<K, unknown>, count: number): void {
  let remaining = count;
  for (const key of map.keys()) {
    if (remaining <= 0) break;
    map.delete(key);
    remaining--;
  }
}

const langCache = new Map<string, SupportedLang | null>();

export function languageFor(path: string): SupportedLang | null {
  const cached = langCache.get(path);
  if (cached !== undefined) return cached;

  const slash = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  const baseStart = slash + 1;
  const dot = path.lastIndexOf(".");
  let lang: SupportedLang | null = null;
  if (dot > baseStart) {
    const ext = path.slice(dot + 1).toLowerCase();
    lang = Object.hasOwn(LANG_BY_EXT, ext) ? LANG_BY_EXT[ext]! : null;
  }

  if (langCache.size >= LANG_CACHE_CAP) {
    evictOldest(langCache, Math.floor(LANG_CACHE_CAP / 10));
  }
  langCache.set(path, lang);
  return lang;
}

// -- highlighter lifecycle ----------------------------------------------------

let highlighterPromise: Promise<HighlighterCore | null> | null = null;
const loadedLangs = new Set<SupportedLang>();
const loadingLangs = new Map<SupportedLang, Promise<boolean>>();
/** Languages whose grammar failed to load (permanent plain-text degrade). */
const failedLangs = new Set<SupportedLang>();

async function getHighlighter(lang: SupportedLang): Promise<HighlighterCore | null> {
  if (failedLangs.has(lang)) return null;
  highlighterPromise ??= (async () => {
    try {
      const [{ createHighlighterCore }, { createJavaScriptRegexEngine }] = await Promise.all([
        import("shiki/core"),
        import("shiki/engine/javascript"),
      ]);
      return await createHighlighterCore({
        themes: [
          import("shiki/themes/github-light.mjs"),
          import("shiki/themes/github-dark.mjs"),
        ],
        langs: [],
        // JS RegExp engine avoids loading the ~608 KB Oniguruma WASM binary
        // and its non-shrinkable WASM linear memory (~15–30 MB), while letting
        // V8 GC reclaim compiled regexes if the highlighter is disposed.
        engine: createJavaScriptRegexEngine({ forgiving: true }),
      });
    } catch {
      return null; // permanent plain-text degrade
    }
  })();
  const highlighter = await highlighterPromise;
  if (highlighter === null) return null;
  if (!loadedLangs.has(lang)) {
    let pending = loadingLangs.get(lang);
    if (!pending) {
      pending = (async () => {
        try {
          await highlighter.loadLanguage(LANG_LOADERS[lang]());
          loadedLangs.add(lang);
          return true;
        } catch {
          failedLangs.add(lang); // this language never highlights; don't retry
          return false;
        } finally {
          loadingLangs.delete(lang);
        }
      })();
      loadingLangs.set(lang, pending);
    }
    if (!(await pending)) return null;
  }
  return highlighter;
}

// -- memo cache ---------------------------------------------------------------

/** Key: `${scheme}\u0000${lang}\u0000${text}`. */
const cache = new Map<string, TokenSpan[]>();

/** Keys with a parse currently queued/running (no duplicate Shiki work). */
const inFlight = new Set<string>();

function cacheKey(lang: string, text: string, scheme = currentScheme): string {
  return `${scheme}\u0000${lang}\u0000${text}`;
}

/** Synchronous render-path lookup: tokens only when already parsed. */
export function cachedTokens(text: string, path: string): TokenSpan[] | null {
  const lang = languageFor(path);
  if (lang === null || text.length > MAX_LINE_CHARS) return null;
  return cache.get(cacheKey(lang, text)) ?? null;
}

/** Schedules a background parse for the visible lines (best effort). */
export function requestTokens(path: string, texts: string[]): void {
  const lang = languageFor(path);
  if (lang === null) return;
  const scheme = currentScheme;
  const generation = schemeGeneration;
  const pending: Array<{ text: string; key: string }> = [];
  for (const text of texts) {
    if (text.length === 0 || text.length > MAX_LINE_CHARS) continue;
    const key = cacheKey(lang, text, scheme);
    if (cache.has(key) || inFlight.has(key)) continue;
    inFlight.add(key);
    pending.push({ text, key });
  }
  if (pending.length === 0) return;
  void (async () => {
    try {
      const highlighter = await getHighlighter(lang);
      if (highlighter === null || generation !== schemeGeneration) return;
      const theme = scheme === "dark" ? "github-dark" : "github-light";
      let landed = false;
      for (let i = 0; i < pending.length; i++) {
        if (generation !== schemeGeneration) return; // theme changed mid-parse
        const { text, key } = pending[i];
        if (cache.has(key)) continue;
        try {
          // codeToTokens over one line: newline-free input yields one token line.
          const result = highlighter.codeToTokens(text, {
            lang,
            theme,
          });
          const line = result.tokens[0] ?? [];
          const spans: TokenSpan[] = line.map((token) => ({
            text: token.content,
            color: token.color ?? null,
          }));
          if (cache.size >= CACHE_CAP) {
            // Drop the oldest ~10% (insertion order) without allocating a full key array.
            evictOldest(cache, Math.floor(CACHE_CAP / 10));
          }
          cache.set(key, spans);
          landed = true;
        } catch {
          cache.set(key, [{ text, color: null }]); // never retry failures
        }
        if ((i + 1) % YIELD_EVERY === 0) {
          // Shiki parses synchronously per line; hand the frame back so a
          // large diff never freezes scrolling/input while it catches up.
          await new Promise<void>((resolve) => setTimeout(resolve, 0));
        }
      }
      if (landed) notifyTokensLanded();
    } finally {
      for (const item of pending) inFlight.delete(item.key);
    }
  })();
}

let notifyTimer: ReturnType<typeof setTimeout> | null = null;

/** One coalesced repaint per batch of finished parses. */
function notifyTokensLanded(): void {
  if (notifyTimer !== null) return;
  notifyTimer = setTimeout(() => {
    notifyTimer = null;
    version++;
    for (const listener of listeners) listener();
  }, NOTIFY_DELAY_MS);
}

type Listener = () => void;
const listeners = new Set<Listener>();

/** Subscribes to "new tokens landed" (returns the unlisten). */
export function onTokensLanded(listener: Listener): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Trims token/path caches when a repository tab closes so old diffs do not linger. */
export function trimHighlightCaches(): void {
  if (cache.size > 1_000) {
    evictOldest(cache, cache.size - 1_000);
  }
  if (langCache.size > 512) {
    evictOldest(langCache, langCache.size - 512);
  }
}

registerRepoEvictor(() => trimHighlightCaches());
