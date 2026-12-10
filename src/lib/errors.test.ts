import { describe, expect, it } from "vitest";

import {
  describeError,
  describeGitError,
  isDivergedPullError,
  isDivergedPushError,
} from "./errors";

describe("diverged sync classification", () => {
  it("recognizes the backend's diverged-pull refusal, on strings and Errors", () => {
    const raw = "pull was not a fast-forward: the branches have diverged";
    expect(isDivergedPullError(raw)).toBe(true);
    expect(isDivergedPullError(new Error(raw))).toBe(true);
    expect(isDivergedPullError("Pull failed: " + raw)).toBe(true);
    expect(isDivergedPushError(raw)).toBe(false);
  });

  it("recognizes non-fast-forward push rejections (libgit2 and CLI phrasings)", () => {
    expect(
      isDivergedPushError(
        "push of `refs/heads/main` rejected: non-fast-forward",
      ),
    ).toBe(true);
    expect(
      isDivergedPushError("! [rejected] main -> main (non-fast-forward)"),
    ).toBe(true);
    expect(
      isDivergedPushError(
        "Updates were rejected because the remote contains work that you do not have locally",
      ),
    ).toBe(true);
    expect(
      isDivergedPullError("! [rejected] main -> main (non-fast-forward)"),
    ).toBe(false);
  });

  it("does not offer recovery for unrelated refusals", () => {
    // Protected-branch and hook refusals must never read as diverged:
    // a lease push would be wrong (and dangerous) there.
    expect(
      isDivergedPushError(
        "git CLI failed: ! [remote rejected] main -> main (protected branch)",
      ),
    ).toBe(false);
    expect(isDivergedPushError("pre-receive hook declined")).toBe(false);
    expect(isDivergedPullError("authentication failed")).toBe(false);
    expect(isDivergedPushError(new Error("boom"))).toBe(false);
  });
});

describe("describeError", () => {
  it("unwraps Error.message", () => {
    expect(describeError(new Error("boom"))).toBe("boom");
  });

  it("reads message off plain objects", () => {
    expect(describeError({ message: "obj fail" })).toBe("obj fail");
  });

  it("falls back to String()", () => {
    expect(describeError(42)).toBe("42");
  });
});

describe("describeGitError", () => {
  it("maps the server's current-branch refusal", () => {
    const raw =
      "push of `refs/heads/main` rejected: refusing to delete the current branch";
    expect(describeGitError(raw)).toBe(
      "The remote protects this branch (its default or currently checked-out branch) and refused to delete it.",
    );
  });

  it("maps protected-branch refusals", () => {
    expect(
      describeGitError(
        "remote: error: GH006: Protected branch update failed for refs/heads/main",
      ),
    ).toBe("The remote refuses this change — the branch is protected there.");
  });

  it("maps hook declines", () => {
    expect(describeGitError("pre-receive hook declined")).toBe(
      "A server-side hook on the remote refused this operation.",
    );
  });

  it("maps auth failures ahead of the generic permission bucket", () => {
    // libgit2 phrasing — contains "not allowed", but auth must win.
    expect(describeGitError("git error: authentication not allowed")).toBe(
      "Authentication with the remote failed — check your credentials and try again.",
    );
    // SSH phrasing — contains "permission denied", but auth must win.
    expect(describeGitError("permission denied (publickey)")).toBe(
      "Authentication with the remote failed — check your credentials and try again.",
    );
  });

  it("maps permission failures", () => {
    expect(describeGitError("403 Forbidden")).toBe(
      "You don't have permission to do this on the remote.",
    );
  });

  it("maps connectivity failures", () => {
    expect(describeGitError("failed to connect: No route to host")).toBe(
      "Could not reach the remote — check your connection and the remote's URL.",
    );
    expect(describeGitError("authentication timeout")).toBe(
      "Authentication with the remote failed — check your credentials and try again.",
    );
  });

  it("maps missing refs, naming the branch when a subject is given", () => {
    expect(
      describeGitError("remote ref does not exist", "feature"),
    ).toBe(
      "The branch feature no longer exists — it may already have been deleted.",
    );
    expect(describeGitError("not found")).toBe(
      "Not found — it may already have been deleted.",
    );
  });

  it("maps checked-out-in-worktree refusals", () => {
    expect(
      describeGitError(
        "git error: Cannot delete branch 'feature' checked out at '/tmp/wt'",
      ),
    ).toBe(
      "This branch is checked out in a worktree — switch away from it there first.",
    );
  });

  it("maps not-fully-merged refusals", () => {
    expect(
      describeGitError(
        "invalid path or ref: branch `feature` is not fully merged into HEAD; delete with force to bypass",
      ),
    ).toBe(
      "This branch has commits that would be lost — a force delete is needed (the app offers one after a preview).",
    );
  });

  it("maps diverged pull/push refusals ahead of the generic buckets", () => {
    // engine/netops.rs pull_impl ff-only refusal, verbatim.
    const pullRaw = "pull was not a fast-forward: the branches have diverged";
    expect(describeGitError(pullRaw)).toBe(
      "Your branch and the remote have diverged — pull with rebase or merge to reconcile them (fast-forward isn't possible).",
    );
    // libgit2 push lane wraps the remote reason (netops.rs
    // push_update_reference); the CLI lane prints git's [rejected] line.
    expect(
      describeGitError("push of `refs/heads/main` rejected: non-fast-forward"),
    ).toBe(
      "The remote has commits you don't have locally, so the push was rejected as non-fast-forward — pull first, or push with lease to overwrite.",
    );
    expect(
      describeGitError("! [rejected] main -> main (non-fast-forward)"),
    ).toContain("non-fast-forward");
  });

  it("passes unknown text through verbatim", () => {
    expect(describeGitError("Switch to feature failed: conflict")).toBe(
      "Switch to feature failed: conflict",
    );
  });

  it("keeps the backend's own friendly messages untouched", () => {
    const raw = "cannot delete the current branch `main`; switch away first";
    expect(describeGitError(raw)).toBe(raw);
  });

  // The structured error envelope (docs/contracts.md "Errors") carries the
  // raw git text inside `IpcError.message`; describeGitError stays the
  // enrichment fallback and keeps matching on that text. Raw strings (misc
  // commands) hit the same heuristics unchanged.
  it("enriches the message the error envelope carries, like raw text", () => {
    const envelopeMessage = "git error: authentication not allowed";
    expect(describeError(new Error(envelopeMessage))).toBe(envelopeMessage);
    expect(describeGitError(envelopeMessage)).toBe(
      "Authentication with the remote failed — check your credentials and try again.",
    );
    expect(
      describeGitError(
        "git CLI failed: ! [remote rejected] main -> main (protected branch)",
      ),
    ).toBe("The remote refuses this change — the branch is protected there.");
  });
});
