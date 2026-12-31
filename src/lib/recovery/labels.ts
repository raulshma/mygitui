/**
 * Human wording for typed failure diagnoses (`FailureKind`) and recovery
 * actions (`RecoveryAction`). Pure data + lookups so tests and any surface
 * can share the same phrasing without pulling UI state in.
 *
 * The backend stays the single source of truth for *what* to offer; this
 * module only decides how the offered steps are named in the UI.
 */

import type {
  AbortableOp,
  FailureKind,
  RecoveryAction,
  RecoverySection,
  RetryOverrides,
} from "$lib/ipc/types";

/**
 * Backend op-queue kind a command reports as — used to phrase the recovery
 * toast exactly like the op-store's failure toast (`<Kind> failed: …`) so
 * the two coalesce into one toast carrying the actions.
 */
export function commandKind(command: string): string {
  switch (command) {
    case "stage":
    case "stage_all":
      return "stage";
    case "discard":
      return "discard";
    case "repo_clean":
      return "clean";
    case "commit":
      return "commit";
    case "set_identity":
      return "config";
    case "branch_create":
    case "branch_switch":
    case "branch_delete":
    case "branch_rename":
    case "branch_checkout_remote":
    case "tag_create":
    case "tag_create_signed":
    case "tag_delete":
      return "branch";
    case "commit_checkout":
      return "checkout";
    case "remote_add":
    case "remote_remove":
    case "remote_set_url":
      return "fetch";
    case "merge_branch":
    case "merge_abort":
    case "sequencer_abort":
    case "conflict_resolve":
    case "cherry_pick":
    case "revert":
      return "merge";
    case "rebase_start":
    case "rebase_continue":
    case "rebase_skip":
    case "rebase_abort":
      return "rebase";
    case "stash_push":
    case "stash_apply":
    case "stash_drop":
    case "stash_rename":
    case "stash_branch":
    case "stash_store":
      return "stash";
    case "worktree_add":
    case "worktree_remove":
    case "worktree_lock":
    case "worktree_unlock":
    case "worktree_prune":
      return "worktree";
    case "submodule_update":
    case "submodule_sync":
    case "submodule_add":
    case "submodule_deinit":
    case "submodule_checkout":
      return "submodule";
    case "lfs_run":
    case "lfs_track":
    case "lfs_lock":
    case "lfs_unlock":
      return "lfs";
    case "maintenance_run":
      return "maintenance";
    default:
      return command;
  }
}

/** Short title for the failure inside the recovery dialog. */
export function failureTitle(kind: FailureKind): string {
  switch (kind) {
    case "dirty_worktree":
      return "Working tree has local changes";
    case "untracked_in_way":
      return "Untracked files are in the way";
    case "index_locked":
      return "Git is locked by another process";
    case "operation_in_progress":
      return "Another Git operation is in progress";
    case "unmerged_paths":
      return "Conflicts need resolving";
    case "nothing_to_commit":
      return "Nothing to commit";
    case "empty_commit":
      return "Commit message is empty";
    case "unborn_head":
      return "Branch has no commits yet";
    case "detached_head":
      return "HEAD is detached";
    case "ref_already_exists":
      return "Name already exists";
    case "ref_not_found":
      return "Branch or ref not found";
    case "ref_invalid_name":
      return "Invalid ref name";
    case "branch_not_merged":
      return "Branch has unmerged commits";
    case "branch_checked_out":
      return "Branch is checked out elsewhere";
    case "no_upstream":
      return "Branch has no upstream";
    case "no_remote":
      return "No remote configured";
    case "push_rejected":
      return "Remote has new commits";
    case "push_stale_lease":
      return "Remote moved since last fetch";
    case "pull_diverged":
      return "Branches have diverged";
    case "not_fast_forward":
      return "Not a fast-forward";
    case "unrelated_histories":
      return "Histories are unrelated";
    case "merge_conflict":
      return "Merge conflict";
    case "remote_rejected":
      return "Remote rejected the push";
    case "remote_ref_exists":
      return "Ref already exists on the remote";
    case "large_file_rejected":
      return "File is too large for the remote";
    case "auth_failed":
      return "Authentication failed";
    case "network":
      return "Could not reach the remote";
    case "tls_verify_failed":
      return "TLS certificate verification failed";
    case "host_key_untrusted":
      return "SSH host key is not trusted";
    case "remote_not_found":
      return "Remote repository not found";
    case "identity_missing":
      return "Git identity is not configured";
    case "signing_failed":
      return "Commit signing failed";
    case "hook_failed":
      return "A hook rejected the operation";
    case "lfs_missing":
      return "Git LFS is required";
    case "submodule_error":
      return "Submodule operation failed";
    case "shallow_clone":
      return "Shallow clone needs full history";
    case "permission_denied":
      return "Permission denied";
    case "disk_full":
      return "Disk is full";
    case "path_too_long":
      return "Path is too long";
    case "destination_exists":
      return "Destination already exists";
    case "repository_corrupt":
      return "Repository is damaged";
    case "not_a_repository":
      return "Not a Git repository";
    case "unknown":
      return "Git operation failed";
  }
}

