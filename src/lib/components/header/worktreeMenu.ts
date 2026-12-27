import type { WorktreeInfo } from "$lib/ipc/types";
import { checkoutKey, machineKey, type MemberOption } from "$lib/stores/checkoutMembers";
import { repoBasename } from "$lib/stores/repoBasename";

export interface WorktreeListing {
  source: MemberOption;
  trees: readonly WorktreeInfo[];
}

export function shortCheckoutPath(path: string): string {
  if (path.length <= 40) return path;
  const parts = path.replace(/[\\/]+$/, "").split(/[\\/]/);
  return parts.length > 2 ? "…/" + parts.slice(-2).join("/") : path;
}

/** Git only describes worktrees on the machine that supplied the listing. */
export function worktreeGroups(members: readonly MemberOption[], listings: readonly WorktreeListing[]) {
  const rows = new Map<string, { member: MemberOption; tree?: WorktreeInfo }>();
  for (const member of members) rows.set(checkoutKey(member), { member });
  for (const { source, trees } of listings) {
    for (const tree of trees) {
      const destination = { ...source, current: false, path: tree.path };
      const key = checkoutKey(destination);
      const member = rows.get(key)?.member ?? destination;
      if (tree.prunable != null) {
        if (!member.current) rows.delete(key);
        continue;
      }
      rows.set(key, { member, tree });
    }
  }

  const groups = new Map<string, Array<{ member: MemberOption; label: string; badge: string }>>();
  for (const { member, tree } of rows.values()) {
    const machine = machineKey(member);
    const group = groups.get(machine) ?? [];
    const label = tree?.detached
      ? "Detached @ " + (tree.head?.slice(0, 7) || "HEAD")
      : tree?.branch || repoBasename(member.path);
    const badge = !tree ? "Checkout" : tree.is_main ? "Main worktree" : "Linked worktree";
    group.push({ member, label, badge });
    groups.set(machine, group);
  }
  return groups;
}
