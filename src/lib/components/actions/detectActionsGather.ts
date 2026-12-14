/**
 * Project-evidence gatherer for the AI detect-actions feature.
 *
 * The static detector (`project_detect`) is deliberately shallow — a
 * handful of manifest shapes. This gatherer builds the wider evidence an
 * AI proposal needs without ever walking the tree: the static result
 * itself (so the model complements rather than duplicates it), the root
 * listing, the well-known manifests, `scripts/` heads, and the `run:`
 * lines of CI workflows. Every read is size-capped, the file count is
 * bounded, reads run through a small concurrency pool, and the assembled
 * context is capped at the prompt builder's budget (priority-ordered:
 * static summary and manifests survive truncation, README goes first).
 *
 * IO failures degrade per section (a missing/unreadable file is skipped),
 * never failing the whole gather — the AI run proceeds on whatever
 * evidence exists, and an empty-evidence context still parses to an
 * empty proposal list in the review dialog.
 */

import {
  DETECT_ACTIONS_CONTEXT_CHARS,
  detectedActionCommandKey,
  type DetectedAction,
} from "$lib/ai/features";
import { listDir, readFile } from "$lib/ipc/client";
import type { DirEntryInfo, ProjectInfo } from "$lib/ipc/types";

/** Root entries named in the context (layout evidence, not file bodies). */
const MAX_ROOT_NAMES = 80;
/** Per-file head caps (chars) — package.json keeps more: `scripts` can sit late. */
const MANIFEST_CHARS = 4_000;
const PACKAGE_JSON_CHARS = 8_000;
const README_CHARS = 3_000;
/** `scripts/` evidence bounds. */
const MAX_SCRIPT_FILES = 6;
const SCRIPT_FILE_CHARS = 1_500;
const SCRIPT_FILE_MAX_BYTES = 64_000;
/** CI workflow evidence bounds. */
const MAX_WORKFLOW_FILES = 4;
const MAX_WORKFLOW_RUN_LINES = 20;

/**
 * Well-known manifest/build files read (when present at the root), in
 * priority order. `README*` is handled separately (head only, lowest
 * priority — it is the section truncation drops first).
 */
const MANIFEST_FILES: readonly string[] = [
  "package.json",
  "Cargo.toml",
  "pyproject.toml",
  "Makefile",
  "GNUmakefile",
  "makefile",
  "Justfile",
  "justfile",
  "Taskfile.yml",
  "composer.json",
  "go.mod",
  "Gemfile",
  "deno.json",
  "requirements.txt",
  "build.gradle.kts",
  "build.gradle",
  "settings.gradle.kts",
  "settings.gradle",
  "app/build.gradle.kts",
  "app/build.gradle",
  "setup.py",
  "Pipfile",
];

/**
 * Per-kind manifest candidates for NESTED static projects (monorepo
 * members): their scripts are already in the static summary with exact
 * commands; the manifest head adds the evidence behind them (e.g. a
 * member's own `e2e` script the detector surfaced only as a label).
 */
const PROJECT_MANIFESTS: Partial<Record<string, readonly string[]>> = {
  node: ["package.json"],
  rust: ["Cargo.toml"],
  python: ["pyproject.toml", "requirements.txt"],
  go: ["go.mod"],
  ruby: ["Gemfile"],
  php: ["composer.json"],
  android: ["build.gradle.kts", "build.gradle", "app/build.gradle.kts", "app/build.gradle"],
};

/** One prioritized evidence block for {@link buildDetectContext}. */
export interface DetectContextSection {
  title: string;
  body: string;
}

/**
 * Renders the static detector's own output as the context's first
 * section: what is already detected (with exact commands) is the model's
 * do-not-duplicate list. Pure.
 */
export function staticDetectionSummary(projects: ProjectInfo[]): string {
  if (projects.length === 0) {
    return "No projects were detected statically (no recognized manifests at the root or its immediate children).";
  }
  const lines: string[] = [];
  for (const project of projects) {
    const at = project.path === "." ? "" : ` (${project.path})`;
    lines.push(`- ${project.kind} project "${project.name}"${at}, detected from ${project.detected_from.join(", ")}:`);
    if (project.scripts.length === 0) {
      lines.push("  - (no statically detected scripts)");
    }
    for (const script of project.scripts) {
      lines.push(
        `  - ${script.label} [${script.kind}${script.watch ? ", watch" : ""}]: ${script.command}`,
      );
    }
  }
  return lines.join("\n");
}

