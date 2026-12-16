/**
 * Multi-Checkout operations engine for the Repository Overview
 * (Checkout alignment + sibling modes — docs/spec/overview-checkout-alignment.md,
 * ADR 0013).
 *
 * Pure TypeScript with injectable seams (`AlignmentDeps`), mirroring
 * `overviewBatch.ts`: one lane handle per Checkout (local / paired Host /
 * legacy Device), ordered steps per target (safety bundle → fetch/transport
 * → source pre-steps → dirty resolution → mutation → facets → stash
 * reapply → verify), bounded concurrency across targets, and a persisted
 * audit record assembled from the executed steps. The lane factory that
 * builds real handles lives in `checkoutAlignmentLane.ts`; unit tests
 * inject fake handles.
 */

import { describeError } from "$lib/errors";
import type {
  BranchInfo,
  MergeResult,
  RemoteInfo,
  RepoStatus,
  StashInfo,
  SubmoduleInfo,
  TagInfo,
} from "$lib/ipc/types";
import {
  countsFromEntries,
  shortSha,
  type OverviewCounts,
  type OverviewRowData,
} from "./overviewModel";
import { parseHostUri, parseSshUri } from "$lib/stores/tabs.svelte";

// ---------------------------------------------------------------------------
// Vocabulary (GLOSSARY.md): Repository / Checkout / Source Checkout /
// Target Checkout / Checkout alignment / Alignment run / Safety bundle.
// ---------------------------------------------------------------------------

export type LaneKind = "local" | "host" | "device";

export type AlignmentMode =
  | "align-source"
  | "align-remote"
  | "health-check"
  | "publish-converge"
  | "clone-missing"
  | "branch-ops"
  | "fleet-stash"
  | "fleet-bundle"
  | "tag-sync"
  | "maintenance";

export const ALIGNMENT_MODE_LABELS: Record<AlignmentMode, string> = {
  "align-source": "Align to Source Checkout",
  "align-remote": "Align to Remote",
  "health-check": "Fleet Health Check",
  "publish-converge": "Publish Fleet, Then Converge",
  "clone-missing": "Clone Missing Siblings",
  "branch-ops": "Fleet Branch Operations",
  "fleet-stash": "Fleet Stash Operations",
  "fleet-bundle": "Fleet Safety Bundle",
  "tag-sync": "Tag Propagation",
  maintenance: "Maintenance Per Checkout",
};

export interface AlignmentCheckoutRef {
  /** `host://…` / `ssh://…` URI or plain local path. */
  root: string;
  label: string;
  /** Absolute path on the owning machine. */
  path: string;
  /** Live repo id when already open/warmed (else null → transient open). */
  repoId: string | null;
  online?: boolean;
}

export interface AlignmentGroupInput {
  /** Stable group id: repositoryKey ?? representative root. */
  groupId: string;
  repositoryName: string;
  repositoryKey: string | null;
  representativeRoot: string;
  checkouts: AlignmentCheckoutRef[];
}

/** Builds wizard groups from Overview rows (badges = sibling Checkouts). */
export function alignmentGroupsFromRows(rows: readonly OverviewRowData[]): AlignmentGroupInput[] {
  return rows.map((row) => {
    const checkouts: AlignmentCheckoutRef[] =
      row.hostBadges.length > 0
        ? row.hostBadges.map((badge) => ({
            root: badge.root,
            label: badge.label,
            path: checkoutPathOfRoot(badge.root),
            repoId: badge.root === row.root ? row.repoId : null,
            online: badge.online,
          }))
        : [
            {
              root: row.root,
              label: row.isRemoteDevice
                ? "SSH Device"
                : row.isRemoteHost
                  ? "Host"
                  : "this machine",
              path: checkoutPathOfRoot(row.root),
              repoId: row.repoId,
              online: true,
            },
          ];
    if (!checkouts.some((c) => c.root === row.root)) {
      checkouts.unshift({
        root: row.root,
        label: row.isRemoteDevice ? "SSH Device" : row.isRemoteHost ? "Host" : "this machine",
        path: checkoutPathOfRoot(row.root),
        repoId: row.repoId,
        online: true,
      });
    }
    return {
      groupId: row.repositoryKey ?? row.root,
      repositoryName: row.name,
      repositoryKey: row.repositoryKey,
      representativeRoot: row.root,
      checkouts,
    };
  });
}

export function checkoutPathOfRoot(root: string): string {
  const host = parseHostUri(root);
  if (host) return host.path;
  const ssh = parseSshUri(root);
  if (ssh) return ssh.path;
  return root;
}

export function laneKindOfRoot(root: string): LaneKind {
  if (root.startsWith("host://")) return "host";
  if (root.startsWith("ssh://")) return "device";
  return "local";
}

export function slugifyLabel(label: string): string {
  const slug = label
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return slug === "" ? "checkout" : slug;
}

// ---------------------------------------------------------------------------
// Probe + relation
// ---------------------------------------------------------------------------

export interface CheckoutSnapshot {
  branch: string | null;
  detached: boolean;
  head: string | null;
  ahead: number;
  behind: number;
  counts: OverviewCounts;
}

export interface CheckoutProbe {
  ref: AlignmentCheckoutRef;
  lane: LaneKind;
  reachable: boolean;
  blockedReason?: string;
  warnings: string[];
  hasRemote: boolean;
  inProgress: string[];
  linkedWorktrees: number;
  snapshot: CheckoutSnapshot | null;
  probedAt: number;
}

export type Relation =
  | "aligned"
  | "ff"
  | "branch-switch"
  | "target-ahead"
  | "diverged"
  | "detached"
  | "unreachable"
  | "blocked"
  | "unknown";

export interface RelationInput {
  targetHead: string | null;
  sourceHead: string | null;
  targetBranch: string | null;
  sourceBranch: string | null;
  detached: boolean;
  /** Merge base of the two heads, or null when unknown/unrelated/unreachable. */
  mergeBase: string | null;
}

/** Pure relation classification (exported for tests). */
export function classifyRelation(input: RelationInput): Relation {
  const { targetHead, sourceHead, targetBranch, sourceBranch, detached, mergeBase } = input;
  if (!targetHead || !sourceHead) return "unknown";
  if (targetHead === sourceHead && !detached && targetBranch === sourceBranch) return "aligned";
  if (detached) return "detached";
  if (mergeBase === null) return "unreachable";
  if (mergeBase === targetHead) {
    return targetBranch === sourceBranch ? "ff" : "branch-switch";
  }
  if (mergeBase === sourceHead) return "target-ahead";
  return "diverged";
}

export function snapshotOf(status: RepoStatus): CheckoutSnapshot {
  return {
    branch: status.branch,
    detached: status.detached,
    head: status.head,
    ahead: status.ahead,
    behind: status.behind,
    counts: countsFromEntries(status.entries),
  };
}

export function countsAreDirty(counts: OverviewCounts): boolean {
  return counts.staged + counts.unstaged + counts.untracked + counts.conflicts > 0;
}

export function inProgressOf(status: RepoStatus): string[] {
  const out: string[] = [];
  if (status.merging) out.push("merge in progress");
  if (status.rebasing) out.push("rebase in progress");
  if (status.sequencer) out.push("cherry-pick/revert in progress");
  if (status.bisecting) out.push("bisect in progress");
  return out;
}

// ---------------------------------------------------------------------------
// Facets, strategies, plan
// ---------------------------------------------------------------------------

export interface AlignmentFacets {
  branch: boolean;
  head: boolean;
  detachInstead: boolean;
  pushSource: boolean;
  pushSourceLease: boolean;
  commitDirtySource: boolean;
  transferSourceStashes: boolean;
  submodules: boolean;
  submoduleSourceHeads: boolean;
  tagsFetch: boolean;
  tagsAlign: boolean;
  tagsDelete: boolean;
  otherBranches: boolean;
  otherBranchesDelete: boolean;
  remotesAdd: boolean;
  remotesOverwrite: boolean;
  envRelay: boolean;
  envOverwrite: boolean;
  preserveOnReset: boolean;
  stashSnapshotInBundle: boolean;
}

export function defaultFacets(): AlignmentFacets {
  return {
    branch: true,
    head: true,
    detachInstead: false,
    pushSource: false,
    pushSourceLease: false,
    commitDirtySource: false,
    transferSourceStashes: false,
    submodules: true,
    submoduleSourceHeads: false,
    tagsFetch: true,
    tagsAlign: false,
    tagsDelete: false,
    otherBranches: false,
    otherBranchesDelete: false,
    remotesAdd: false,
    remotesOverwrite: false,
    envRelay: false,
    envOverwrite: false,
    preserveOnReset: true,
    stashSnapshotInBundle: false,
  };
}

export type Strategy = "skip" | "ff" | "merge" | "rebase" | "reset-hard" | "reset-soft";

export const STRATEGY_LABELS: Record<Strategy, string> = {
  skip: "Skip",
  ff: "Fast-forward only",
  merge: "Merge source in",
  rebase: "Rebase target-only commits onto source",
  "reset-hard": "Reset --hard to source (bundle-gated)",
  "reset-soft": "Reset --soft to source (keep changes)",
};

export function isDestructiveStrategy(strategy: Strategy): boolean {
  return strategy === "reset-hard" || strategy === "reset-soft";
}

/** Safe default strategy per relation (destructive ones need explicit picks). */
export function defaultStrategyFor(relation: Relation): Strategy {
  switch (relation) {
    case "aligned":
      return "skip";
    case "ff":
    case "branch-switch":
    case "detached":
      return "ff";
    default:
      return "skip";
  }
}

export type DirtyMode = "abort" | "stash-reapply" | "stash-only" | "commit-preserve";

export interface DirtyOptions {
  includeUntracked: boolean;
  archiveDirty: boolean;
  cherryPickBack: boolean;
}

export function defaultDirtyOptions(): DirtyOptions {
  return { includeUntracked: true, archiveDirty: false, cherryPickBack: false };
}

export type Transport = "push-source" | "bundle-relay" | "skip";

export interface RunSettings {
  secureBundleDir: string;
  bundleByDefault: boolean;
  fetchBeforePlan: boolean;
  concurrency: number;
  sequential: boolean;
  stopOnFailure: boolean;
  leaveReportOnTarget: boolean;
  sourceCommitMessage: string;
  wipCommitMessage: string;
  transport: Transport;
  /** Mode-specific: branch-ops target branch. */
  branchName: string;
  /** Mode-specific: fleet-stash operation + index. */
  stashOp: "stash-all" | "apply" | "pop" | "drop";
  stashIndex: number;
  /** Mode-specific: publish-converge destination. */
  convergeTo: "remote" | "source";
  /** Mode-specific: clone-missing destinations keyed by missing ref root. */
  cloneDestinations: Record<string, string>;
  cloneThenAlign: boolean;
  /** Mode-specific: maintenance op name (maintenance_run vocabulary). */
  maintenanceOp: string;
}

