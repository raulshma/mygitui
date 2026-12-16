/**
 * Persisted Alignment-run audit records (spec §10): Client-side JSON under
 * `mygitui.alignment-runs.v1`, surviving dismiss/restart. Records are kept
 * until the user deletes them from Run history — there is no silent cap or
 * eviction. Export renders JSON (the record itself) or a Markdown report.
 */

import type { AlignmentAuditRecord } from "./checkoutAlignment";
import { shortSha } from "./overviewModel";

export const ALIGNMENT_RUNS_KEY = "mygitui.alignment-runs.v1";
export const ALIGNMENT_SETTINGS_KEY = "mygitui.alignment-settings.v1";

interface RunStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

function defaultStorage(): RunStorage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export function loadAlignmentRuns(
  storage: RunStorage | null = defaultStorage(),
): AlignmentAuditRecord[] {
  if (!storage) return [];
  try {
    const raw = storage.getItem(ALIGNMENT_RUNS_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (r): r is AlignmentAuditRecord =>
        typeof r === "object" &&
        r !== null &&
        (r as AlignmentAuditRecord).schema === 1 &&
        typeof (r as AlignmentAuditRecord).runId === "string",
    );
  } catch {
    return [];
  }
}

/** Upserts one record (by runId), newest first. Returns the stored list. */
export function saveAlignmentRun(
  record: AlignmentAuditRecord,
  storage: RunStorage | null = defaultStorage(),
): AlignmentAuditRecord[] {
  const existing = loadAlignmentRuns(storage).filter((r) => r.runId !== record.runId);
  const next = [record, ...existing];
  try {
    storage?.setItem(ALIGNMENT_RUNS_KEY, JSON.stringify(next));
  } catch {
    // Storage full/unavailable: the in-memory wizard still has the record.
  }
  return next;
}

export function deleteAlignmentRun(
  runId: string,
  storage: RunStorage | null = defaultStorage(),
): AlignmentAuditRecord[] {
  const next = loadAlignmentRuns(storage).filter((r) => r.runId !== runId);
  try {
    if (next.length === 0) storage?.removeItem(ALIGNMENT_RUNS_KEY);
    else storage?.setItem(ALIGNMENT_RUNS_KEY, JSON.stringify(next));
  } catch {
    // Ignore: in-memory list already reflects the deletion for this session.
  }
  return next;
}

export function alignmentRunsBytes(
  storage: RunStorage | null = defaultStorage(),
): number {
  try {
    return storage?.getItem(ALIGNMENT_RUNS_KEY)?.length ?? 0;
  } catch {
    return 0;
  }
}

function fmtTime(ms: number | undefined): string {
  if (ms === undefined) return "—";
  return new Date(ms).toISOString();
}

function fmtSnapshot(s: AlignmentAuditRecord["items"][number]["before"]): string {
  if (!s) return "—";
  const dirty =
    s.counts.staged + s.counts.unstaged + s.counts.untracked + s.counts.conflicts;
  return `${s.branch ?? "(detached)"} @ ${s.head ? shortSha(s.head) : "—"} · dirty ${dirty} · ↑${s.ahead} ↓${s.behind}`;
}

/** Human-readable Markdown report for one Alignment run. */
export function alignmentRunToMarkdown(record: AlignmentAuditRecord): string {
  const lines: string[] = [
    `# Alignment run ${record.runId}`,
    "",
    `- Mode: ${record.mode}`,
    `- Started: ${fmtTime(record.startedAt)}`,
    `- Finished: ${fmtTime(record.finishedAt)}`,
    `- Review confirmed: ${fmtTime(record.confirmations.reviewAt)}`,
    `- Start confirmed: ${fmtTime(record.confirmations.startAt)}`,
    `- Secure bundle location: ${record.settings.secureBundleDir || "(none)"}`,
    `- Transport (unreachable source): ${record.settings.transport}`,
    `- Limitations acknowledged: ${record.limitationsAcked ? "yes" : "no"}`,
    "",
  ];
  if (record.limitations.length > 0) {
    lines.push("## Plan limitations (acknowledged before start)", "");
    for (const notice of record.limitations) {
      lines.push(`- **${notice.title}** — ${notice.detail} Affected: ${notice.items.join(", ")}`);
    }
    lines.push("");
  }
  for (const item of record.items) {
    lines.push(`## ${item.repository} → ${item.target}`);
    lines.push("");
    lines.push(`- Source: ${item.source ?? "—"}`);
    lines.push(`- Strategy: ${item.strategy} · Dirty mode: ${item.dirtyMode}`);
    lines.push(`- Status: ${item.status} — ${item.message}`);
    lines.push(`- Before: ${fmtSnapshot(item.before)}`);
    lines.push(`- After: ${fmtSnapshot(item.after)}`);
    if (item.bundlePath) {
      lines.push(`- Safety bundle: ${item.bundlePath} (verified: ${item.bundleVerified === true ? "yes" : "no"})`);
    }
    if (item.stashRef) {
      lines.push(`- Stash: ${item.stashRef}${item.stashKept ? " (kept)" : ""}`);
    }
    if (item.preservationBranch) {
      lines.push(`- Preservation branch: ${item.preservationBranch}`);
    }
    if (item.verifyFailures.length > 0) {
      lines.push(`- Verify failures: ${item.verifyFailures.join("; ")}`);
    }
    if (item.artifacts.length > 0) {
      lines.push(`- Artifacts: ${item.artifacts.join(", ")}`);
    }
    if (item.steps.length > 0) {
      lines.push("");
      lines.push("| Phase | Action | Outcome | Detail |");
      lines.push("|---|---|---|---|");
      for (const step of item.steps) {
        lines.push(
          `| ${step.phase} | ${step.action} | ${step.outcome} | ${(step.detail ?? "").replace(/\|/g, "\\|")} |`,
        );
      }
    }
    lines.push("");
  }
  return lines.join("\n");
}