/**
 * Extracts CI `run:` commands from one workflow file's text: inline
 * values plus block scalars (`run: |` followed by more-indented lines,
 * joined with `; `). Capped per file; blank/`#`-comment lines dropped.
 * Pure.
 */
export function extractWorkflowRunCommands(text: string, cap = MAX_WORKFLOW_RUN_LINES): string[] {
  const out: string[] = [];
  const lines = text.split("\n");
  for (let i = 0; i < lines.length && out.length < cap; i += 1) {
    const match = /^(\s*)(?:-\s*)?run:\s*(.*)$/.exec(lines[i]!);
    if (match === null) continue;
    const indent = match[1]!.length;
    const value = match[2]!.trim();
    if (value === "|" || value === ">" || value === "|-" || value === ">-") {
      const block: string[] = [];
      let j = i + 1;
      for (; j < lines.length; j += 1) {
        const line = lines[j]!;
        if (line.trim().length === 0) continue;
        const lineIndent = line.length - line.trimStart().length;
        if (lineIndent <= indent) break;
        block.push(line.trim());
        if (block.length >= 5) break;
      }
      i = j - 1;
      if (block.length > 0) out.push(block.join("; ").slice(0, 300));
      continue;
    }
    if (value.length > 0) out.push(value.slice(0, 300));
  }
  return out;
}

/**
 * Assembles prioritized sections into one context string under the total
 * cap: earlier sections are kept whole; the section that crosses the
 * budget is cut line-aligned with an explicit note and the rest dropped.
 * Pure.
 */
export function buildDetectContext(sections: DetectContextSection[]): string {
  const parts: string[] = [];
  let used = 0;
  for (const section of sections) {
    const block = `## ${section.title}\n${section.body}`;
    const remaining = DETECT_ACTIONS_CONTEXT_CHARS - used;
    if (remaining <= 0) break;
    if (block.length <= remaining) {
      parts.push(block);
      used += block.length + 2;
      continue;
    }
    const cut = block.slice(0, Math.max(0, remaining - 80));
    const lastNewline = cut.lastIndexOf("\n");
    const shown = lastNewline > 0 ? cut.slice(0, lastNewline) : cut;
    parts.push(`${shown}\n[context truncated]`);
    break;
  }
  return parts.join("\n\n");
}

/** Head-caps `text` at `cap` chars with a cut note (per-file evidence). */
function capHead(text: string, cap: number): string {
  if (text.length <= cap) return text;
  const cut = text.slice(0, cap);
  const lastNewline = cut.lastIndexOf("\n");
  const shown = lastNewline > cap / 2 ? cut.slice(0, lastNewline) : cut;
  return `${shown}\n[…truncated]`;
}

/** Decodes file bytes as UTF-8 text; `null` for empty/binary payloads. */
function decodeTextFile(bytes: Uint8Array): string | null {
  if (bytes.length === 0) return null;
  const probe = Math.min(bytes.length, 1024);
  for (let i = 0; i < probe; i += 1) {
    if (bytes[i] === 0) return null; // NUL in the head ⇒ treat as binary, skip
  }
  const text = new TextDecoder("utf-8").decode(bytes);
  return text.trim().length > 0 ? text : null;
}

/**
 * Maps `fn` over `items` with at most `limit` concurrent calls, preserving
 * input order in the result. The gatherer's read bound: evidence files
 * are independent IPC round-trips, but an unbounded fan-out would hammer
 * a remote daemon for no real latency win beyond a small pool.
 */
async function mapPool<T, R>(
  items: readonly T[],
  limit: number,
  fn: (item: T) => Promise<R>,
): Promise<R[]> {
  const out = new Array<R>(items.length);
  let next = 0;
  async function worker(): Promise<void> {
    while (next < items.length) {
      const index = next;
      next += 1;
      out[index] = await fn(items[index]!);
    }
  }
  await Promise.all(
    Array.from({ length: Math.min(limit, items.length) }, () => worker()),
  );
  return out;
}

/** Reads one workdir file as capped text; `null` when unreadable/empty. */
async function readCapped(repoId: string, path: string, cap: number): Promise<string | null> {
  try {
    const text = decodeTextFile(await readFile(repoId, path));
    return text === null ? null : capHead(text, cap);
  } catch {
    return null;
  }
}

