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
 * Language detection (task 2.15): extension first, then well-known
 * filenames (`Dockerfile*`, `Makefile`/`GNUmakefile`, `CMakeLists.txt`,
 * `.editorconfig`), then — for paths with no detected language — a
 * file-level shebang hint (`#!/usr/bin/env python3`): the viewer resolves
 * it once per file from the file's first line (`fileShebangLanguage`) and
 * passes it to `cachedTokens`/`requestTokens`, so every line of an
 * extensionless script highlights, not just the `#!` line (which the
 * per-line fallback still covers for hint-less callers). Shiki has no
 * ignore-file grammar, so `.gitignore`/`.gitattributes` stay plain.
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
 * Explicit lazy loaders for the supported languages, one dynamic
 * `import("shiki/langs/…")` per grammar: Vite emits a chunk per language,
 * fetched only on first use, so adding a language here costs nothing until
 * a shown diff needs it. Keeping this map closed lets Vite bundle only
 * these grammars instead of shiki's full ~300 grammar registry.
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
  svelte: () => import("shiki/langs/svelte.mjs"),
  vue: () => import("shiki/langs/vue.mjs"),
  astro: () => import("shiki/langs/astro.mjs"),
  mdx: () => import("shiki/langs/mdx.mjs"),
  docker: () => import("shiki/langs/docker.mjs"),
  make: () => import("shiki/langs/make.mjs"),
  cmake: () => import("shiki/langs/cmake.mjs"),
  ini: () => import("shiki/langs/ini.mjs"),
  perl: () => import("shiki/langs/perl.mjs"),
} satisfies Record<string, () => Promise<{ default: LanguageRegistration[] }>>;

export type SupportedLang = keyof typeof LANG_LOADERS;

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
  svelte: "svelte",
  vue: "vue",
  astro: "astro",
  mdx: "mdx",
  mk: "make",
  cmake: "cmake",
  ini: "ini",
  dockerfile: "docker",
  pl: "perl",
  pm: "perl",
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

/**
 * Well-known basenames with no (or a misleading) extension. Case-insensitive;
 * `Dockerfile.dev` / `Makefile.am` style suffixes count too. `.gitignore`
 * and `.gitattributes` deliberately return null: Shiki ships no
 * ignore-pattern grammar, so they degrade to plain text like before.
 * (`docker-compose*.yml` needs no entry — the `yml` extension maps to
 * yaml above.)
 */
function languageForBasename(base: string): SupportedLang | null {
  const lower = base.toLowerCase();
  if (
    lower === "dockerfile" ||
    lower === "containerfile" ||
    lower.startsWith("dockerfile.") ||
    lower.startsWith("containerfile.") ||
    lower.endsWith(".dockerfile")
  ) {
    return "docker";
  }
  if (
    lower === "makefile" ||
    lower === "gnumakefile" ||
    lower === "bsdmakefile" ||
    lower.startsWith("makefile.") ||
    lower.startsWith("gnumakefile.")
  ) {
    return "make";
  }
  if (lower === "cmakelists.txt") return "cmake";
  if (lower === ".editorconfig") return "ini";
  return null;
}

export function languageFor(path: string): SupportedLang | null {
  const cached = langCache.get(path);
  if (cached !== undefined) return cached;

  const slash = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  const baseStart = slash + 1;
  let lang: SupportedLang | null = languageForBasename(path.slice(baseStart));
  if (lang === null) {
    const dot = path.lastIndexOf(".");
    if (dot > baseStart) {
      const ext = path.slice(dot + 1).toLowerCase();
      lang = Object.hasOwn(LANG_BY_EXT, ext) ? LANG_BY_EXT[ext]! : null;
    }
  }

  if (langCache.size >= LANG_CACHE_CAP) {
    evictOldest(langCache, Math.floor(LANG_CACHE_CAP / 10));
  }
  langCache.set(path, lang);
  return lang;
}

/** Basename of a path/command token across POSIX and Windows separators. */
function baseNameOf(token: string): string {
  const slash = Math.max(token.lastIndexOf("/"), token.lastIndexOf("\\"));
  return slash >= 0 ? token.slice(slash + 1) : token;
}

/** Maps an interpreter executable name (`python3.11`, `node`, `zsh`) to a language. */
function languageForInterpreter(raw: string): SupportedLang | null {
  // Strip a Windows `.exe` suffix, then trailing version numbers/dots
  // (`python3.11` → `python`, `perl5` → `perl`, `php8` → `php`).
  const name = raw
    .toLowerCase()
    .replace(/\.exe$/, "")
    .replace(/\d+(\.\d+)*$/, "");
  switch (name) {
    case "node":
    case "nodejs":
      return "javascript";
    case "deno":
    case "bun":
    case "ts-node":
      return "typescript";
    case "sh":
    case "bash":
    case "zsh":
    case "ksh":
    case "mksh":
    case "dash":
    case "ash":
    case "fish":
      return "shellscript";
    case "python":
    case "pythonw":
    case "pypy":
      return "python";
    case "ruby":
    case "jruby":
      return "ruby";
    case "perl":
      return "perl";
    case "php":
      return "php";
    default:
      return null;
  }
}