export function defaultRunSettings(): RunSettings {
  return {
    secureBundleDir: "",
    bundleByDefault: true,
    fetchBeforePlan: true,
    concurrency: 3,
    sequential: false,
    stopOnFailure: false,
    leaveReportOnTarget: false,
    sourceCommitMessage: "",
    wipCommitMessage: "",
    transport: "bundle-relay",
    branchName: "",
    stashOp: "stash-all",
    stashIndex: 0,
    convergeTo: "remote",
    cloneDestinations: {},
    cloneThenAlign: false,
    maintenanceOp: "gc",
  };
}

export type ItemStatus =
  | "queued"
  | "running"
  | "done"
  | "skipped"
  | "blocked"
  | "failed"
  | "needs-attention"
  | "cancelled"
  | "verify-failed";

export interface StepRecord {
  phase: string;
  action: string;
  startedAt: number;
  endedAt?: number;
  outcome: "ok" | "failed" | "skipped" | "info";
  detail?: string;
}

export interface PlanItem {
  id: string;
  groupId: string;
  repositoryName: string;
  repositoryKey: string | null;
  source: AlignmentCheckoutRef | null;
  target: AlignmentCheckoutRef;
  selected: boolean;
  probe: CheckoutProbe | null;
  sourceProbe: CheckoutProbe | null;
  relation: Relation;
  blockedReason?: string;
  warnings: string[];
  strategy: Strategy;
  dirtyMode: DirtyMode;
  dirtyOptions: DirtyOptions;
  facets: AlignmentFacets;
  bundle: boolean;
  bundlePath?: string;
  bundleVerified?: boolean;
  status: ItemStatus;
  message: string;
  currentStep?: string;
  before?: CheckoutSnapshot;
  after?: CheckoutSnapshot;
  steps: StepRecord[];
  stashRef?: string;
  stashSha?: string;
  stashKept: boolean;
  preservationBranch?: string;
  wipSha?: string;
  artifacts: string[];
  verifyFailures: string[];
}

export interface AlignmentPlan {
  runId: string;
  mode: AlignmentMode;
  createdAt: number;
  settings: RunSettings;
  items: PlanItem[];
  confirmations: { reviewAt?: number; startAt?: number };
  /** Detected limitations for this plan (see planLimitations); the wizard
   *  surfaces them before Confirm #2 and requires acknowledgement. */
  limitations?: LimitationNotice[];
  limitationsAcked?: boolean;
}

/** One detected limitation that will apply to specific plan items. */
export interface LimitationNotice {
  id: string;
  title: string;
  detail: string;
  /** Labels of affected items (`repository @ target`). */
  items: string[];
}

/**
 * Detects limitations that will apply to this plan BEFORE anything runs:
 * lane capability gaps and facet semantics the user might not expect.
 * The wizard shows these in the confirm step and requires explicit
 * acknowledgement (`canStartRun` gates on it) — detect, inform, permission.
 */
export function planLimitations(plan: AlignmentPlan): LimitationNotice[] {
  const byId = new Map<string, LimitationNotice>();
  const add = (id: string, title: string, detail: string, itemLabel: string): void => {
    const existing = byId.get(id);
    if (existing) {
      if (!existing.items.includes(itemLabel)) existing.items.push(itemLabel);
    } else {
      byId.set(id, { id, title, detail, items: [itemLabel] });
    }
  };
  for (const item of plan.items) {
    if (!item.selected || item.status === "blocked") continue;
    const label = `${item.repositoryName} @ ${item.target.label}`;
    const lane = laneKindOfRoot(item.target.root);
    if (item.facets.submoduleSourceHeads && item.source) {
      add(
        "submodule-source-heads",
        "Submodule HEADs will differ from recorded gitlinks",
        "Source submodule HEADs are checked out on targets; the superproject gitlink only moves when you commit it there. Dirty submodule content follows the target's dirty mode.",
        label,
      );
    }
    if (item.facets.otherBranches && item.source) {
      add(
        "other-branches-ff",
        "Other branches update fast-forward only",
        "Existing non-current branches are updated only when fast-forwardable (ref update with old-oid guard); diverged or worktree-checked-out branches are left untouched and reported per branch.",
        label,
      );
    }
    if (item.facets.envRelay && item.source) {
      add(
        "env-relay-contents",
        "Env file contents travel but are never audited",
        "Ignored .env* files are relayed to targets (capped); only their names — never contents — appear in the audit record.",
        label,
      );
    }
    if (lane === "device") {
      add(
        "device-lane",
        "Device lane: step-level progress, no mid-operation cancel",
        "Operations on this Device show step-level progress only and cannot be cancelled mid-operation; pause/cancel take effect between steps. Clone-to-Device has no live progress streaming.",
        label,
      );
      if (plan.mode === "align-source" && plan.settings.transport === "bundle-relay") {
        add(
          "device-transfer-bundle",
          "Transfer bundles to Devices verify by fetching",
          "Partial source bundles relayed to a Device are proven by fetching them on the Device, not verified at creation (Safety bundles (--all) are verified Client-side).",
          label,
        );
      }
    }
    if (lane === "host") {
      add(
        "host-session-detach",
        "Paired-Host sessions are detached, not closed",
        "Transient Host Sessions opened for probing/execution are detached afterwards and remain on the Host for future attaches; borrowed Sessions (open tabs) are never touched.",
        label,
      );
    }
  }
  return [...byId.values()];
}

/** Run-id: `align-20260101-120000-ab12` (sortable, filesystem-safe). */
export function mintRunId(now: Date = new Date()): string {
  const pad = (n: number): string => String(n).padStart(2, "0");
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  const suffix = Math.floor(Math.random() * 0xffff)
    .toString(16)
    .padStart(4, "0");
  return `align-${stamp}-${suffix}`;
}

/**
 * Builds plan items from groups + per-Repository source picks + probes.
 * For align modes each non-source sibling is a target; health-check and
 * fleet modes target every Checkout (source = itself where useful).
 */
export function buildPlanItems(
  groups: readonly AlignmentGroupInput[],
  sourceRootByGroup: Readonly<Record<string, string>>,
  probes: ReadonlyMap<string, CheckoutProbe>,
  mode: AlignmentMode,
  defaults: { facets: AlignmentFacets; dirtyMode: DirtyMode; bundleByDefault: boolean },
): PlanItem[] {
  const items: PlanItem[] = [];
  for (const group of groups) {
    const sourceRoot =
      sourceRootByGroup[group.groupId] ?? group.checkouts[0]?.root ?? group.representativeRoot;
    const source = group.checkouts.find((c) => c.root === sourceRoot) ?? null;
    const sourceProbe = source ? (probes.get(source.root) ?? null) : null;
    const targets =
      mode === "align-source" || mode === "publish-converge" || mode === "clone-missing"
        ? group.checkouts.filter((c) => c.root !== sourceRoot)
        : group.checkouts;
    for (const target of targets) {
      const probe = probes.get(target.root) ?? null;
      const warnings: string[] = [];
      let blockedReason: string | undefined;
      if (target.online === false) blockedReason = "Host/Device offline (stale cache only)";
      else if (probe && !probe.reachable) blockedReason = probe.blockedReason ?? "unreachable";
      else if (!probe) blockedReason = "not probed";
      if (probe) warnings.push(...probe.warnings);

      let relation: Relation = "unknown";
      if (probe?.snapshot && sourceProbe?.snapshot) {
        const s = sourceProbe.snapshot;
        const t = probe.snapshot;
        relation = classifyRelation({
          targetHead: t.head,
          sourceHead: s.head,
          targetBranch: t.branch,
          sourceBranch: s.branch,
          detached: t.detached,
          // Merge-base is resolved during execution (needs the target lane);
          // the wizard probe classifies with heads/branches only where
          // equality is decisive, else leaves "unknown" → ff/skip choice.
          mergeBase:
            t.head && s.head && t.head === s.head ? t.head : null,
        });
        if (t.head && s.head && t.head !== s.head && relation === "unknown") {
          relation = "unknown";
        }
      }
      const strategy = defaultStrategyFor(relation);
      items.push({
        id: `${group.groupId}::${target.root}`,
        groupId: group.groupId,
        repositoryName: group.repositoryName,
        repositoryKey: group.repositoryKey,
        source: mode === "align-source" || mode === "clone-missing" || mode === "publish-converge" ? source : null,
        target,
        selected: blockedReason === undefined,
        probe,
        sourceProbe,
        relation,
        blockedReason,
        warnings,
        strategy,
        dirtyMode: defaults.dirtyMode,
        dirtyOptions: defaultDirtyOptions(),
        facets: { ...defaults.facets },
        bundle: defaults.bundleByDefault,
        status: blockedReason ? "blocked" : "queued",
        message: blockedReason ?? "Queued",
        steps: [],
        stashKept: false,
        artifacts: [],
        verifyFailures: [],
      });
    }
    // A Repository with a single Checkout has no sibling target in align
    // modes; surface it as a skipped item so the plan explains itself.
    if (
      (mode === "align-source" || mode === "clone-missing") &&
      targets.length === 0 &&
      group.checkouts.length > 0
    ) {
      const only = group.checkouts[0]!;
      items.push({
        id: `${group.groupId}::${only.root}`,
        groupId: group.groupId,
        repositoryName: group.repositoryName,
        repositoryKey: group.repositoryKey,
        source,
        target: only,
        selected: false,
        probe: probes.get(only.root) ?? null,
        sourceProbe,
        relation: "aligned",
        warnings: [],
        strategy: "skip",
        dirtyMode: defaults.dirtyMode,
        dirtyOptions: defaultDirtyOptions(),
        facets: { ...defaults.facets },
        bundle: false,
        status: "skipped",
        message: "Only one Checkout exists — nothing to align",
        steps: [],
        stashKept: false,
        artifacts: [],
        verifyFailures: [],
      });
    }
  }
  return items;
}

/** True when the wizard may start: secure dir set (if any bundle) + both confirms. */
export function canStartRun(plan: AlignmentPlan): { ok: boolean; reason?: string } {
  const active = plan.items.filter((i) => i.selected && i.status !== "blocked");
  if (active.length === 0) return { ok: false, reason: "No runnable targets selected" };
  const needsBundle = active.some((i) => i.bundle && i.strategy !== "skip");
  if (needsBundle && plan.settings.secureBundleDir.trim() === "") {
    return { ok: false, reason: "Choose a secure bundle location first" };
  }
  if (plan.confirmations.reviewAt === undefined) {
    return { ok: false, reason: "Review confirmation (1 of 2) is required" };
  }
  if (plan.confirmations.startAt === undefined) {
    return { ok: false, reason: "Final confirmation (2 of 2) is required" };
  }
  if ((plan.limitations?.length ?? 0) > 0 && !plan.limitationsAcked) {
    return { ok: false, reason: "Acknowledge the plan limitations first" };
  }
  return { ok: true };
}

