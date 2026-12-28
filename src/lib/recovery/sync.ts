import type { SyncSkipReason } from "$lib/git/sync";
import { emitUiEvent } from "$lib/palette/events";
import type { ToastOptions } from "$lib/toast";

/** Quick actions can stop before invoking Git, so there is no IPC error. */
export function syncRecovery(repoId: string, reason: SyncSkipReason): ToastOptions {
  return {
    kind: reason === "no-remote" ? "info" : "error",
    action: reason === "no-remote"
      ? {
          label: "Manage remotes",
          run: () => emitUiEvent("focus-panel", { repoId, panel: "remotes" }),
        }
      : {
          label: "Create branch",
          run: () => emitUiEvent("branch-switcher-open", { repoId, mode: "create" }),
        },
  };
}