function abortLabel(op: AbortableOp): string {
  switch (op) {
    case "merge":
      return "merge";
    case "rebase":
      return "rebase";
    case "cherry_pick":
      return "cherry-pick";
    case "revert":
      return "revert";
    case "bisect":
      return "bisect";
  }
}

function sectionLabel(section: RecoverySection): string {
  switch (section) {
    case "conflicts":
      return "Open conflict editor";
    case "remotes":
      return "Open Remotes panel";
    case "output":
      return "Show failed op output";
    case "terminal":
      return "Open terminal";
  }
}

function retryWithLabel(overrides: RetryOverrides): string {
  if (overrides.force === true) return "Retry with force";
  if (overrides.ff_only === false) return "Retry allowing a merge";
  if (overrides.allow_empty === true) return "Commit anyway";
  return "Retry with changes";
}

function retryWithDescription(overrides: RetryOverrides): string {
  if (overrides.force === true) return "Run the operation again, overwriting conflicting local changes.";
  if (overrides.ff_only === false) return "Run the merge again without requiring a fast-forward.";
  if (overrides.allow_empty === true) return "Create the commit even though it has no changes.";
  return "Run the operation again with adjusted options.";
}

/** Concise button label; also the dialog's row heading. */
export function actionLabel(action: RecoveryAction): string {
  if (typeof action === "string") {
    switch (action) {
      case "retry":
        return "Retry";
      case "open_conflicts":
        return "Open conflict editor";
      case "retry_unsigned":
        return "Retry unsigned";
      case "retry_without_hooks":
        return "Retry without hooks";
    }
  }
  if ("retry_with" in action) return retryWithLabel(action.retry_with.overrides);
  if ("retry_after_stash" in action) {
    return action.retry_after_stash.include_untracked
      ? "Stash all changes and retry"
      : "Stash changes and retry";
  }
  if ("pull_with" in action) {
    return action.pull_with.strategy === "rebase"
      ? "Pull with rebase"
      : "Pull with merge";
  }
  if ("push_with_lease" in action) return "Push with lease";
  if ("push_set_upstream" in action) return "Push and set upstream";
  if ("fetch" in action) return `Fetch ${action.fetch.remote}`;
  if ("fetch_and_retry" in action) return "Fetch and retry";
  if ("trust_ssh_host_and_retry" in action) {
    return `Trust ${action.trust_ssh_host_and_retry.remote} SSH host and retry`;
  }
  if ("remove_lock" in action) return "Remove stale lock";
  if ("abort_operation" in action) {
    return `Abort ${abortLabel(action.abort_operation.op)}`;
  }
  if ("resolve_with" in action) {
    return `Resolve using ${action.resolve_with.resolution}`;
  }
  if ("force_delete_branch" in action) {
    return `Force delete ${action.force_delete_branch.name}`;
  }
  if ("create_branch" in action) {
    const name = action.create_branch.name;
    return name ? `Create branch ${name}` : "Create a branch";
  }
  if ("checkout_branch" in action) {
    return `Check out ${action.checkout_branch.name}`;
  }
  if ("set_identity" in action) return "Set Git identity";
  if ("install_lfs" in action) {
    return action.install_lfs.paths.length > 0
      ? "Install Git LFS and track files"
      : "Install Git LFS";
  }
  if ("submodule_update" in action) {
    return action.submodule_update.path
      ? `Update submodule ${action.submodule_update.path}`
      : "Update submodules";
  }
  if ("unshallow" in action) {
    return `Fetch full history from ${action.unshallow.remote}`;
  }
  if ("open_worktree" in action) {
    return `Open worktree ${action.open_worktree.path}`;
  }
  if ("open_section" in action) return sectionLabel(action.open_section.section);
  return "Recovery action";
}