/** Destructive summary lines for Confirm #1/#2 (pure; unit-tested). */
export function destructiveSummaryLines(plan: AlignmentPlan): string[] {
  const lines: string[] = [];
  for (const item of plan.items) {
    if (!item.selected || item.status === "blocked") continue;
    const label = `${item.repositoryName} @ ${item.target.label}`;
    if (item.strategy === "reset-hard") {
      lines.push(
        `${label} will be RESET --hard to ${item.sourceProbe?.snapshot?.head ? shortSha(item.sourceProbe.snapshot.head) : "source"}${item.bundle ? "" : " (NO Safety bundle)"}`,
      );
    } else if (item.strategy === "reset-soft") {
      lines.push(`${label} will be RESET --soft to source (changes kept uncommitted)`);
    } else if (item.strategy === "merge") {
      lines.push(`${label} will merge the source HEAD into its branch`);
    } else if (item.strategy === "rebase") {
      lines.push(`${label} will rebase its target-only commits onto the source HEAD`);
    }
    if (item.facets.otherBranchesDelete) lines.push(`${label}: target-only local branches will be deleted`);
    if (item.facets.tagsDelete) lines.push(`${label}: tags absent on the source will be deleted`);
    if (item.facets.remotesOverwrite) lines.push(`${label}: existing remote URLs may be overwritten`);
    if (item.facets.commitDirtySource && item.sourceProbe) {
      lines.push(`${item.repositoryName}: dirty Source Checkout will be committed first`);
    }
  }
  return lines;
}

// ---------------------------------------------------------------------------
// Deps (injected lanes)
// ---------------------------------------------------------------------------

export interface LaneHandle {
  ref: AlignmentCheckoutRef;
  repoId: string;
  lane: LaneKind;
  hostId: string | null;
  deviceId: string | null;
  sessionId: string | null;
  checkoutPath: string;
  invoke<T>(op: string, args: Record<string, unknown>): Promise<T>;
  /** Commit shas in (fromExclusive, toInclusive], oldest first. */
  logRange(fromExclusive: string, toInclusive: string): Promise<string[]>;
  close(): Promise<void>;
}

export interface BundleResult {
  path: string;
  verified: boolean;
  detail?: string;
}

export interface AlignmentDeps {
  open(ref: AlignmentCheckoutRef): Promise<LaneHandle>;
  bundle(
    handle: LaneHandle,
    opts: { clientPath: string; refs: string[]; all: boolean },
  ): Promise<BundleResult>;
  /** Relay a Client-side bundle file into the target repo and fetch it. */
  relayBundleToTarget(
    target: LaneHandle,
    clientBundlePath: string,
    refspecs: string[],
  ): Promise<void>;
  archiveDirty(handle: LaneHandle, clientPath: string): Promise<string>;
  relayEnv(
    source: LaneHandle,
    target: LaneHandle,
    overwrite: boolean,
  ): Promise<{ relayed: string[]; skipped: string[] }>;
  cloneMissing(
    source: LaneHandle,
    target: AlignmentCheckoutRef,
    args: { url: string; destination: string; repositoryKey: string | null },
  ): Promise<{ path: string }>;
  /** Optional: leave the run report Markdown at an absolute path on the
   *  target machine (`.git/mygitui-align/<run-id>.md`, Machine-files lane). */
  leaveReportCopy?(
    ref: AlignmentCheckoutRef,
    destPath: string,
    markdown: string,
  ): Promise<string>;
  now(): number;
  sleep(ms: number): Promise<void>;
}