/** Lists one directory (names for the root, entries for subdirs); never throws. */
async function listEntries(repoId: string, path: string): Promise<DirEntryInfo[]> {
  try {
    return (await listDir(repoId, path)).entries;
  } catch {
    return [];
  }
}

/** Extensions that mark a `scripts/` entry as documentation/data, not a runner. */
const SCRIPT_SKIP_EXTENSIONS: ReadonlySet<string> = new Set([
  "md",
  "txt",
  "json",
  "lock",
  "png",
  "jpg",
  "svg",
  "yml",
  "yaml",
  "toml",
]);

function looksRunnable(entry: DirEntryInfo): boolean {
  if (entry.kind === "dir") return false;
  if (entry.size !== null && entry.size > SCRIPT_FILE_MAX_BYTES) return false;
  const dot = entry.name.lastIndexOf(".");
  if (dot <= 0) return true; // extensionless (or dotfile) — commonly a script
  return !SCRIPT_SKIP_EXTENSIONS.has(entry.name.slice(dot + 1).toLowerCase());
}

/** Why a proposal duplicates something the panel already runs, if it does. */
export type DetectedDuplicate = "saved" | "detected" | null;

/** One AI proposal with its duplicate classification (review-dialog row seed). */
export interface DetectedActionRow {
  action: DetectedAction;
  duplicate: DetectedDuplicate;
}

/**
 * Flags proposals whose command already exists as a saved custom action
 * (`"saved"`) or as a statically detected script (`"detected"`), by the
 * parser's whitespace-normalized command key. Saved wins when both match.
 * Pure.
 */
export function classifyDetectedActions(
  actions: readonly DetectedAction[],
  savedCommands: readonly string[],
  detectedCommands: readonly string[],
): DetectedActionRow[] {
  const saved = new Set(savedCommands.map(detectedActionCommandKey));
  const detected = new Set(detectedCommands.map(detectedActionCommandKey));
  return actions.map((action) => {
    const key = detectedActionCommandKey(action.command);
    return {
      action,
      duplicate: saved.has(key) ? "saved" : detected.has(key) ? "detected" : null,
    };
  });
}

/**
 * One editable review row at save time: the (possibly user-edited) fields
 * plus its checkbox and per-item scope choice. Structural twin of the
 * actions store's creation input (minus the repo binding, which the
 * dialog adds when it calls `addDefs`).
 */
export interface DetectedSaveRow {
  name: string;
  command: string;
  scope: "global" | "repo";
  selected: boolean;
  /** Proposal kind carried onto the saved def (badge metadata). */
  kind?: DetectedAction["kind"];
  /** Proposal watcher flag carried onto the saved def (badge metadata). */
  watch?: boolean;
}

/** Outcome of {@link planDetectedSaves}: accepted rows + skip tallies. */
export interface DetectedSavePlan {
  accepted: Array<Omit<DetectedSaveRow, "selected">>;
  skippedInvalid: number;
  skippedDuplicate: number;
}

/**
 * Plans the save from review rows: unselected rows are ignored; selected
 * rows are trimmed and validated (non-empty name, single-line non-empty
 * command), then deduped against already-saved commands and against each
 * other (first wins) by the normalized command key — so an edited command
 * that now collides with a saved action is skipped, not duplicated.
 * Pure.
 */
export function planDetectedSaves(
  rows: readonly DetectedSaveRow[],
  savedCommands: readonly string[],
): DetectedSavePlan {
  const taken = new Set(savedCommands.map(detectedActionCommandKey));
  const accepted: DetectedSavePlan["accepted"] = [];
  let skippedInvalid = 0;
  let skippedDuplicate = 0;
  for (const row of rows) {
    if (!row.selected) continue;
    const name = row.name.trim();
    const command = row.command.trim();
    if (name.length === 0 || command.length === 0 || /[\r\n]/.test(command)) {
      skippedInvalid += 1;
      continue;
    }
    const key = detectedActionCommandKey(command);
    if (taken.has(key)) {
      skippedDuplicate += 1;
      continue;
    }
    taken.add(key);
    accepted.push({
      name,
      command,
      scope: row.scope,
      ...(row.kind !== undefined ? { kind: row.kind } : {}),
      ...(row.watch === true ? { watch: true } : {}),
    });
  }
  return { accepted, skippedInvalid, skippedDuplicate };
}