/**
 * Language implied by a `#!` shebang line, or null. Handles direct paths
 * (`#!/usr/bin/python3 -u`) and `env` indirection
 * (`#!/usr/bin/env -S python3 -u`, `#!/usr/bin/env FOO=1 ruby`).
 *
 * This sees one line of text, not the file — callers that have the file
 * should resolve the hint once via {@link fileShebangLanguage} and pass
 * it to `cachedTokens`/`requestTokens` so the WHOLE script highlights;
 * applied bare, only the `#!` line itself resolves.
 */
export function shebangLanguage(line: string): SupportedLang | null {
  if (!line.startsWith("#!")) return null;
  const parts = line.slice(2).trim().split(/\s+/).filter((p) => p.length > 0);
  if (parts.length === 0) return null;
  let interpreter = baseNameOf(parts[0]!);
  if (interpreter.toLowerCase().replace(/\.exe$/, "") === "env") {
    // `env [options] [VAR=value…] command…` — also `-S cmd args…` (the split
    // string arrives pre-split here) and `-u NAME` (skips its value too).
    interpreter = "";
    for (let i = 1; i < parts.length; i++) {
      const arg = parts[i]!;
      if (arg === "-u" || arg === "--unset") {
        i++; // skip the variable name env would unset
        continue;
      }
      if (arg.startsWith("-")) continue;
      if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(arg)) continue;
      interpreter = baseNameOf(arg);
      break;
    }
    if (interpreter === "") return null;
  }
  return languageForInterpreter(interpreter);
}

/** One diff line's worth of the fields the shebang scan needs. */
export interface ShebangScanLine {
  text: string;
  new_no?: number | null;
  old_no?: number | null;
}

/**
 * The language implied by a file's shebang (its first line), looked up
 * across the file's hunks: prefer the line the NEW file numbers 1 (present
 * unless the first line was purely deleted), else the OLD file's line 1.
 * Returns null when the first line carries no known interpreter — the
 * common case for non-scripts, so callers can pass the result blindly as
 * the `langHint` to `cachedTokens`/`requestTokens`.
 */
export function fileShebangLanguage(
  hunks: readonly { lines: readonly ShebangScanLine[] }[],
): SupportedLang | null {
  let firstOld: string | undefined;
  for (const hunk of hunks) {
    for (const line of hunk.lines) {
      if (line.new_no === 1) return shebangLanguage(line.text);
      if (firstOld === undefined && line.old_no === 1) firstOld = line.text;
    }
  }
  return firstOld === undefined ? null : shebangLanguage(firstOld);
}

/**
 * Path language wins; then the caller's file-level shebang hint; then the
 * per-line shebang fallback for undetected paths.
 */
function languageForLine(
  text: string,
  path: string,
  langHint?: SupportedLang | null,
): SupportedLang | null {
  return languageFor(path) ?? langHint ?? shebangLanguage(text);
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

/**
 * Synchronous render-path lookup: tokens only when already parsed.
 * `langHint` is the file-level shebang language (see
 * {@link fileShebangLanguage}) for paths that detect no language.
 */
export function cachedTokens(
  text: string,
  path: string,
  langHint?: SupportedLang | null,
): TokenSpan[] | null {
  const lang = languageForLine(text, path, langHint);
  if (lang === null || text.length > MAX_LINE_CHARS) return null;
  return cache.get(cacheKey(lang, text)) ?? null;
}

/** Schedules a background parse for the visible lines (best effort). */
export function requestTokens(
  path: string,
  texts: string[],
  langHint?: SupportedLang | null,
): void {
  const scheme = currentScheme;
  const generation = schemeGeneration;
  // Group by language: a detected path language (or the file-level
  // shebang hint) covers every line; without either, only `#!` lines
  // resolve (to the interpreter's language) — normally one group, two
  // only in exotic mixes.
  const byLang = new Map<SupportedLang, Array<{ text: string; key: string }>>();
  const allPending: Array<{ text: string; key: string }> = [];
  for (const text of texts) {
    if (text.length === 0 || text.length > MAX_LINE_CHARS) continue;
    const lang = languageForLine(text, path, langHint);
    if (lang === null) continue;
    const key = cacheKey(lang, text, scheme);
    if (cache.has(key) || inFlight.has(key)) continue;
    inFlight.add(key);
    const item = { text, key };
    allPending.push(item);
    const group = byLang.get(lang);
    if (group) group.push(item);
    else byLang.set(lang, [item]);
  }
  if (allPending.length === 0) return;
  void (async () => {
    try {
      let landed = false;
      for (const [lang, pending] of byLang) {
        if (generation !== schemeGeneration) return; // theme changed mid-parse
        const highlighter = await getHighlighter(lang);
        if (highlighter === null || generation !== schemeGeneration) continue;
        const theme = scheme === "dark" ? "github-dark" : "github-light";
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
      }
      if (landed) notifyTokensLanded();
    } finally {
      for (const item of allPending) inFlight.delete(item.key);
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
