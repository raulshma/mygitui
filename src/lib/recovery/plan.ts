/**
 * Pure plan helpers: which offered steps can run in the current context,
 * and how retry overrides / per-action flags map onto the original command's
 * arguments. No IPC, no UI state — everything here is unit-testable.
 *
 * Argument shapes mirror `src/lib/ipc/client.ts` wrappers (the same objects
 * the wrappers pass to `call`), so a replay can go through the generic
 * `repoCommand(command, args)` lane unchanged.
 */

import type {
  RecoveryAction,
  RecoveryPlan,
  RecoveryStep,
  RetryOverrides,
} from "$lib/ipc/types";

/** What a failing call captured for replaying / targeting its recovery. */
export interface RecoveryContext {
  command: string;
  args?: Record<string, unknown>;
  repoId: string | null;
}

/** Capability flags derived from the context (and retained op logs). */
export interface ActionAvailability {
  /** The original command args were captured (replay steps possible). */
  hasArgs: boolean;
  /** The args name a repository id (repo-targeted steps possible). */
  hasRepo: boolean;
  /** The repo has retained op-log output to show. */
  hasLogs: boolean;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Repository id a command's args target, if any. */
export function repoIdFromArgs(
  args: Record<string, unknown> | undefined,
): string | null {
  return typeof args?.repo_id === "string" && args.repo_id !== ""
    ? args.repo_id
    : null;
}

function isReplayAction(action: RecoveryAction): boolean {
  if (typeof action === "string") {
    return action === "retry" || action === "retry_unsigned" || action === "retry_without_hooks";
  }
  return (
    "retry_with" in action ||
    "retry_after_stash" in action ||
    "fetch_and_retry" in action
  );
}

function isRepoAction(action: RecoveryAction): boolean {
  if (typeof action === "string") return action === "open_conflicts";
  if ("open_worktree" in action) return false;
  if ("open_section" in action) return action.open_section.section !== "output";
  return true;
}

/** Whether one step can be run in the given context. */
export function actionAvailable(
  action: RecoveryAction,
  availability: ActionAvailability,
): boolean {
  if (typeof action === "string") {
    if (
      action === "retry" ||
      action === "retry_unsigned" ||
      action === "retry_without_hooks"
    ) {
      return availability.hasArgs;
    }
    return availability.hasRepo;
  }
  if (isReplayAction(action) && !availability.hasArgs) return false;
  if ("open_section" in action && action.open_section.section === "output") {
    return availability.hasRepo && availability.hasLogs;
  }
  if (isRepoAction(action) && !availability.hasRepo) return false;
  return true;
}

/** The plan's steps filtered to the ones the UI can execute right now. */
export function availableActions(
  plan: RecoveryPlan,
  availability: ActionAvailability,
): RecoveryStep[] {
  return plan.actions.filter((step) =>
    actionAvailable(step.action, availability),
  );
}

/** Applies `RetryOverrides` to a copy of the original command args. */
export function commandWithOverrides(
  command: string,
  args: Record<string, unknown>,
  overrides: RetryOverrides,
): Record<string, unknown> {
  const next: Record<string, unknown> = { ...args };
  const patchNested = (
    key: "options" | "opts",
    patch: Record<string, unknown>,
  ): void => {
    const current = next[key];
    next[key] = isRecord(current) ? { ...current, ...patch } : { ...patch };
  };

  if (overrides.allow_empty !== undefined) {
    if (command === "commit") {
      patchNested("options", { allow_empty: overrides.allow_empty });
    } else {
      next.allow_empty = overrides.allow_empty;
    }
  }
  if (overrides.ff_only !== undefined) {
    if (command === "merge_branch") {
      patchNested("opts", { ff_only: overrides.ff_only });
    } else if (command === "pull") {
      patchNested("options", { ff_only: overrides.ff_only });
    } else {
      next.ff_only = overrides.ff_only;
    }
  }
  if (overrides.force !== undefined) {
    if (command === "branch_switch" || command === "worktree_remove") {
      next.force = overrides.force;
    } else if (isRecord(next.options) && "force" in next.options) {
      patchNested("options", { force: overrides.force });
    } else if (isRecord(next.opts) && "force" in next.opts) {
      patchNested("opts", { force: overrides.force });
    } else {
      next.force = overrides.force;
    }
  }
  return next;
}

/** Command+args for `RetryUnsigned`: disables signing for this one call. */
export function retryUnsignedTarget(
  command: string,
  args: Record<string, unknown>,
): { command: string; args: Record<string, unknown> } {
  if (command === "commit") {
    const options = isRecord(args.options) ? args.options : {};
    return { command, args: { ...args, options: { ...options, no_sign: true } } };
  }
  if (command === "tag_create_signed") {
    // Same argument names; the non-signing lane creates the tag unsigned.
    return { command: "tag_create", args: { ...args } };
  }
  return { command, args: { ...args } };
}

/** Command+args for `RetryWithoutHooks`: skips local hooks for this call. */
export function retryWithoutHooksTarget(
  command: string,
  args: Record<string, unknown>,
): { command: string; args: Record<string, unknown> } {
  if (command === "commit" || command === "push") {
    const options = isRecord(args.options) ? args.options : {};
    return {
      command,
      args: { ...args, options: { ...options, no_verify: true } },
    };
  }
  return { command, args: { ...args } };
}