/** Longer explanation shown in the recovery dialog. */
export function actionDescription(action: RecoveryAction): string {
  if (typeof action === "string") {
    switch (action) {
      case "retry":
        return "Run the same operation again.";
      case "open_conflicts":
        return "Open the conflict editor to resolve the conflicted files.";
      case "retry_unsigned":
        return "Run the operation again without signing.";
      case "retry_without_hooks":
        return "Run the operation again, skipping local hooks. Hooks can enforce project checks — bypassing them may commit or push invalid changes.";
    }
  }
  if ("retry_with" in action) return retryWithDescription(action.retry_with.overrides);
  if ("retry_after_stash" in action) {
    return action.retry_after_stash.include_untracked
      ? "Stash tracked and untracked changes, run the operation again, then restore the stash."
      : "Stash tracked changes, run the operation again, then restore the stash.";
  }
  if ("pull_with" in action) {
    return action.pull_with.strategy === "rebase"
      ? `Pull ${action.pull_with.branch} from ${action.pull_with.remote} and rebase local commits on top.`
      : `Pull ${action.pull_with.branch} from ${action.pull_with.remote} and merge the histories.`;
  }
  if ("push_with_lease" in action) {
    const { remote, branch, expected } = action.push_with_lease;
    return `Overwrite ${remote}/${branch} only if the remote still matches ${expected?.slice(0, 12) ?? "the last fetched state"}.`;
  }
  if ("push_set_upstream" in action) {
    return `Push ${action.push_set_upstream.branch} to ${action.push_set_upstream.remote} and set it as the upstream.`;
  }
  if ("fetch" in action) {
    return `Fetch from ${action.fetch.remote} to update remote-tracking refs.`;
  }
  if ("fetch_and_retry" in action) {
    return `Fetch from ${action.fetch_and_retry.remote}, then run the failed operation again.`;
  }
  if ("trust_ssh_host_and_retry" in action) {
    return `Record the SSH host key presented by ${action.trust_ssh_host_and_retry.remote} in known_hosts on the machine running git (first use only), then run the failed operation again. Only continue if you expected to connect to that host — the key it presents now will be trusted.`;
  }
  if ("remove_lock" in action) {
    return `Delete the stale lock file ${action.remove_lock.path}. Only do this if no other Git process is running.`;
  }
  if ("abort_operation" in action) {
    return `Stop the in-progress ${abortLabel(action.abort_operation.op)} and restore the pre-operation state.`;
  }
  if ("resolve_with" in action) {
    return `Resolve every conflicted file using the ${action.resolve_with.resolution} side. The other side's changes are discarded.`;
  }
  if ("force_delete_branch" in action) {
    return `Delete ${action.force_delete_branch.name} even though it has unmerged commits. The branch trash keeps it recoverable.`;
  }
  if ("create_branch" in action) {
    return "Create a branch at HEAD and check it out.";
  }
  if ("checkout_branch" in action) {
    return `Switch to ${action.checkout_branch.name}.`;
  }
  if ("set_identity" in action) {
    return "Save a name and email to this repository's Git config, then retry.";
  }
  if ("install_lfs" in action) {
    return action.install_lfs.paths.length > 0
      ? `Install Git LFS and mark ${action.install_lfs.paths.length} path(s) for LFS tracking.`
      : "Install Git LFS for this repository.";
  }
  if ("submodule_update" in action) {
    return action.submodule_update.path
      ? `Initialize and update submodule ${action.submodule_update.path}.`
      : "Initialize and update submodules.";
  }
  if ("unshallow" in action) {
    return `Download the full history from ${action.unshallow.remote} into this shallow clone.`;
  }
  if ("open_worktree" in action) {
    return `Open the worktree at ${action.open_worktree.path}.`;
  }
  if ("open_section" in action) {
    switch (action.open_section.section) {
      case "conflicts":
        return "Open the conflict editor to resolve the conflicted files.";
      case "remotes":
        return "Open the Remotes panel to review the remote configuration.";
      case "output":
        return "Show the raw output of the failed operation.";
      case "terminal":
        return "Open a terminal in this repository.";
    }
  }
  return "";
}