export interface AlignmentCallbacks {
  onItemUpdate(item: PlanItem): void;
  onRepoSettled?(root: string): Promise<void> | void;
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

interface WorktreeInfoLike {
  path?: string;
}

export async function probeCheckout(
  ref: AlignmentCheckoutRef,
  deps: AlignmentDeps,
  opts: { fetchBeforePlan?: boolean } = {},
): Promise<CheckoutProbe> {
  const lane = laneKindOfRoot(ref.root);
  const base: CheckoutProbe = {
    ref,
    lane,
    reachable: false,
    warnings: [],
    hasRemote: false,
    inProgress: [],
    linkedWorktrees: 0,
    snapshot: null,
    probedAt: deps.now(),
  };
  if (ref.online === false) {
    return { ...base, blockedReason: "Host/Device offline (stale cache only)" };
  }
  let handle: LaneHandle | null = null;
  try {
    handle = await deps.open(ref);
    const status = await handle.invoke<RepoStatus>("repo_status", { repo_id: handle.repoId });
    const snapshot = snapshotOf(status);
    let hasRemote = false;
    try {
      const remotes = await handle.invoke<RemoteInfo[]>("remotes", { repo_id: handle.repoId });
      hasRemote = remotes.length > 0;
      if (opts.fetchBeforePlan && hasRemote) {
        const remote = remotes.find((r) => r.name === "origin") ?? remotes[0]!;
        await handle.invoke("fetch", {
          repo_id: handle.repoId,
          options: { remote: remote.name, prune: true, refs: [], depth: null },
        });
      }
    } catch {
      // Remotes are advisory for probing; mutation steps re-check.
    }
    let linkedWorktrees = 0;
    try {
      const worktrees = await handle.invoke<WorktreeInfoLike[]>("worktrees", {
        repo_id: handle.repoId,
      });
      linkedWorktrees = Array.isArray(worktrees) ? worktrees.length : 0;
    } catch {
      linkedWorktrees = 0;
    }
    const inProgress = inProgressOf(status);
    const warnings = [...base.warnings];
    if (linkedWorktrees > 1) {
      warnings.push(`${linkedWorktrees} linked worktrees — branch operations may be blocked there`);
    }
    if (snapshot.counts.conflicts > 0) {
      warnings.push(`${snapshot.counts.conflicts} conflicted file(s)`);
    }
    return {
      ...base,
      reachable: true,
      hasRemote,
      inProgress,
      linkedWorktrees,
      snapshot,
      warnings,
      probedAt: deps.now(),
    };
  } catch (err) {
    return { ...base, blockedReason: describeError(err) };
  } finally {
    if (handle) await handle.close().catch(() => {});
  }
}

/** Per-Checkout probe budget: a lane that never answers (dead daemon
 *  connection, wedged SSH session) blocks its item after this long
 *  instead of stalling the whole probe forever (QA-ALIGN-7). Generous
 *  enough for a manual Device-auth prompt during connect. */
export const PROBE_TIMEOUT_MS = 60_000;

export async function probeCheckouts(
  refs: readonly AlignmentCheckoutRef[],
  deps: AlignmentDeps,
  opts: {
    fetchBeforePlan?: boolean;
    onProgress?(done: number, total: number): void;
    timeoutMs?: number;
  } = {},
): Promise<Map<string, CheckoutProbe>> {
  const timeoutMs = opts.timeoutMs ?? PROBE_TIMEOUT_MS;
  const out = new Map<string, CheckoutProbe>();
  let done = 0;
  for (const ref of refs) {
    const probe = await probeWithTimeout(ref, deps, opts, timeoutMs);
    out.set(ref.root, probe);
    done += 1;
    opts.onProgress?.(done, refs.length);
  }
  return out;
}

async function probeWithTimeout(
  ref: AlignmentCheckoutRef,
  deps: AlignmentDeps,
  opts: { fetchBeforePlan?: boolean },
  timeoutMs: number,
): Promise<CheckoutProbe> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<CheckoutProbe>((resolve) => {
    timer = setTimeout(() => {
      resolve({
        ref,
        lane: laneKindOfRoot(ref.root),
        reachable: false,
        warnings: [],
        hasRemote: false,
        inProgress: [],
        linkedWorktrees: 0,
        snapshot: null,
        probedAt: deps.now(),
        blockedReason: `Probe timed out after ${Math.round(timeoutMs / 1000)}s — lane unresponsive`,
      });
    }, timeoutMs);
  });
  try {
    return await Promise.race([probeCheckout(ref, deps, opts), timeout]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

// ---------------------------------------------------------------------------
// Execution helpers
// ---------------------------------------------------------------------------

function remoteNameOf(remotes: readonly RemoteInfo[]): string | null {
  return (remotes.find((r) => r.name === "origin") ?? remotes[0])?.name ?? null;
}

async function statusOf(handle: LaneHandle): Promise<RepoStatus> {
  return handle.invoke<RepoStatus>("repo_status", { repo_id: handle.repoId });
}

async function snapshotOfHandle(handle: LaneHandle): Promise<CheckoutSnapshot> {
  return snapshotOf(await statusOf(handle));
}

async function mergeBaseOf(handle: LaneHandle, a: string, b: string): Promise<string | null> {
  try {
    return await handle.invoke<string | null>("repo_merge_base", {
      repo_id: handle.repoId,
      a,
      b,
    });
  } catch {
    return null;
  }
}

async function refsOf(handle: LaneHandle): Promise<Record<string, string>> {
  const pairs = await handle.invoke<Array<[string, string]>>("repo_refs", {
    repo_id: handle.repoId,
  });
  const out: Record<string, string> = {};
  for (const [name, sha] of pairs) out[name] = sha;
  return out;
}

interface GroupRuntime {
  sourceHead: string | null;
  sourceBranch: string | null;
  sourceDirty: boolean;
  transferBundlePath?: string;
  prepared: boolean;
}

export interface AlignmentRunHandle {
  promise: Promise<AlignmentAuditRecord>;
  cancel(): void;
  pause(): void;
  resume(): void;
}

export interface AlignmentAuditRecord {
  schema: 1;
  runId: string;
  mode: AlignmentMode;
  startedAt: number;
  finishedAt: number;
  confirmations: { reviewAt?: number; startAt?: number };
  limitations: LimitationNotice[];
  limitationsAcked: boolean;
  settings: RunSettings;
  items: Array<{
    id: string;
    repository: string;
    source: string | null;
    target: string;
    strategy: Strategy;
    dirtyMode: DirtyMode;
    facets: AlignmentFacets;
    status: ItemStatus;
    message: string;
    before?: CheckoutSnapshot;
    after?: CheckoutSnapshot;
    steps: StepRecord[];
    bundlePath?: string;
    bundleVerified?: boolean;
    stashRef?: string;
    stashKept: boolean;
    preservationBranch?: string;
    artifacts: string[];
    verifyFailures: string[];
  }>;
}

/**
 * Executes a confirmed plan. Mutates plan items in place and reports each
 * change via callbacks (the wizard clones for reactivity). Resolves with
 * the persisted-ready audit record.
 */
export function runAlignmentPlan(
  plan: AlignmentPlan,
  deps: AlignmentDeps,
  callbacks: AlignmentCallbacks,
): AlignmentRunHandle {
  const startedAt = deps.now();
  let cancelled = false;
  let paused = false;
  const handles = new Map<string, LaneHandle>();

  const emit = (item: PlanItem): void => callbacks.onItemUpdate(item);

  const getHandle = async (ref: AlignmentCheckoutRef): Promise<LaneHandle> => {
    const existing = handles.get(ref.root);
    if (existing) return existing;
    const handle = await deps.open(ref);
    handles.set(ref.root, handle);
    return handle;
  };

  const waitIfPaused = async (): Promise<void> => {
    while (paused && !cancelled) {
      await deps.sleep(100);
    }
  };

  const step = async <T,>(
    item: PlanItem,
    phase: string,
    action: string,
    fn: () => Promise<T>,
  ): Promise<T> => {
    const record: StepRecord = {
      phase,
      action,
      startedAt: deps.now(),
      outcome: "info",
    };
    item.steps.push(record);
    // Mutate the record AS STORED in the item (through whatever proxy the
    // caller keeps the plan in — the wizard's $state): mutating the raw
    // closure object bypasses the proxy, so outcomes never visibly landed
    // and every step rendered "info" forever (QA-ALIGN-15).
    const stored = item.steps[item.steps.length - 1] ?? record;
    item.currentStep = action;
    emit(item);
    try {
      const result = await fn();
      stored.outcome = "ok";
      stored.endedAt = deps.now();
      emit(item);
      return result;
    } catch (err) {
      stored.outcome = "failed";
      stored.detail = describeError(err);
      stored.endedAt = deps.now();
      emit(item);
      throw err;
    }
  };

  const probeHandle = async (
    handle: LaneHandle,
  ): Promise<{ status: RepoStatus; snapshot: CheckoutSnapshot }> => {
    const status = await statusOf(handle);
    return { status, snapshot: snapshotOf(status) };
  };

  // -- source pre-steps (once per Repository group) -------------------------
  const groupsRuntime = new Map<string, GroupRuntime>();

  const prepareGroup = async (item: PlanItem): Promise<GroupRuntime> => {
    const cached = groupsRuntime.get(item.groupId);
    if (cached?.prepared) return cached;
    const runtime: GroupRuntime = {
      sourceHead: item.sourceProbe?.snapshot?.head ?? null,
      sourceBranch: item.sourceProbe?.snapshot?.branch ?? null,
      sourceDirty: item.facets.commitDirtySource
        ? countsAreDirty(item.sourceProbe?.snapshot?.counts ?? { staged: 0, unstaged: 0, untracked: 0, conflicts: 0 })
        : false,
      prepared: false,
    };
    groupsRuntime.set(item.groupId, runtime);
    if (!item.source || (plan.mode !== "align-source" && plan.mode !== "publish-converge")) {
      runtime.prepared = true;
      return runtime;
    }
    // Any item in the group opting into source facets applies them once;
    // the group facets are the union over its items.
    const groupItems = plan.items.filter((i) => i.groupId === item.groupId);
    const anyFacet = (key: keyof AlignmentFacets): boolean =>
      groupItems.some((i) => i.facets[key]);
    const sourceHandle = await getHandle(item.source);
    const { snapshot: fresh } = await probeHandle(sourceHandle);
    runtime.sourceHead = fresh.head;
    runtime.sourceBranch = fresh.branch;

    if (anyFacet("commitDirtySource") && countsAreDirty(fresh.counts)) {
      const message =
        plan.settings.sourceCommitMessage.trim() ||
        `mygitui: source wip for alignment ${plan.runId}`;
      await step(item, "source", "Commit dirty source worktree", async () => {
        await sourceHandle.invoke("stage_all", { repo_id: sourceHandle.repoId, unstage: false });
        const sha = await sourceHandle.invoke<string>("commit", {
          repo_id: sourceHandle.repoId,
          options: {
            message,
            amend: false,
            no_verify: false,
            allow_empty: false,
            author: null,
            signoff: false,
            paths: null,
          },
        });
        runtime.sourceHead = sha;
        runtime.sourceDirty = false;
      });
    }
    if (anyFacet("pushSource")) {
      const remotes = await sourceHandle.invoke<RemoteInfo[]>("remotes", {
        repo_id: sourceHandle.repoId,
      });
      const remote = remoteNameOf(remotes);
      const branch = runtime.sourceBranch;
      if (remote && branch) {
        await step(item, "source", `Push source ${branch} to ${remote}`, async () => {
          await sourceHandle.invoke("push", {
            repo_id: sourceHandle.repoId,
            options: {
              remote,
              branch,
              force: false,
              force_with_lease: anyFacet("pushSourceLease"),
              set_upstream: false,
              refs: [],
              tags: false,
              delete: false,
              atomic: false,
            },
          });
        });
      }
    }
    if (anyFacet("tagsAlign")) {
      try {
        const tags = await sourceHandle.invoke<TagInfo[]>("tag_list", {
          repo_id: sourceHandle.repoId,
        });
        const remotes = await sourceHandle.invoke<RemoteInfo[]>("remotes", {
          repo_id: sourceHandle.repoId,
        });
        const remote = remoteNameOf(remotes);
        if (remote && tags.length > 0) {
          await step(item, "source", `Push ${tags.length} source tag(s) to ${remote}`, async () => {
            await sourceHandle.invoke("push", {
              repo_id: sourceHandle.repoId,
              options: {
                remote,
                branch: runtime.sourceBranch ?? "",
                force: false,
                force_with_lease: false,
                set_upstream: false,
                refs: tags.map((t) => `refs/tags/${t.name}`),
                tags: false,
                delete: false,
                atomic: false,
              },
            });
          });
        }
      } catch {
        // Tag push failures surface on the target items that need them.
      }
    }
    runtime.prepared = true;
    return runtime;
  };

  // -- per-target execution ---------------------------------------------------
  const executeItem = async (item: PlanItem): Promise<void> => {
    item.status = "running";
    item.message = "Running…";
    emit(item);
    try {
      if (cancelled) {
        item.status = "cancelled";
        item.message = "Cancelled";
        return;
      }
      await executeItemInner(item);
    } catch (err) {
      const current = item.status as ItemStatus;
      if (current === "needs-attention" || current === "verify-failed") return;
      // A conflicted merge/rebase or a failed stash reapply leaves the item
      // needs-attention; everything else is a plain failure.
      item.status = "failed";
      item.message = describeError(err);
      // In-item restore (spec §10): when this run stashed the dirty
      // worktree and the target is clean again, put HEAD + stash back so
      // a failed ff/merge doesn't strand the user's work in a stash
      // (QA-ALIGN-11). Best-effort; the restore outcome is step-logged.
      await restoreAfterFailure(item).catch(() => undefined);
    } finally {
      emit(item);
      try {
        await callbacks.onRepoSettled?.(item.target.root);
      } catch {
        // Row refresh must not abort the run.
      }
    }
  };

  const executeItemInner = async (item: PlanItem): Promise<void> => {
    if (plan.mode === "clone-missing") {
      // The target Checkout does not exist yet — never open it.
      await executeCloneMissing(item, null as unknown as LaneHandle);
      return;
    }
    const targetHandle = await getHandle(item.target);
    const { status: freshStatus, snapshot: fresh } = await probeHandle(targetHandle);
    item.before = item.probe?.snapshot ?? fresh;

    if (inProgressOf(freshStatus).length > 0) {
      item.status = "blocked";
      item.message = `Blocked: ${inProgressOf(freshStatus).join(", ")}`;
      return;
    }
    if (fresh.counts.conflicts > 0) {
      item.status = "blocked";
      item.message = `Blocked: ${fresh.counts.conflicts} conflicted file(s) — resolve them first`;
      return;
    }

    const runtime =
      item.source && (plan.mode === "align-source" || plan.mode === "publish-converge")
        ? await prepareGroup(item)
        : null;
    let sourceHead =
      plan.mode === "align-remote" || plan.mode === "publish-converge"
        ? null
        : (runtime?.sourceHead ?? item.sourceProbe?.snapshot?.head ?? null);
    let sourceBranch =
      runtime?.sourceBranch ?? item.sourceProbe?.snapshot?.branch ?? null;

    // Mode dispatch for non-alignment modes.
    if (plan.mode === "health-check") {
      item.after = fresh;
      item.status = "done";
      item.message = `Probed: ${fresh.branch ?? "detached"} @ ${fresh.head ? shortSha(fresh.head) : "—"}`;
      return;
    }
    if (plan.mode === "fleet-bundle") {
      const bundlePath = bundleClientPath(plan, item);
      const result = await step(item, "safety", "Create Safety bundle", () =>
        deps.bundle(targetHandle, { clientPath: bundlePath, refs: [], all: true }),
      );
      item.bundlePath = result.path;
      item.bundleVerified = result.verified;
      item.artifacts.push(result.path);
      item.after = fresh;
      item.status = "done";
      item.message = `Bundled to ${result.path}${result.verified ? "" : " (verify unavailable on this lane)"}`;
      return;
    }
    if (plan.mode === "maintenance") {
      const out = await step(item, "execute", `Maintenance: ${plan.settings.maintenanceOp}`, () =>
        targetHandle.invoke<string>("maintenance_run", {
          repo_id: targetHandle.repoId,
          op: plan.settings.maintenanceOp,
        }),
      );
      item.after = (await probeHandle(targetHandle)).snapshot;
      item.status = "done";
      item.message = (out ?? "").trim().split("\n")[0]?.slice(0, 120) || "Completed";
      return;
    }
    if (plan.mode === "fleet-stash") {
      await executeFleetStash(item, targetHandle, fresh);
      return;
    }
    if (plan.mode === "tag-sync") {
      if (item.source) {
        const src = await getHandle(item.source);
        await syncTags(item, src, targetHandle);
      } else {
        await fetchTarget(item, targetHandle);
      }
      item.after = (await probeHandle(targetHandle)).snapshot;
      item.status = "done";
      item.message = "Tags synced";
      return;
    }
    if (plan.mode === "branch-ops") {
      await executeBranchOps(item, targetHandle, fresh);
      return;
    }

    // align-source / align-remote / publish-converge -----------------------
    if (plan.mode === "publish-converge") {
      const remotes = await targetHandle.invoke<RemoteInfo[]>("remotes", {
        repo_id: targetHandle.repoId,
      });
      const remote = remoteNameOf(remotes);
      if (remote && fresh.branch && fresh.ahead > 0) {
        await step(item, "publish", `Push ${fresh.branch} to ${remote}`, async () => {
          await targetHandle.invoke("push", {
            repo_id: targetHandle.repoId,
            options: {
              remote,
              branch: fresh.branch,
              force: false,
              force_with_lease: false,
              set_upstream: false,
              refs: [],
              tags: false,
              delete: false,
              atomic: false,
            },
          });
        });
      }
      if (plan.settings.convergeTo === "source" && item.source) {
        sourceHead = runtime?.sourceHead ?? item.sourceProbe?.snapshot?.head ?? null;
        sourceBranch = runtime?.sourceBranch ?? item.sourceProbe?.snapshot?.branch ?? null;
      }
    }

    // Safety bundle BEFORE any mutation of this target.
    const needsMutation =
      item.strategy !== "skip" &&
      !(item.relation === "aligned" && fresh.head === sourceHead);
    if (item.bundle && needsMutation) {
      const bundlePath = bundleClientPath(plan, item);
      const beforeHead = fresh.head;
      const result = await step(item, "safety", "Create Safety bundle", () =>
        deps.bundle(targetHandle, { clientPath: bundlePath, refs: [], all: true }),
      );
      item.bundlePath = result.path;
      item.bundleVerified = result.verified;
      item.artifacts.push(result.path);
      if (result.detail) {
        item.steps[item.steps.length - 1]!.detail = result.detail;
      }
      void beforeHead;
    }

    // Fetch + transport resolution.
    await fetchTarget(item, targetHandle);
    if (plan.mode === "align-remote" || (plan.mode === "publish-converge" && plan.settings.convergeTo === "remote")) {
      const resolved = await resolveRemoteSource(item, targetHandle);
      sourceHead = resolved.head;
      sourceBranch = resolved.branch;
    } else if (sourceHead) {
      let base = fresh.head ? await mergeBaseOf(targetHandle, fresh.head, sourceHead) : null;
      if (base === null && fresh.head && fresh.head !== sourceHead) {
        const transport = plan.settings.transport;
        if (transport === "bundle-relay" && item.source) {
          const sourceHandle = await getHandle(item.source);
          const transferPath = `${plan.settings.secureBundleDir}/${plan.runId}/${slugifyLabel(item.repositoryName)}-source.bundle`;
          await step(item, "transport", "Relay source bundle to target", async () => {
            // `git bundle create` refuses bare commit ids ("Refusing to
            // create empty bundle") — bundle the ref naming the source
            // HEAD and fetch that ref; the objects then satisfy
            // merge-base against `sourceHead` on the target (QA-ALIGN-6).
            const bundleRefs = sourceBranch ? [`refs/heads/${sourceBranch}`] : ["HEAD"];
            const created = await deps.bundle(sourceHandle, {
              clientPath: transferPath,
              refs: bundleRefs,
              all: false,
            });
            item.artifacts.push(created.path);
            await deps.relayBundleToTarget(targetHandle, created.path, bundleRefs);
          });
          base = await mergeBaseOf(targetHandle, fresh.head, sourceHead);
        } else if (transport === "push-source") {
          await fetchTarget(item, targetHandle);
          base = await mergeBaseOf(targetHandle, fresh.head, sourceHead);
        }
      }
      if (base === null && fresh.head && fresh.head !== sourceHead) {
        item.status = "blocked";
        item.message =
          "Source HEAD is not reachable from this target (choose Push source or Bundle relay transport)";
        return;
      }
      item.relation = classifyRelation({
        targetHead: fresh.head,
        sourceHead,
        targetBranch: fresh.branch,
        sourceBranch,
        detached: fresh.detached,
        mergeBase: base,
      });
    }

    if (item.strategy === "skip" || item.relation === "aligned") {
      item.after = (await probeHandle(targetHandle)).snapshot;
      item.status = item.strategy === "skip" ? "skipped" : "done";
      item.message =
        item.relation === "aligned" ? "Already aligned with the source" : "Skipped by strategy";
      return;
    }

    // Dirty resolution (before mutation).
    const dirty = countsAreDirty(fresh.counts);
    let stashIndex: number | null = null;
    let wipSha: string | null = null;
    if (dirty) {
      if (item.dirtyMode === "abort") {
        item.status = "blocked";
        item.message = "Dirty target skipped (dirty mode: abort)";
        return;
      }
      if (item.dirtyMode === "commit-preserve") {
        wipSha = await commitPreserve(item, targetHandle, fresh);
        item.wipSha = wipSha ?? undefined;
      } else {
        stashIndex = await stashDirty(item, targetHandle);
      }
    }

    // Mutation.
    const beforeHead = fresh.head;
    await mutate(item, targetHandle, {
      sourceHead: sourceHead!,
      sourceBranch,
      beforeHead,
      mergeBase: (await mergeBaseOf(targetHandle, beforeHead ?? "", sourceHead!)) ?? null,
    });

    // Post-mutation facets.
    await applyFacets(item, targetHandle, sourceHead!, sourceBranch);

    // Stash reapply / WIP cherry-pick back.
    if (stashIndex !== null && item.dirtyMode === "stash-reapply") {
      await reapplyStash(item, targetHandle, stashIndex);
      if (item.status === "needs-attention") return;
    }
    if (wipSha && item.dirtyMode === "commit-preserve" && item.dirtyOptions.cherryPickBack) {
      const result = await step(item, "execute", "Cherry-pick preserved WIP back", () =>
        targetHandle.invoke<MergeResult>("cherry_pick", {
          repo_id: targetHandle.repoId,
          shas: [wipSha],
        }),
      );
      if (result.outcome === "conflicted") {
        item.status = "needs-attention";
        item.message = "WIP cherry-pick conflicted — resolve, then cherry-pick from the preservation branch";
        return;
      }
    }

    // Verify.
    const { snapshot: after } = await probeHandle(targetHandle);
    item.after = after;
    const failures = await verifyItem(item, targetHandle, after, sourceHead, sourceBranch);
    item.verifyFailures = failures;
    if (failures.length > 0) {
      item.status = "verify-failed";
      item.message = `Verify failed: ${failures.join("; ")}`;
      return;
    }
    item.status = "done";
    item.message = `Aligned: ${after.branch ?? "detached"} @ ${after.head ? shortSha(after.head) : "—"}`;
  };

  const fetchTarget = async (item: PlanItem, handle: LaneHandle): Promise<void> => {
    let remotes: RemoteInfo[] = [];
    try {
      remotes = await handle.invoke<RemoteInfo[]>("remotes", { repo_id: handle.repoId });
    } catch {
      remotes = [];
    }
    const remote = remoteNameOf(remotes);
    if (!remote) return;
    await step(item, "fetch", `Fetch ${remote}`, async () => {
      await handle.invoke("fetch", {
        repo_id: handle.repoId,
        options: { remote, prune: true, refs: [], depth: null },
      });
    });
  };

  const resolveRemoteSource = async (
    item: PlanItem,
    handle: LaneHandle,
  ): Promise<{ head: string | null; branch: string | null }> => {
    const { snapshot } = await probeHandle(handle);
    if (!snapshot.branch) return { head: snapshot.head, branch: null };
    const remotes = await handle.invoke<RemoteInfo[]>("remotes", { repo_id: handle.repoId });
    const remote = remoteNameOf(remotes);
    if (!remote) return { head: snapshot.head, branch: snapshot.branch };
    const refs = await refsOf(handle);
    const upstreamRef = refs[`refs/remotes/${remote}/${snapshot.branch}`];
    return { head: upstreamRef ?? snapshot.head, branch: snapshot.branch };
  };

  const stashDirty = async (item: PlanItem, handle: LaneHandle): Promise<number> => {
    const message = `mygitui-align ${plan.runId} ${item.repositoryName} @${item.target.label}`;
    await step(item, "dirty", "Stash dirty worktree", async () => {
      await handle.invoke("stash_push", {
        repo_id: handle.repoId,
        message,
        keep_index: false,
        include_untracked: item.dirtyOptions.includeUntracked,
      });
    });
    const list = await handle.invoke<StashInfo[]>("stash_list", { repo_id: handle.repoId });
    const found = list.find((s) => s.message === message) ?? list[0];
    const index = found?.index ?? 0;
    item.stashRef = `stash@{${index}}`;
    item.stashSha = found?.sha;
    item.stashKept = true;
    if (item.dirtyOptions.archiveDirty) {
      const archivePath = `${plan.settings.secureBundleDir}/${plan.runId}/${slugifyLabel(item.repositoryName)}-dirty.zip`;
      try {
        const archived = await step(item, "dirty", "Archive stashed worktree", () =>
          deps.archiveDirty(handle, archivePath),
        );
        item.artifacts.push(archived);
      } catch {
        // The stash itself is the safety net; archive failure is recorded
        // in the step log by `step` and does not block alignment.
      }
    }
    return index;
  };

  const reapplyStash = async (item: PlanItem, handle: LaneHandle, index: number): Promise<void> => {
    try {
      await step(item, "dirty", `Reapply ${item.stashRef ?? "stash"}`, async () => {
        // Resolve by sha at apply time: facet stash transfers prepend
        // entries (stash_store), invalidating the index captured when
        // the dirty worktree was stashed — popping the stale index would
        // apply+drop the TRANSFERRED stash instead (QA-ALIGN-17).
        const resolved = await resolveStashIndex(handle, item, index);
        await handle.invoke("stash_apply", {
          repo_id: handle.repoId,
          index: resolved,
          pop: true,
        });
      });
      item.stashKept = false;
    } catch {
      item.status = "needs-attention";
      item.message =
        "Stash reapply conflicted — the stash is kept; resolve the conflicts or restore from the stash";
      item.steps.push({
        phase: "dirty",
        action: "Stash kept after conflicted reapply",
        startedAt: deps.now(),
        endedAt: deps.now(),
        outcome: "info",
        detail: item.stashRef,
      });
    }
  };

  /**
   * Best-effort in-item restore after a failed execution (spec §10):
   * only when the worktree is clean (no conflicts/dirty) — reset HEAD to
   * the recorded pre-run oid when it moved, and pop the alignment stash
   * this run created. Dirty/conflicted targets are left untouched (the
   * report's manual Roll back / stash restore actions apply there).
   */
  const restoreAfterFailure = async (item: PlanItem): Promise<void> => {
    if (!item.before?.head) return;
    const needsStash = item.stashKept && !!item.stashRef;
    let handle: LaneHandle | null = null;
    try {
      handle = await deps.open(item.target);
      const snapshot = await snapshotOfHandle(handle);
      if (snapshot.counts.conflicts > 0 || countsAreDirty(snapshot.counts)) return;
      const headMoved = snapshot.head !== item.before.head;
      if (!headMoved && !needsStash) return;
      const h = handle;
      const beforeHead = item.before.head;
      await step(item, "rollback", "Restore pre-run state after failure", async () => {
        if (headMoved) {
          await h.invoke("reset", { repo_id: h.repoId, kind: "hard", to: beforeHead });
        }
        if (needsStash) {
          const fallback =
            Number(item.stashRef!.replace("stash@{", "").replace("}", "")) || 0;
          const index = await resolveStashIndex(h, item, fallback);
          await h.invoke("stash_apply", { repo_id: h.repoId, index, pop: true });
          item.stashKept = false;
        }
      });
      item.message = `${item.message} (pre-run state restored)`;
    } catch {
      // `step` already recorded the failure; the original item failure
      // stands and the Safety bundle remains the recovery path.
    } finally {
      await handle?.close().catch(() => undefined);
    }
  };

  const commitPreserve = async (
    item: PlanItem,
    handle: LaneHandle,
    fresh: CheckoutSnapshot,
  ): Promise<string | null> => {
    const preserveName = `mygitui-preserve/${plan.runId}/${slugifyLabel(item.target.label)}`;
    if (fresh.head) {
      await step(item, "dirty", `Create preservation branch ${preserveName}`, async () => {
        await handle.invoke("branch_create", {
          repo_id: handle.repoId,
          name: preserveName,
          checkout: false,
          from: fresh.head,
        });
      });
      item.preservationBranch = preserveName;
    }
    const message =
      plan.settings.wipCommitMessage.trim() ||
      `mygitui: pre-alignment wip ${plan.runId}`;
    const sha = await step(item, "dirty", "Commit dirty worktree (preserve)", async () => {
      await handle.invoke("stage_all", { repo_id: handle.repoId, unstage: false });
      return handle.invoke<string>("commit", {
        repo_id: handle.repoId,
        options: {
          message,
          amend: false,
          no_verify: false,
          allow_empty: false,
          author: null,
          signoff: false,
          paths: null,
        },
      });
    });
    return sha;
  };

  const ensureBranch = async (
    item: PlanItem,
    handle: LaneHandle,
    sourceBranch: string | null,
    sourceHead: string,
  ): Promise<boolean> => {
    // Returns true when the branch was just created at the source oid.
    if (!item.facets.branch || !sourceBranch) return false;
    const { snapshot } = await probeHandle(handle);
    if (snapshot.branch === sourceBranch) return false;
    const branches = await handle.invoke<BranchInfo[]>("branches", { repo_id: handle.repoId });
    if (branches.some((b) => b.name === sourceBranch)) {
      await step(item, "execute", `Switch to ${sourceBranch}`, async () => {
        await handle.invoke("branch_switch", {
          repo_id: handle.repoId,
          name: sourceBranch,
          force: false,
        });
      });
      return false;
    }
    await step(item, "execute", `Create branch ${sourceBranch} at source`, async () => {
      await handle.invoke("branch_create", {
        repo_id: handle.repoId,
        name: sourceBranch,
        checkout: true,
        from: sourceHead,
      });
    });
    return true;
  };

  const mutate = async (
    item: PlanItem,
    handle: LaneHandle,
    args: { sourceHead: string; sourceBranch: string | null; beforeHead: string | null; mergeBase: string | null },
  ): Promise<void> => {
    const { sourceHead, sourceBranch, beforeHead } = args;
    const preserve = async (): Promise<void> => {
      if (!item.facets.preserveOnReset || !beforeHead) return;
      const name = `mygitui-preserve/${plan.runId}/${slugifyLabel(item.target.label)}`;
      const branches = await handle.invoke<BranchInfo[]>("branches", { repo_id: handle.repoId });
      if (!branches.some((b) => b.name === name)) {
        await step(item, "execute", `Preservation branch ${name}`, async () => {
          await handle.invoke("branch_create", {
            repo_id: handle.repoId,
            name,
            checkout: false,
            from: beforeHead,
          });
        });
        item.preservationBranch = name;
      }
    };

    if (item.facets.detachInstead) {
      await step(item, "execute", `Detach at ${shortSha(sourceHead)}`, async () => {
        await handle.invoke("commit_checkout", { repo_id: handle.repoId, sha: sourceHead });
      });
      return;
    }

    switch (item.strategy) {
      case "ff": {
        const created = await ensureBranch(item, handle, sourceBranch, sourceHead);
        if (created) return;
        const { snapshot } = await probeHandle(handle);
        if (snapshot.head === sourceHead) return;
        await step(item, "execute", "Fast-forward to source HEAD", async () => {
          const result = await handle.invoke<MergeResult>("merge_branch", {
            repo_id: handle.repoId,
            ref_name: sourceHead,
            opts: { no_ff: false, squash: false, no_commit: false, favor: "none", ff_only: true, message: null },
          });
          if (result.outcome !== "fast_forward" && result.outcome !== "up_to_date") {
            throw new Error(`fast-forward not possible (outcome: ${result.outcome})`);
          }
        });
        return;
      }
      case "reset-hard": {
        await preserve();
        await ensureBranch(item, handle, sourceBranch, sourceHead);
        await step(item, "execute", `Reset --hard to ${shortSha(sourceHead)}`, async () => {
          await handle.invoke("reset", { repo_id: handle.repoId, kind: "hard", to: sourceHead });
        });
        return;
      }
      case "reset-soft": {
        await preserve();
        await ensureBranch(item, handle, sourceBranch, sourceHead);
        await step(item, "execute", `Reset --soft to ${shortSha(sourceHead)}`, async () => {
          await handle.invoke("reset", { repo_id: handle.repoId, kind: "soft", to: sourceHead });
        });
        return;
      }
      case "merge": {
        const result = await step(item, "execute", "Merge source HEAD", () =>
          handle.invoke<MergeResult>("merge_branch", {
            repo_id: handle.repoId,
            ref_name: sourceHead,
            opts: { no_ff: false, squash: false, no_commit: false, favor: "none", ff_only: false, message: null },
          }),
        );
        if (result.outcome === "conflicted") {
          item.status = "needs-attention";
          item.message = "Merge conflicted — resolve it in the repository, then re-run verification";
          throw new Error("merge conflicted");
        }
        await alignBranchAfterRewrite(item, handle, sourceBranch);
        return;
      }
      case "rebase": {
        if (!beforeHead || !args.mergeBase) throw new Error("rebase needs a merge base");
        const commits = await handle.logRange(args.mergeBase, beforeHead);
        if (commits.length === 0) throw new Error("no target-only commits to rebase");
        const state = await step(item, "execute", "Rebase onto source HEAD", () =>
          handle.invoke<Record<string, unknown>>("rebase_start", {
            repo_id: handle.repoId,
            plan: commits.map((sha) => ({ sha, action: "pick", new_message: null })),
            onto: sourceHead,
          }),
        );
        if (state?.paused_for_conflict === true || state?.paused === true) {
          item.status = "needs-attention";
          item.message = "Rebase paused on conflict — resolve it in the repository";
          throw new Error("rebase paused");
        }
        await alignBranchAfterRewrite(item, handle, sourceBranch);
        return;
      }
      case "skip":
        return;
    }
  };

  const alignBranchAfterRewrite = async (
    item: PlanItem,
    handle: LaneHandle,
    sourceBranch: string | null,
  ): Promise<void> => {
    if (!item.facets.branch || !sourceBranch || item.facets.detachInstead) return;
    const { snapshot } = await probeHandle(handle);
    if (snapshot.branch === sourceBranch || !snapshot.head) return;
    const branches = await handle.invoke<BranchInfo[]>("branches", { repo_id: handle.repoId });
    if (branches.some((b) => b.name === sourceBranch)) {
      await step(item, "execute", `Switch to ${sourceBranch} at rewritten tip`, async () => {
        await handle.invoke("branch_switch", {
          repo_id: handle.repoId,
          name: sourceBranch,
          force: false,
        });
        await handle.invoke("reset", {
          repo_id: handle.repoId,
          kind: "hard",
          to: snapshot.head,
        });
      });
    } else {
      await step(item, "execute", `Create ${sourceBranch} at rewritten tip`, async () => {
        await handle.invoke("branch_create", {
          repo_id: handle.repoId,
          name: sourceBranch,
          checkout: true,
          from: snapshot.head,
        });
      });
    }
  };

  const applyFacets = async (
    item: PlanItem,
    handle: LaneHandle,
    sourceHead: string,
    sourceBranch: string | null,
  ): Promise<void> => {
    const facets = item.facets;
    if (facets.submodules) {
      try {
        const subs = await handle.invoke<SubmoduleInfo[]>("submodules", { repo_id: handle.repoId });
        for (const sub of subs) {
          await step(item, "facets", `Update submodule ${sub.path}`, async () => {
            await handle.invoke("submodule_update", {
              repo_id: handle.repoId,
              path: sub.path,
              init: true,
              recursive: true,
            });
          });
        }
        if (facets.submoduleSourceHeads && item.source) {
          const src = await getHandle(item.source);
          const srcSubs = await src.invoke<SubmoduleInfo[]>("submodules", { repo_id: src.repoId });
          const srcByPath = new Map(srcSubs.map((s) => [s.path, s.head_sha]));
          for (const sub of subs) {
            const wanted = srcByPath.get(sub.path);
            if (wanted && wanted !== sub.head_sha) {
              try {
                await step(item, "facets", `Checkout source HEAD in submodule ${sub.path}`, async () => {
                  await handle.invoke("submodule_checkout", {
                    repo_id: handle.repoId,
                    path: sub.path,
                    sha: wanted,
                  });
                });
              } catch {
                // step() already recorded the failure; keep going so one
                // submodule cannot block the rest of the item.
              }
            }
          }
        }
      } catch (err) {
        item.steps.push({
          phase: "facets",
          action: "Submodule update",
          startedAt: deps.now(),
          endedAt: deps.now(),
          outcome: "failed",
          detail: describeError(err),
        });
      }
    }
    if (facets.otherBranches && item.source) {
      try {
        const src = await getHandle(item.source);
        const srcBranches = await src.invoke<BranchInfo[]>("branches", { repo_id: src.repoId });
        const tgtBranches = await handle.invoke<BranchInfo[]>("branches", { repo_id: handle.repoId });
        const tgtByName = new Map(tgtBranches.map((b) => [b.name, b]));
        const { snapshot: currentSnap } = await probeHandle(handle);
        for (const b of srcBranches) {
          if (b.name.startsWith("mygitui-preserve/")) continue;
          const existing = tgtByName.get(b.name);
          if (!existing) {
            await handle.invoke("branch_create", {
              repo_id: handle.repoId,
              name: b.name,
              checkout: false,
              from: b.sha,
            });
            item.steps.push({
              phase: "facets",
              action: `Created local branch ${b.name}`,
              startedAt: deps.now(),
              endedAt: deps.now(),
              outcome: "ok",
            });
            continue;
          }
          if (existing.sha === b.sha || existing.name === currentSnap.branch) {
            continue;
          }
          // Existing non-current branch: fast-forward its ref only, via
          // update-ref with an old-oid guard (never moves a diverged ref,
          // and git itself refuses branches checked out in worktrees).
          const base = await mergeBaseOf(handle, existing.sha, b.sha);
          if (base === existing.sha) {
            try {
              await handle.invoke("repo_update_ref", {
                repo_id: handle.repoId,
                refname: `refs/heads/${b.name}`,
                new_oid: b.sha,
                old_oid: existing.sha,
              });
              item.steps.push({
                phase: "facets",
                action: `Fast-forwarded local branch ${b.name}`,
                startedAt: deps.now(),
                endedAt: deps.now(),
                outcome: "ok",
              });
            } catch (err) {
              item.steps.push({
                phase: "facets",
                action: `Fast-forward local branch ${b.name}`,
                startedAt: deps.now(),
                endedAt: deps.now(),
                outcome: "failed",
                detail: describeError(err),
              });
            }
          } else {
            item.steps.push({
              phase: "facets",
              action: `Local branch ${b.name} diverged — left untouched`,
              startedAt: deps.now(),
              endedAt: deps.now(),
              outcome: "skipped",
              detail: "only fast-forward branch updates are applied",
            });
          }
        }
        if (facets.otherBranchesDelete) {
          const srcNames = new Set(srcBranches.map((b) => b.name));
          const { snapshot } = await probeHandle(handle);
          for (const b of tgtBranches) {
            if (srcNames.has(b.name) || b.name === snapshot.branch || b.name === sourceBranch) continue;
            if (b.name.startsWith("mygitui-preserve/")) continue;
            await handle.invoke("branch_delete", {
              repo_id: handle.repoId,
              name: b.name,
              force: true,
            });
            item.steps.push({
              phase: "facets",
              action: `Deleted target-only branch ${b.name}`,
              startedAt: deps.now(),
              endedAt: deps.now(),
              outcome: "ok",
            });
          }
        }
      } catch (err) {
        item.steps.push({
          phase: "facets",
          action: "Other local branches",
          startedAt: deps.now(),
          endedAt: deps.now(),
          outcome: "failed",
          detail: describeError(err),
        });
      }
    }
    if (facets.remotesAdd && item.source) {
      try {
        const src = await getHandle(item.source);
        const srcRemotes = await src.invoke<RemoteInfo[]>("remotes", { repo_id: src.repoId });
        const tgtRemotes = await handle.invoke<RemoteInfo[]>("remotes", { repo_id: handle.repoId });
        const tgtByName = new Map(tgtRemotes.map((r) => [r.name, r]));
        for (const r of srcRemotes) {
          const existing = tgtByName.get(r.name);
          if (!existing) {
            await handle.invoke("remote_add", { repo_id: handle.repoId, name: r.name, url: r.url });
          } else if (facets.remotesOverwrite && existing.url !== r.url) {
            await handle.invoke("remote_set_url", {
              repo_id: handle.repoId,
              name: r.name,
              url: r.url,
              push: false,
            });
          }
        }
      } catch (err) {
        item.steps.push({
          phase: "facets",
          action: "Remotes config",
          startedAt: deps.now(),
          endedAt: deps.now(),
          outcome: "failed",
          detail: describeError(err),
        });
      }
    }
    if (facets.tagsAlign && item.source) {
      const src = await getHandle(item.source);
      await syncTags(item, src, handle, { deleteExtra: facets.tagsDelete });
    }
    if (facets.envRelay && item.source) {
      const src = await getHandle(item.source);
      try {
        const { relayed, skipped } = await step(item, "facets", "Relay ignored env files", () =>
          deps.relayEnv(src, handle, facets.envOverwrite),
        );
        item.steps[item.steps.length - 1]!.detail =
          `relayed ${relayed.length}${skipped.length ? `, skipped ${skipped.length}` : ""}`;
      } catch (err) {
        item.steps.push({
          phase: "facets",
          action: "Relay ignored env files",
          startedAt: deps.now(),
          endedAt: deps.now(),
          outcome: "failed",
          detail: describeError(err),
        });
      }
    }
    if (facets.transferSourceStashes && item.source) {
      await transferSourceStashes(item, handle);
    }
    void sourceHead;
  };

  const syncTags = async (
    item: PlanItem,
    sourceHandle: LaneHandle,
    targetHandle: LaneHandle,
    opts: { deleteExtra?: boolean } = {},
  ): Promise<void> => {
    const srcTags = await sourceHandle.invoke<TagInfo[]>("tag_list", { repo_id: sourceHandle.repoId });
    const tgtTags = await targetHandle.invoke<TagInfo[]>("tag_list", { repo_id: targetHandle.repoId });
    const tgtNames = new Set(tgtTags.map((t) => t.name));
    const missing = srcTags.filter((t) => !tgtNames.has(t.name));
    if (missing.length > 0) {
      // Tags reach the target through its remote: source pushes (done in
      // group preparation when tagsAlign is on), target fetches.
      await fetchTarget(item, targetHandle);
      const after = await targetHandle.invoke<TagInfo[]>("tag_list", { repo_id: targetHandle.repoId });
      const afterNames = new Set(after.map((t) => t.name));
      const still = missing.filter((t) => !afterNames.has(t.name));
      if (still.length > 0) {
        item.steps.push({
          phase: "facets",
          action: `Tags not on target remote: ${still.map((t) => t.name).join(", ")}`,
          startedAt: deps.now(),
          endedAt: deps.now(),
          outcome: "skipped",
          detail: "push the source to its remote (Push source facet) so the target can fetch them",
        });
      }
    }
    if (opts.deleteExtra) {
      const srcNames = new Set(srcTags.map((t) => t.name));
      for (const t of tgtTags) {
        if (srcNames.has(t.name)) continue;
        await targetHandle.invoke("tag_delete", { repo_id: targetHandle.repoId, name: t.name });
      }
    }
  };

  const transferSourceStashes = async (item: PlanItem, targetHandle: LaneHandle): Promise<void> => {
    if (!item.source) return;
    const src = await getHandle(item.source);
    const stashes = await src.invoke<StashInfo[]>("stash_list", { repo_id: src.repoId });
    if (stashes.length === 0) return;
    const transferPath = `${plan.settings.secureBundleDir}/${plan.runId}/${slugifyLabel(item.repositoryName)}-stashes.bundle`;
    await step(item, "facets", `Transfer ${stashes.length} source stash entr${stashes.length === 1 ? "y" : "ies"}`, async () => {
      // Stash commits have no stable ref `git bundle create` accepts
      // (bare shas refuse as empty — QA-ALIGN-6), so park each on a
      // temporary source branch, bundle those refs, fetch them into the
      // alignment namespace on the target, then delete the temp branches.
      const tempBranch = (index: number): string =>
        `mygitui-align-${plan.runId}-stash-${index}`;
      const createdBranches: string[] = [];
      try {
        for (const s of stashes) {
          await src.invoke("branch_create", {
            repo_id: src.repoId,
            name: tempBranch(s.index),
            checkout: false,
            from: s.sha,
          });
          createdBranches.push(tempBranch(s.index));
        }
        const created = await deps.bundle(src, {
          clientPath: transferPath,
          refs: createdBranches.map((b) => `refs/heads/${b}`),
          all: false,
        });
        item.artifacts.push(created.path);
        await deps.relayBundleToTarget(
          targetHandle,
          created.path,
          stashes.map(
            (s) =>
              `refs/heads/${tempBranch(s.index)}:refs/mygitui-align/${plan.runId}/stash-${s.index}`,
          ),
        );
      } finally {
        for (const name of createdBranches) {
          await src
            .invoke("branch_delete", { repo_id: src.repoId, name, force: true })
            .catch(() => undefined);
        }
      }
      // Stored as named stash entries on the target (never applied).
      for (const s of stashes) {
        await targetHandle.invoke("stash_store", {
          repo_id: targetHandle.repoId,
          sha: s.sha,
          message: `mygitui-align ${plan.runId} source-stash-${s.index}: ${s.message}`,
        });
      }
    });
  };

  const verifyItem = async (
    item: PlanItem,
    handle: LaneHandle,
    after: CheckoutSnapshot,
    sourceHead: string | null,
    sourceBranch: string | null,
  ): Promise<string[]> => {
    const failures: string[] = [];
    if (item.facets.head && sourceHead && after.head) {
      if (item.strategy === "merge" || item.strategy === "rebase") {
        const base = await mergeBaseOf(handle, after.head, sourceHead);
        if (base !== sourceHead) failures.push("source HEAD is not an ancestor of the result");
      } else if (after.head !== sourceHead) {
        failures.push(`HEAD ${shortSha(after.head)} != source ${shortSha(sourceHead)}`);
      }
    }
    if (item.facets.branch && !item.facets.detachInstead && sourceBranch) {
      if (after.detached || after.branch !== sourceBranch) {
        failures.push(`branch ${after.branch ?? "(detached)"} != source ${sourceBranch}`);
      }
    }
    if (item.facets.submodules && item.facets.submoduleSourceHeads && item.source) {
      try {
        const src = await getHandle(item.source);
        const srcSubs = await src.invoke<SubmoduleInfo[]>("submodules", { repo_id: src.repoId });
        const tgtSubs = await handle.invoke<SubmoduleInfo[]>("submodules", { repo_id: handle.repoId });
        const tgtByPath = new Map(tgtSubs.map((s) => [s.path, s]));
        for (const s of srcSubs) {
          if (!s.head_sha) continue;
          if (tgtByPath.get(s.path)?.head_sha !== s.head_sha) {
            failures.push(`submodule ${s.path} HEAD != source`);
          }
        }
      } catch (err) {
        failures.push(`submodule verify failed: ${describeError(err)}`);
      }
    }
    return failures;
  };

  const executeFleetStash = async (
    item: PlanItem,
    handle: LaneHandle,
    fresh: CheckoutSnapshot,
  ): Promise<void> => {
    const op = plan.settings.stashOp;
    if (op === "stash-all") {
      if (!countsAreDirty(fresh.counts)) {
        item.after = fresh;
        item.status = "skipped";
        item.message = "Nothing to stash (clean worktree)";
        return;
      }
      if (item.bundle) {
        const result = await step(item, "safety", "Create Safety bundle", () =>
          deps.bundle(handle, { clientPath: bundleClientPath(plan, item), refs: [], all: true }),
        );
        item.bundlePath = result.path;
        item.bundleVerified = result.verified;
        item.artifacts.push(result.path);
      }
      await stashDirty(item, handle);
      item.after = (await probeHandle(handle)).snapshot;
      item.status = "done";
      item.message = `Stashed as ${item.stashRef ?? "stash"} (kept)`;
      return;
    }
    const index = plan.settings.stashIndex;
    if (op === "drop" && item.bundle) {
      const result = await step(item, "safety", "Create Safety bundle (pre-drop)", () =>
        deps.bundle(handle, { clientPath: bundleClientPath(plan, item), refs: [], all: true }),
      );
      item.bundlePath = result.path;
      item.bundleVerified = result.verified;
      item.artifacts.push(result.path);
    }
    await step(item, "execute", `Stash ${op} @${index}`, async () => {
      if (op === "apply") {
        await handle.invoke("stash_apply", { repo_id: handle.repoId, index, pop: false });
      } else if (op === "pop") {
        await handle.invoke("stash_apply", { repo_id: handle.repoId, index, pop: true });
      } else {
        await handle.invoke("stash_drop", { repo_id: handle.repoId, index });
      }
    });
    item.after = (await probeHandle(handle)).snapshot;
    item.status = "done";
    item.message = `Stash ${op} done @${index}`;
  };

  const executeBranchOps = async (
    item: PlanItem,
    handle: LaneHandle,
    fresh: CheckoutSnapshot,
  ): Promise<void> => {
    const name = plan.settings.branchName.trim();
    if (!name) throw new Error("branch name is required");
    if (item.bundle) {
      const result = await step(item, "safety", "Create Safety bundle", () =>
        deps.bundle(handle, { clientPath: bundleClientPath(plan, item), refs: [], all: true }),
      );
      item.bundlePath = result.path;
      item.bundleVerified = result.verified;
      item.artifacts.push(result.path);
    }
    if (countsAreDirty(fresh.counts)) {
      if (item.dirtyMode === "abort") {
        item.status = "blocked";
        item.message = "Dirty target skipped (dirty mode: abort)";
        return;
      }
      if (item.dirtyMode === "commit-preserve") {
        await commitPreserve(item, handle, fresh);
      } else {
        await stashDirty(item, handle);
      }
    }
    const branches = await handle.invoke<BranchInfo[]>("branches", { repo_id: handle.repoId });
    if (branches.some((b) => b.name === name)) {
      await step(item, "execute", `Switch to ${name}`, async () => {
        await handle.invoke("branch_switch", { repo_id: handle.repoId, name, force: false });
      });
    } else {
      const from = item.sourceProbe?.snapshot?.head ?? fresh.head ?? undefined;
      await step(item, "execute", `Create and switch to ${name}`, async () => {
        await handle.invoke("branch_create", {
          repo_id: handle.repoId,
          name,
          checkout: true,
          ...(from ? { from } : {}),
        });
      });
    }
    if (item.dirtyMode === "stash-reapply" && item.stashRef) {
      const index = Number(item.stashRef.replace("stash@{", "").replace("}", "")) || 0;
      const handle2 = handle;
      await reapplyStash(item, handle2, index);
      if (item.status === "needs-attention") return;
    }
    item.after = (await probeHandle(handle)).snapshot;
    item.status = "done";
    item.message = `On branch ${name}`;
  };

  const executeCloneMissing = async (item: PlanItem, _handle: LaneHandle): Promise<void> => {
    if (!item.source) throw new Error("clone-missing needs a Source Checkout");
    const sourceHandle = await getHandle(item.source);
    const remotes = await sourceHandle.invoke<RemoteInfo[]>("remotes", { repo_id: sourceHandle.repoId });
    const url = (remotes.find((r) => r.name === "origin") ?? remotes[0])?.url;
    if (!url) throw new Error("Source Checkout has no remote URL to clone from");
    const destination = plan.settings.cloneDestinations[item.target.root] ?? item.target.path;
    const result = await step(item, "execute", `Clone into ${destination}`, () =>
      deps.cloneMissing(sourceHandle, item.target, {
        url,
        destination,
        repositoryKey: item.repositoryKey,
      }),
    );
    item.artifacts.push(result.path);
    item.after = item.before;
    item.status = "done";
    item.message = `Cloned to ${result.path}`;
    // Alignment of the fresh clone is a follow-up align run (the clone lands
    // at the remote tip); cloneThenAlign records the intent in the audit.
    if (plan.settings.cloneThenAlign) {
      item.steps.push({
        phase: "execute",
        action: "Align fresh clone",
        startedAt: deps.now(),
        endedAt: deps.now(),
        outcome: "info",
        detail: "run Align to Source Checkout on the new Checkout to converge it exactly",
      });
    }
  };

  const bundleClientPath = (p: AlignmentPlan, item: PlanItem): string => {
    const dir = p.settings.secureBundleDir.replace(/\/+$/, "");
    return `${dir}/${p.runId}/${slugifyLabel(item.repositoryName)}@${slugifyLabel(item.target.label)}.bundle`;
  };

  // -- runner -------------------------------------------------------------------
  const promise = (async (): Promise<AlignmentAuditRecord> => {
    const runnable = plan.items.filter((i) => i.selected && i.status !== "blocked");
    const concurrency = plan.settings.sequential
      ? 1
      : Math.min(Math.max(1, plan.settings.concurrency), Math.max(1, runnable.length));
    let cursor = 0;
    let stopped = false;
    const worker = async (): Promise<void> => {
      for (;;) {
        if (cancelled || stopped) return;
        await waitIfPaused();
        if (cancelled || stopped) return;
        const item = runnable[cursor++];
        if (!item) return;
        await executeItem(item);
        if (plan.settings.stopOnFailure && (item.status === "failed" || item.status === "verify-failed")) {
          stopped = true;
          for (const rest of runnable.slice(cursor)) {
            if (rest.status === "queued") {
              rest.status = "skipped";
              rest.message = "Skipped (stop on first failure)";
              emit(rest);
            }
          }
          return;
        }
      }
    };
    await Promise.all(Array.from({ length: concurrency }, worker));
    for (const item of plan.items) {
      if (item.status === "queued" || item.status === "running") {
        item.status = "cancelled";
        item.message = cancelled ? "Cancelled" : item.message;
        emit(item);
      }
    }
    for (const handle of handles.values()) {
      await handle.close().catch(() => {});
    }
    handles.clear();
    const finishedAt = deps.now();
    return {
      schema: 1,
      runId: plan.runId,
      mode: plan.mode,
      startedAt,
      finishedAt,
      confirmations: { ...plan.confirmations },
      limitations: plan.limitations ?? [],
      limitationsAcked: plan.limitationsAcked === true,
      settings: { ...plan.settings },
      items: plan.items.map((i) => ({
        id: i.id,
        repository: i.repositoryName,
        source: i.source ? `${i.source.label} (${i.source.root})` : null,
        target: `${i.target.label} (${i.target.root})`,
        strategy: i.strategy,
        dirtyMode: i.dirtyMode,
        facets: { ...i.facets },
        status: i.status,
        message: i.message,
        before: i.before,
        after: i.after,
        steps: i.steps.map((s) => ({ ...s })),
        bundlePath: i.bundlePath,
        bundleVerified: i.bundleVerified,
        stashRef: i.stashRef,
        stashKept: i.stashKept,
        preservationBranch: i.preservationBranch,
        artifacts: [...i.artifacts],
        verifyFailures: [...i.verifyFailures],
      })),
    };
  })();

  return {
    promise,
    cancel() {
      cancelled = true;
    },
    pause() {
      paused = true;
    },
    resume() {
      paused = false;
    },
  };
}

/**
 * Per-item rollback from the finished report: reset --hard to the recorded
 * pre-run HEAD (only when clean and still at the aligned state differs),
 * then restore a kept stash. Refuses when the worktree is dirty/conflicted
 * or the stash was already popped-and-dropped — the Safety bundle remains
 * the recovery path then.
 */
export async function rollbackItem(
  item: PlanItem,
  deps: AlignmentDeps,
): Promise<string> {
  if (!item.before?.head) return "No pre-run HEAD recorded — nothing to roll back to";
  const handle = await deps.open(item.target);
  try {
    const snapshot = await snapshotOfHandle(handle);
    if (snapshot.counts.conflicts > 0 || countsAreDirty(snapshot.counts)) {
      return "Worktree is dirty — resolve or restore the kept stash first";
    }
    if (snapshot.head === item.before.head && snapshot.branch === item.before.branch) {
      return "Already at the pre-run state";
    }
    await handle.invoke("reset", {
      repo_id: handle.repoId,
      kind: "hard",
      to: item.before.head,
    });
    if (item.before.branch && snapshot.branch !== item.before.branch) {
      const branches = await handle.invoke<BranchInfo[]>("branches", { repo_id: handle.repoId });
      if (branches.some((b) => b.name === item.before!.branch)) {
        await handle.invoke("branch_switch", {
          repo_id: handle.repoId,
          name: item.before.branch,
          force: false,
        });
        await handle.invoke("reset", {
          repo_id: handle.repoId,
          kind: "hard",
          to: item.before.head,
        });
      }
    }
    if (item.stashKept && item.stashRef) {
      const fallback = Number(item.stashRef.replace("stash@{", "").replace("}", "")) || 0;
      const index = await resolveStashIndex(handle, item, fallback);
      await handle.invoke("stash_apply", { repo_id: handle.repoId, index, pop: true });
      item.stashKept = false;
    }
    return `Rolled back to ${shortSha(item.before.head)}`;
  } finally {
    await handle.close().catch(() => {});
  }
}

/**
 * Re-resolves a kept alignment stash's CURRENT index by sha. Indices are
 * unstable across the run: facet transfers `stash_store` new entries at
 * the top of the stack, shifting every older entry down by one — popping
 * the index captured at stash time would apply+drop the wrong stash
 * (QA-ALIGN-17). Falls back to the captured index when the sha is unknown
 * or the lookup fails.
 */
async function resolveStashIndex(
  handle: LaneHandle,
  item: PlanItem,
  fallback: number,
): Promise<number> {
  if (!item.stashSha) return fallback;
  try {
    const list = await handle.invoke<StashInfo[]>("stash_list", {
      repo_id: handle.repoId,
    });
    const found = list.find((s) => s.sha === item.stashSha);
    return found ? found.index : fallback;
  } catch {
    return fallback;
  }
}

// Re-exported for the wizard/report surface.
export { shortSha };
