/**
 * Executes one typed recovery step.
 *
 * The backend chose the step and its parameters; the frontend owns prompts
 * (handled by the dialog before calling here) and replaying the flagged
 * command. Every step maps onto an existing IPC wrapper — the recovery
 * layer adds no privileged path: replaying goes through `repoCommand`, the
 * same routed/validated `call()` every typed wrapper uses, so a retry that
 * fails again produces a fresh diagnosis for free.
 */

import {
  bisectReset,
  branchCreate,
  branchDelete,
  branchSwitch,
  conflictResolve,
  conflicts,
  fetchRepo,
  lfsRun,
  lfsTrack,
  mergeAbort,
  pullRepo,
  pushRepo,
  rebaseAbort,
  remotes,
  removeGitLock,
  repoCommand,
  sequencerAbort,
  setGitIdentity,
  sshTrustHostKey,
  stashApply,
  stashList,
  stashPush,
  submoduleUpdate,
} from "$lib/ipc/client";
import type {
  AbortableOp,
  ConflictResolution,
  FetchOptions,
  PullOptions,
  PushOptions,
  RecoveryAction,
  RecoverySection,
} from "$lib/ipc/types";
import { describeError } from "$lib/errors";
import {
  commandWithOverrides,
  retryUnsignedTarget,
  retryWithoutHooksTarget,
  type RecoveryContext,
} from "./plan";

/** UI navigation the recovery executor cannot perform itself. */
export interface RecoveryNavHooks {
  openConflicts(repoId: string): void;
  openPanel(repoId: string, panel: "remotes" | "terminal"): void;
  openOutput(repoId: string): void;
  openWorktree(path: string): Promise<void>;
}

/** What a step did: a toast line for mutations, nothing for navigation. */
export interface RecoveryOutcome {
  message?: string;
}

function requireRepo(ctx: RecoveryContext): string {
  if (ctx.repoId === null) {
    throw new Error("This recovery step needs an open repository.");
  }
  return ctx.repoId;
}

function requireArgs(ctx: RecoveryContext): Record<string, unknown> {
  if (ctx.args === undefined) {
    throw new Error("The failed operation cannot be retried.");
  }
  return ctx.args;
}

async function replay(command: string, args: Record<string, unknown>): Promise<void> {
  await repoCommand<unknown>(command, args);
}

function fetchOptions(remote: string, unshallow: boolean): FetchOptions {
  const options: FetchOptions = {
    remote,
    prune: !unshallow,
    refs: [],
    depth: null,
  };
  if (unshallow) options.unshallow = true;
  return options;
}

function pushOptions(
  remote: string,
  branch: string,
  flags: { lease?: boolean; upstream?: boolean } = {},
): PushOptions {
  return {
    remote,
    branch,
    force: false,
    force_with_lease: flags.lease ?? false,
    set_upstream: flags.upstream ?? false,
    refs: [],
    tags: false,
    delete: false,
    atomic: false,
  };
}

async function abortOperation(op: AbortableOp, repoId: string): Promise<string> {
  switch (op) {
    case "merge":
      await mergeAbort(repoId);
      return "Merge aborted";
    case "rebase":
      await rebaseAbort(repoId);
      return "Rebase aborted";
    case "cherry_pick":
    case "revert":
      await sequencerAbort(repoId);
      return op === "cherry_pick" ? "Cherry-pick aborted" : "Revert aborted";
    case "bisect":
      await bisectReset(repoId);
      return "Bisect reset";
  }
}

async function resolveAll(
  repoId: string,
  resolution: ConflictResolution,
): Promise<string> {
  const files = await conflicts(repoId);
  if (files.length === 0) return "No conflicts to resolve";
  for (const file of files) {
    await conflictResolve(repoId, file.path, resolution);
  }
  const count = files.length;
  return `Resolved ${count} conflicted file${count === 1 ? "" : "s"} using ${resolution}`;
}

async function stashAndRetry(
  includeUntracked: boolean,
  ctx: RecoveryContext,
): Promise<string> {
  const repoId = requireRepo(ctx);
  const args = requireArgs(ctx);
  // Stashing renumbers every existing entry. Never replay a stash command
  // against the entry we just created.
  if (ctx.command.startsWith("stash_")) {
    throw new Error("Save your changes separately before retrying this stash operation.");
  }
  const marker = `mygitui recovery ${crypto.randomUUID()}`;
  await stashPush(repoId, marker, false, includeUntracked);
  let replayError: unknown = null;
  try {
    await replay(ctx.command, args);
  } catch (err) {
    replayError = err;
  }
  try {
    // Another client may have pushed a stash during the retry.
    const saved = (await stashList(repoId)).find((entry) => entry.message.includes(marker));
    if (!saved) throw new Error("Recovery stash not found. Check the stash list before restoring changes.");
    await stashApply(repoId, saved.index, true, true);
  } catch (err) {
    if (replayError !== null) {
      throw new Error(
        `${describeError(replayError)}; restoring the stashed changes also failed: ${describeError(err)}`,
      );
    }
    throw new Error(
      `The operation succeeded, but restoring the stashed changes failed: ${describeError(err)}`,
    );
  }
  if (replayError !== null) throw replayError;
  return "Stashed changes and retried";
}

