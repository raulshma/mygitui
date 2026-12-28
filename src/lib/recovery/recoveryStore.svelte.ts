/**
 * Global failure-recovery presenter (Svelte 5 runes).
 *
 * One failing IPC call carries a typed `RecoveryPlan` on its envelope
 * (`engine::failure` → `IpcErrorEnvelope.recovery`). `call()` captures the
 * failing command + args on the `IpcError` and notifies this store through
 * the registered listener:
 *
 *  - a failure toast (message-identical to the op store's, so the toast
 *    coalescer merges the two surfaces) carries the first useful steps;
 *  - "More…" (or clicking a destructive step) opens the single
 *    `RecoveryDialog`, which lists every applicable step, shows evidence,
 *    and requires confirmation for steps the backend marked destructive;
 *  - executing a step goes through `run.ts` (existing IPC wrappers only)
 *    and toasts the outcome.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */

import {
  setIpcFailureListener,
  type IpcError,
} from "$lib/ipc/client";
import type { RecoveryPlan, RecoveryStep } from "$lib/ipc/types";
import { kindLabel, opLogsFor } from "$lib/stores/ops.svelte";
import { openTab, tabStore } from "$lib/stores/tabs.svelte";
import { emitUiEvent } from "$lib/palette/events";
import { describeError } from "$lib/errors";
import { toast } from "$lib/toast";
import { actionLabel, commandKind, failureTitle } from "./labels";
import {
  availableActions,
  repoIdFromArgs,
  type RecoveryContext,
} from "./plan";
import {
  executeRecoveryAction,
  type RecoveryNavHooks,
  type RecoveryOutcome,
} from "./run";

/** One open recovery dialog's state. */
export interface RecoveryPrompt extends RecoveryContext {
  /** Plan with steps filtered to those executable in this context. */
  plan: RecoveryPlan;
  /** Short failure title for the dialog header. */
  title: string;
  /** The original failure's human message. */
  errorMessage: string;
}

/**
 * Toast line for a recoverable failure: byte-identical to the op store's
 * failure toast (`<Kind> failed: <message>`) so the coalescer merges the
 * two into one toast carrying the recovery actions.
 */
export function recoveryToastMessage(error: IpcError): string {
  return `${kindLabel(commandKind(error.command))} failed: ${error.message}`;
}

/** Builds the filtered prompt for a diagnosed failure (null = nothing to offer). */
export function buildRecoveryPrompt(error: IpcError): RecoveryPrompt | null {
  const plan = error.recovery;
  if (!plan) return null;
  const args = error.args;
  const repoId = repoIdFromArgs(args);
  const steps = availableActions(plan, {
    hasArgs: args !== undefined,
    hasRepo: repoId !== null,
    hasLogs: repoId !== null && opLogsFor(repoId) !== null,
  }).filter(({ action }) => {
    if (typeof action === "string") return true;
    return !("retry_after_stash" in action && error.command.startsWith("stash_"));
  });
  if (steps.length === 0) return null;
  return {
    command: error.command,
    args,
    repoId,
    plan: { ...plan, actions: steps },
    title: failureTitle(plan.kind),
    errorMessage: error.message,
  };
}

const recoveryHooks: RecoveryNavHooks = {
  openConflicts(repoId) {
    tabStore.setActive(repoId);
    emitUiEvent("open-conflicts", { repoId });
  },
  openPanel(repoId, panel) {
    tabStore.setActive(repoId);
    emitUiEvent("focus-panel", { panel, repoId });
  },
  openOutput(repoId) {
    tabStore.setActive(repoId);
    emitUiEvent("op-log-open", { repoId });
  },
  async openWorktree(path) {
    await openTab(path);
  },
};

export class RecoveryStore {
  /** Dialog currently shown; `null` = closed. */
  prompt: RecoveryPrompt | null = $state.raw(null);
  /** One recovery step is executing (buttons disabled). */
  running = $state(false);
  /** Last step failure, shown inside the dialog. */
  actionError: string | null = $state(null);
  /** Index of the step awaiting destructive confirmation in the dialog. */
  confirmIndex: number | null = $state(null);

  readonly #hooks: RecoveryNavHooks;

  constructor(hooks: RecoveryNavHooks = recoveryHooks) {
    this.#hooks = hooks;
  }

  /**
   * Presents a diagnosed failure: one error toast carrying the first two
   * steps (+ "More…" when there are more). Returns whether anything was
   * offered. Failures with no applicable steps are not toasted here (the
   * op store / caller keep handling them).
   */
  present(error: IpcError): boolean {
    const prompt = buildRecoveryPrompt(error);
    if (prompt === null) return false;
    const actions = prompt.plan.actions;
    const toastActions = actions.slice(0, 2).map((step, index) => ({
      label: actionLabel(step.action),
      run: () => {
        if (step.destructive) this.open(prompt, index);
        else if (typeof step.action === "object" &&
          ("set_identity" in step.action || "create_branch" in step.action)) {
          this.open(prompt);
        } else void this.execute(step, prompt);
      },
    }));
    if (actions.length > 2 || prompt.plan.evidence.length > 0) {
      toastActions.push({ label: "More…", run: () => this.open(prompt) });
    }
    toast(recoveryToastMessage(error), { kind: "error", actions: toastActions });
    return true;
  }

  /** Opens the full-plan dialog (optionally focused on a confirm step). */
  open(prompt: RecoveryPrompt, confirmIndex: number | null = null): void {
    this.actionError = null;
    this.confirmIndex = confirmIndex;
    this.prompt = prompt;
  }

  /** Closes the dialog (in-flight steps still finish and toast). */
  close(): void {
    this.prompt = null;
    this.confirmIndex = null;
    this.actionError = null;
  }

  requestConfirm(index: number): void {
    this.confirmIndex = index;
  }

  cancelConfirm(): void {
    this.confirmIndex = null;
  }

  /** Runs one step; a success closes the dialog and toasts its result. */
  async execute(step: RecoveryStep, prompt: RecoveryPrompt): Promise<void> {
    if (this.running) return;
    this.running = true;
    this.actionError = null;
    try {
      const outcome: RecoveryOutcome = await executeRecoveryAction(
        step.action,
        prompt,
        this.#hooks,
      );
      if (this.prompt === prompt) {
        this.prompt = null;
        this.confirmIndex = null;
      }
      if (outcome.message) {
        toast(outcome.message, { kind: "success" });
      }
    } catch (err) {
      const message = describeError(err);
      this.actionError = message;
      toast(`Recovery failed: ${message}`, { kind: "error" });
    } finally {
      this.running = false;
    }
  }
}

/** The application-wide recovery store. */
export const recoveryStore = new RecoveryStore();

let listenerInstalled = false;

/** Registers the global IPC failure listener (idempotent; app bootstrap). */
export function installRecoveryListener(): void {
  if (listenerInstalled) return;
  listenerInstalled = true;
  setIpcFailureListener((error) => {
    recoveryStore.present(error);
  });
}

/** Detaches the listener (tests). */
export function uninstallRecoveryListener(): void {
  if (!listenerInstalled) return;
  listenerInstalled = false;
  setIpcFailureListener(null);
}
