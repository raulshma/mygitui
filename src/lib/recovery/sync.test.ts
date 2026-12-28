import { expect, it, vi } from "vitest";
import { onUiEvent } from "$lib/palette/events";
import { syncRecovery } from "./sync";

it("targets the repository that skipped sync when opening remotes or creating a branch", () => {
  const focus = vi.fn();
  const create = vi.fn();
  const stopFocus = onUiEvent("focus-panel", focus);
  const stopCreate = onUiEvent("branch-switcher-open", create);
  try {
    syncRecovery("repo-a", "no-remote").action!.run();
    syncRecovery("repo-b", "no-branch").action!.run();
    expect(focus).toHaveBeenCalledWith({ repoId: "repo-a", panel: "remotes" });
    expect(create).toHaveBeenCalledWith({ repoId: "repo-b", mode: "create" });
  } finally {
    stopFocus();
    stopCreate();
  }
});