/**
 * Gathers the detect-actions evidence for one repo (see the module doc):
 * static summary first, then root layout, manifests, `scripts/` heads,
 * and CI workflow `run:` lines, README last. Bounded reads throughout;
 * per-section failures degrade to omission. Never throws.
 */
export async function gatherDetectContext(
  repoId: string,
  projects: ProjectInfo[],
): Promise<string> {
  const rootEntries = await listEntries(repoId, "");
  const rootNames = new Set(rootEntries.map((entry) => entry.name));
  const rootDirs = new Set(
    rootEntries.filter((entry) => entry.kind === "dir").map((entry) => entry.name),
  );

  const manifestPaths = MANIFEST_FILES.filter((name) => rootNames.has(name));
  const manifestBodies = await mapPool(manifestPaths, 4, (name) =>
    readCapped(repoId, name, name === "package.json" ? PACKAGE_JSON_CHARS : MANIFEST_CHARS),
  );

  const scriptEntries = rootDirs.has("scripts")
    ? (await listEntries(repoId, "scripts")).filter(looksRunnable).slice(0, MAX_SCRIPT_FILES)
    : [];
  const scriptBodies = await mapPool(scriptEntries, 4, (entry) =>
    readCapped(repoId, entry.path, SCRIPT_FILE_CHARS),
  );

  const workflowDir = rootDirs.has(".github")
    ? (await listEntries(repoId, ".github/workflows")).filter(
        (entry) => entry.kind === "file" && /\.ya?ml$/i.test(entry.name),
      )
    : [];
  const workflowEntryList = workflowDir.slice(0, MAX_WORKFLOW_FILES);
  const workflowTexts = await mapPool(workflowEntryList, 4, async (entry) => {
    try {
      return decodeTextFile(await readFile(repoId, entry.path));
    } catch {
      return null;
    }
  });

  const readmeName = ["README.md", "README", "readme.md"].find((name) => rootNames.has(name));
  const readmeBody =
    readmeName !== undefined ? await readCapped(repoId, readmeName, README_CHARS) : null;

  const sections: DetectContextSection[] = [
    { title: "Already detected statically (do not repeat these)", body: staticDetectionSummary(projects) },
  ];
  if (rootEntries.length > 0) {
    const names = rootEntries.slice(0, MAX_ROOT_NAMES).map((entry) => entry.name);
    sections.push({
      title: "Repository root layout",
      body: `${names.join(", ")}${rootEntries.length > names.length ? `, … (+${rootEntries.length - names.length} more)` : ""}`,
    });
  }
  manifestPaths.forEach((name, index) => {
    const body = manifestBodies[index]! ?? null;
    if (body !== null) sections.push({ title: name, body });
  });
  // Nested (non-root) static projects: up to 4 members' manifest heads.
  const nestedPaths = projects
    .filter((project) => project.path !== ".")
    .slice(0, 4)
    .flatMap((project) =>
      (PROJECT_MANIFESTS[project.kind] ?? []).map((file) => `${project.path}/${file}`),
    );
  const nestedBodies = await mapPool(nestedPaths, 4, (path) =>
    readCapped(repoId, path, MANIFEST_CHARS),
  );
  nestedPaths.forEach((path, index) => {
    const body = nestedBodies[index]! ?? null;
    if (body !== null) sections.push({ title: path, body });
  });
  scriptEntries.forEach((entry, index) => {
    const body = scriptBodies[index]! ?? null;
    if (body !== null) sections.push({ title: entry.path, body });
  });
  workflowEntryList.forEach((entry, index) => {
    const text = workflowTexts[index]! ?? null;
    if (text === null) return;
    const commands = extractWorkflowRunCommands(text);
    if (commands.length > 0) {
      sections.push({
        title: `CI workflow ${entry.path} (run commands)`,
        body: commands.map((command) => `- ${command}`).join("\n"),
      });
    }
  });
  if (readmeBody !== null && readmeName !== undefined) {
    sections.push({ title: readmeName, body: readmeBody });
  }
  if (sections.length === 1 && projects.length === 0 && rootEntries.length === 0) {
    return "No project files could be read from this repository.";
  }
  return buildDetectContext(sections);
}