function openSection(
  section: RecoverySection,
  repoId: string,
  hooks: RecoveryNavHooks,
): void {
  switch (section) {
    case "conflicts":
      hooks.openConflicts(repoId);
      return;
    case "remotes":
      hooks.openPanel(repoId, "remotes");
      return;
    case "terminal":
      hooks.openPanel(repoId, "terminal");
      return;
    case "output":
      hooks.openOutput(repoId);
      return;
  }
}

/** SSH endpoint parsed from a remote URL for host-key trust. */
interface SshTarget {
  host: string;
  port: number;
  user: string | null;
}

/**
 * Parse the SSH endpoint of a git remote URL: `ssh://[user@]host[:port]/…`
 * (also `git+ssh://` / `ssh+git://`) or the scp-like `[user@]host:path`
 * form (default port 22). `null` for anything else (HTTPS, local paths).
 */
function parseSshTarget(rawUrl: string): SshTarget | null {
  const url = rawUrl.trim();
  // A Windows drive path (`C:/…`) would otherwise parse as host "C".
  if (/^[A-Za-z]:[\\/]/.test(url)) return null;
  const scheme = /^([a-z][a-z0-9+.-]*):\/\//i.exec(url);
  if (scheme) {
    if (!["ssh", "git+ssh", "ssh+git"].includes(scheme[1]!.toLowerCase())) {
      return null;
    }
    try {
      const parsed = new URL(url);
      if (!parsed.hostname) return null;
      return {
        host: parsed.hostname,
        port: parsed.port ? Number(parsed.port) : 22,
        user: parsed.username ? decodeURIComponent(parsed.username) : null,
      };
    } catch {
      return null;
    }
  }
  const scp = /^(?:([^@/:]+)@)?([^/:]+):.+$/s.exec(url);
  if (!scp) return null;
  return { host: scp[2]!, port: 22, user: scp[1] ?? null };
}

/** Runs `action` against the failing call's captured context. */
export async function executeRecoveryAction(
  action: RecoveryAction,
  ctx: RecoveryContext,
  hooks: RecoveryNavHooks,
): Promise<RecoveryOutcome> {
  if (typeof action === "string") {
    switch (action) {
      case "retry": {
        await replay(ctx.command, requireArgs(ctx));
        return { message: "Retry succeeded" };
      }
      case "open_conflicts": {
        hooks.openConflicts(requireRepo(ctx));
        return {};
      }
      case "retry_unsigned": {
        const target = retryUnsignedTarget(ctx.command, requireArgs(ctx));
        await replay(target.command, target.args);
        return { message: "Retried without signing" };
      }
      case "retry_without_hooks": {
        const target = retryWithoutHooksTarget(ctx.command, requireArgs(ctx));
        await replay(target.command, target.args);
        return { message: "Retried without hooks" };
      }
    }
  }

  if ("retry_with" in action) {
    const args = commandWithOverrides(
      ctx.command,
      requireArgs(ctx),
      action.retry_with.overrides,
    );
    await replay(ctx.command, args);
    return { message: "Retry succeeded" };
  }

  if ("retry_after_stash" in action) {
    return {
      message: await stashAndRetry(
        action.retry_after_stash.include_untracked,
        ctx,
      ),
    };
  }

  if ("pull_with" in action) {
    const repoId = requireRepo(ctx);
    const { remote, branch, strategy } = action.pull_with;
    const options: PullOptions = {
      remote,
      branch,
      ff_only: false,
      rebase: strategy === "rebase",
    };
    await pullRepo(repoId, options);
    return { message: `Pulled ${branch} from ${remote}` };
  }

  if ("push_with_lease" in action) {
    const repoId = requireRepo(ctx);
    const { remote, branch, expected } = action.push_with_lease;
    await pushRepo(repoId, {
      ...pushOptions(remote, branch, { lease: true }),
      lease_expected: expected,
    });
    return { message: `Pushed ${branch} to ${remote}` };
  }

  if ("push_set_upstream" in action) {
    const repoId = requireRepo(ctx);
    const { remote, branch } = action.push_set_upstream;
    await pushRepo(repoId, pushOptions(remote, branch, { upstream: true }));
    return { message: `Pushed ${branch} to ${remote} and set upstream` };
  }

  if ("fetch" in action) {
    const repoId = requireRepo(ctx);
    await fetchRepo(repoId, fetchOptions(action.fetch.remote, false));
    return { message: `Fetched ${action.fetch.remote}` };
  }

  if ("fetch_and_retry" in action) {
    const repoId = requireRepo(ctx);
    const args = requireArgs(ctx);
    await fetchRepo(repoId, fetchOptions(action.fetch_and_retry.remote, false));
    await replay(ctx.command, args);
    return { message: `Fetched ${action.fetch_and_retry.remote} and retried` };
  }

  if ("trust_ssh_host_and_retry" in action) {
    const repoId = requireRepo(ctx);
    const { remote } = action.trust_ssh_host_and_retry;
    // Resolve the endpoint at execution time from the live remote config
    // (the push URL for a push, the fetch URL otherwise) — the plan only
    // names the remote, so a URL fixed since the failure is honored.
    const info = (await remotes(repoId)).find((candidate) => candidate.name === remote);
    if (!info) {
      throw new Error(
        `Remote '${remote}' was not found, so its SSH host cannot be trusted.`,
      );
    }
    const url = ctx.command === "push" ? (info.push_url ?? info.url) : info.url;
    const target = parseSshTarget(url);
    if (!target) {
      throw new Error(
        `Remote '${remote}' is not an SSH remote, so there is no host key to trust.`,
      );
    }
    await sshTrustHostKey(repoId, target.host, target.port, target.user);
    if (ctx.args !== undefined) {
      await replay(ctx.command, ctx.args);
      return { message: `Trusted SSH host ${target.host} and retried` };
    }
    return { message: `Trusted SSH host ${target.host}` };
  }

  if ("remove_lock" in action) {
    const repoId = requireRepo(ctx);
    await removeGitLock(repoId, action.remove_lock.path);
    return { message: `Removed ${action.remove_lock.path}` };
  }

  if ("abort_operation" in action) {
    const repoId = requireRepo(ctx);
    return { message: await abortOperation(action.abort_operation.op, repoId) };
  }

  if ("resolve_with" in action) {
    const repoId = requireRepo(ctx);
    return {
      message: await resolveAll(repoId, action.resolve_with.resolution),
    };
  }

  if ("force_delete_branch" in action) {
    const repoId = requireRepo(ctx);
    const { name } = action.force_delete_branch;
    await branchDelete(repoId, name, true);
    return { message: `Force deleted branch ${name}` };
  }

  if ("create_branch" in action) {
    const repoId = requireRepo(ctx);
    const name = action.create_branch.name?.trim();
    if (!name) throw new Error("A branch name is required.");
    await branchCreate(repoId, name, true);
    return { message: `Created and checked out ${name}` };
  }

  if ("checkout_branch" in action) {
    const repoId = requireRepo(ctx);
    await branchSwitch(repoId, action.checkout_branch.name, false);
    return { message: `Checked out ${action.checkout_branch.name}` };
  }

  if ("set_identity" in action) {
    const repoId = requireRepo(ctx);
    const name = action.set_identity.name?.trim();
    const email = action.set_identity.email?.trim();
    if (!name || !email) {
      throw new Error("A name and email are required.");
    }
    await setGitIdentity(repoId, name, email);
    if (ctx.args !== undefined) {
      await replay(ctx.command, ctx.args);
      return { message: "Git identity set and operation retried" };
    }
    return { message: "Git identity set" };
  }

  if ("install_lfs" in action) {
    const repoId = requireRepo(ctx);
    await lfsRun(repoId, "install");
    const paths = action.install_lfs.paths;
    if (paths.length > 0) await lfsTrack(repoId, paths);
    return {
      message:
        paths.length > 0
          ? `Installed Git LFS and tracking ${paths.length} path${paths.length === 1 ? "" : "s"}`
          : "Installed Git LFS",
    };
  }

  if ("submodule_update" in action) {
    const repoId = requireRepo(ctx);
    const path = action.submodule_update.path ?? "";
    await submoduleUpdate(repoId, path, true, true);
    return {
      message: path ? `Updated submodule ${path}` : "Updated submodules",
    };
  }

  if ("unshallow" in action) {
    const repoId = requireRepo(ctx);
    const { remote } = action.unshallow;
    await fetchRepo(repoId, fetchOptions(remote, true));
    return { message: `Fetched full history from ${remote}` };
  }

  if ("open_worktree" in action) {
    await hooks.openWorktree(action.open_worktree.path);
    return {};
  }

  if ("open_section" in action) {
    openSection(action.open_section.section, requireRepo(ctx), hooks);
    return {};
  }

  return {};
}
