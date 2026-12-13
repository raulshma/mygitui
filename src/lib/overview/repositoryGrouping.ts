/**
 * Repository grouping model (ADR 0009): pure derivation grouping one
 * repository's Checkouts across Hosts into a single logical entry.
 *
 * A member's grouping key is its repository identity
 * (`origin_key ?? canonical_key` — forks group under their origin):
 * daemon-computed for paired Hosts, Client-derived for legacy Device
 * Checkouts (Phase 2, via {@link identityFromRemotes}). Members
 * without an identity (non-git folders, not-yet-warmed Devices) never
 * merge and render as themselves. No IPC, no Svelte — fully unit
 * tested in `repositoryGrouping.test.ts`.
 */
import type { RepositoryIdentity } from "$lib/ipc/types";

/** The key Clients bucket a Checkout under, or `null` when unknown. */
export function groupingKeyOf(
  identity: RepositoryIdentity | null | undefined,
): string | null {
  if (!identity) return null;
  return identity.origin_key ?? identity.canonical_key ?? null;
}

/** One remote URL normalized to its canonical key + display path. */
export interface NormalizedRemote {
  canonicalKey: string;
  displayName: string;
}

/**
 * Client mirror of the daemon's `normalize_git_remote` (Rust:
 * host/repository_identity.rs) for identities the Client derives
 * itself (legacy Device `remote_url`, local-tab summaries before the
 * Local Host cache fills in). SSH host-alias resolution (`ssh -G`)
 * stays daemon-side; everything else matches: credentials/port/`www.`
 * stripped, `.git` suffix dropped, whole key lowercased, local paths
 * rejected.
 */
export function normalizeGitRemote(url: string | null | undefined): NormalizedRemote | null {
  const raw = url?.trim() ?? "";
  if (!raw) return null;
  let hostToken: string;
  let pathPart: string;
  const schemeIdx = raw.indexOf("://");
  if (schemeIdx >= 0) {
    const rest = raw.slice(schemeIdx + 3);
    const slash = rest.indexOf("/");
    const authority = slash >= 0 ? rest.slice(0, slash) : rest;
    pathPart = slash >= 0 ? rest.slice(slash + 1) : "";
    hostToken = authorityHost(authority);
  } else {
    if (raw.startsWith("/") || raw.startsWith(".") || raw.startsWith("~") || raw.includes("\\")) {
      return null;
    }
    const colon = raw.indexOf(":");
    if (colon < 0) return null;
    const authority = raw.slice(0, colon);
    if (authority.includes("/") || authority.length === 1) return null;
    hostToken = authorityHost(authority);
    pathPart = raw.slice(colon + 1);
  }
  const host = normalizeHostToken(hostToken);
  if (!host || host.includes(" ") || host.includes("/")) return null;
  let path = pathPart.trim().replace(/\/+$/, "");
  if (path.toLowerCase().endsWith(".git")) path = path.slice(0, -4);
  const segments = path.split("/").filter((s) => s.length > 0);
  if (segments.length === 0 || segments.some((s) => s === "." || s === "..")) return null;
  const displayName = segments.join("/");
  return { canonicalKey: `${host}/${displayName}`.toLowerCase(), displayName };
}

function authorityHost(authority: string): string {
  const at = authority.lastIndexOf("@");
  const hostPort = at >= 0 ? authority.slice(at + 1) : authority;
  if (hostPort.startsWith("[")) {
    const close = hostPort.indexOf("]");
    return close >= 0 ? hostPort.slice(0, close + 1) : hostPort;
  }
  const colon = hostPort.indexOf(":");
  return colon >= 0 ? hostPort.slice(0, colon) : hostPort;
}

function normalizeHostToken(token: string): string {
  const lower = token.trim().toLowerCase();
  return lower.startsWith("www.") ? lower.slice(4) : lower;
}

/**
 * Builds a repository identity from one Checkout's git remotes
 * (ADR 0009 Phase 2 — legacy Device Checkouts and any other
 * Client-derived identity). Mirrors the daemon's `compute_identity`
 * preference rules (Rust: host/repository_identity.rs): primary =
 * `upstream` over `origin` over the rest alphabetically, skipping
 * remotes that don't normalize; when the primary isn't `origin`, the
 * `origin` key (when it differs) becomes `origin_key` so forks bucket
 * by origin. The one asymmetry vs the daemon: SSH host-alias
 * resolution (`ssh -G`) stays daemon-side, so a Device remote using a
 * machine-local alias may not collapse with its Host-spelled twin.
 */
export function identityFromRemotes(
  remotes: readonly { name: string; url: string }[],
): RepositoryIdentity | null {
  const byName = new Map<string, { name: string; url: string }>();
  for (const remote of remotes) {
    if (remote.name && remote.url) byName.set(remote.name, remote);
  }
  if (byName.size === 0) return null;
  const ordered: string[] = [];
  for (const preferred of ["upstream", "origin"]) {
    if (byName.has(preferred)) ordered.push(preferred);
  }
  ordered.push(
    ...[...byName.keys()]
      .filter((n) => n !== "upstream" && n !== "origin")
      .sort(),
  );
  let primary: { name: string; normalized: NormalizedRemote; url: string } | null = null;
  for (const name of ordered) {
    const remote = byName.get(name)!;
    const normalized = normalizeGitRemote(remote.url);
    if (normalized) {
      primary = { name, normalized, url: remote.url };
      break;
    }
  }
  if (!primary) return null;
  let originKey: string | null = null;
  if (primary.name !== "origin") {
    const origin = byName.get("origin");
    const originNormalized = origin ? normalizeGitRemote(origin.url) : null;
    if (originNormalized && originNormalized.canonicalKey !== primary.normalized.canonicalKey) {
      originKey = originNormalized.canonicalKey;
    }
  }
  return {
    canonical_key: primary.normalized.canonicalKey,
    display_name: primary.normalized.displayName,
    origin_key: originKey,
    remote_url: primary.url,
  };
}

/** Identity from a single remote URL (treated as `origin`). */
export function identityFromRemoteUrl(
  url: string | null | undefined,
): RepositoryIdentity | null {
  if (!url) return null;
  return identityFromRemotes([{ name: "origin", url }]);
}

/** Where a group member's Checkout lives. */
export type RepositoryMemberSource = "local" | "host" | "device";

/** One Checkout of a Repository, as the Client knows it. */
export interface RepositoryMember {
  /** Library/tab root (`/path`, `ssh://…`, or `host://<hostId>/<path>`). */
  root: string;
  source: RepositoryMemberSource;
  /** Paired Host id (host members; the Local Host id for local members). */
  hostId?: string | null;
  /** Legacy Device id (device members). */
  deviceId?: string | null;
  /** Daemon Checkout id (host members). */
  checkoutId?: string | null;
  /** Absolute path on its machine (display + open). */
  path: string;
  /** Host/Device display label for badges and menus. */
  label: string;
  /** Daemon/Client-derived identity; absent = never merges. */
  identity?: RepositoryIdentity | null;
  /** Recency in ms epoch (0 = unknown). */
  lastOpened?: number;
  /** Reachability as last observed; `false` renders greyed/last-seen. */
  online?: boolean;
  pinned?: boolean;
  favorite?: boolean;
  /** The member currently has an open tab. */
  open?: boolean;
}

/** One logical Repository: every known Checkout of it, grouped. */
export interface RepositoryGroup {
  /** Grouping key (canonical/origin key, or a per-member fallback). */
  key: string;
  /** `owner/repo` when any member carries an identity, else folder name. */
  displayName: string;
  members: RepositoryMember[];
  /** Member opened by default (last-used → Local → alphabetical). */
  representative: RepositoryMember;
}

/** Folder-name fallback label for a member path. */
function pathBasename(path: string): string {
  const parts = path.replace(/[\\/]+$/, "").split(/[\\/]/).filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1]! : path;
}

/**
 * Picks the member a plain click opens (ADR 0009 default-Host
 * precedence): the member this Client last used for the Repository,
 * else the Local Host's Checkout, else the alphabetically first Host
 * label — preferring paired Hosts over legacy Devices on ties.
 */
export function pickDefaultMember(
  members: readonly RepositoryMember[],
  options: { lastUsedRoot?: string | null; localHostId?: string | null } = {},
): RepositoryMember {
  const lastUsed = options.lastUsedRoot
    ? members.find((m) => m.root === options.lastUsedRoot)
    : undefined;
  if (lastUsed) return lastUsed;
  const local = members.find(
    (m) =>
      m.source === "local" ||
      (options.localHostId != null && m.hostId === options.localHostId),
  );
  if (local) return local;
  const sorted = [...members].sort((a, b) => {
    const rank = (m: RepositoryMember) => (m.source === "device" ? 1 : 0);
    return rank(a) - rank(b) || a.label.localeCompare(b.label) || a.path.localeCompare(b.path);
  });
  return sorted[0]!;
}

/**
 * Buckets members into Repository groups. Identity-bearing members
 * bucket by grouping key (forks by origin); identity-less members are
 * singletons keyed by their own root. Group order follows first
 * appearance; `displayName` prefers a shared identity display name.
 */
export function buildRepositoryGroups(
  members: readonly RepositoryMember[],
  options: { lastUsedRootByKey?: ReadonlyMap<string, string>; localHostId?: string | null } = {},
): RepositoryGroup[] {
  const buckets = new Map<string, RepositoryMember[]>();
  const order: string[] = [];
  for (const member of members) {
    const key = groupingKeyOf(member.identity) ?? `root:${member.root.toLowerCase()}`;
    const bucket = buckets.get(key);
    if (bucket) {
      bucket.push(member);
    } else {
      buckets.set(key, [member]);
      order.push(key);
    }
  }
  return order.map((key) => {
    const groupMembers = buckets.get(key)!;
    const named = groupMembers.find((m) => m.identity?.display_name);
    return {
      key,
      displayName: named?.identity?.display_name ?? pathBasename(groupMembers[0]!.path),
      members: groupMembers,
      representative: pickDefaultMember(groupMembers, {
        lastUsedRoot: options.lastUsedRootByKey?.get(key) ?? null,
        localHostId: options.localHostId ?? null,
      }),
    };
  });
}

/**
 * Root → identity lookup over members (first identity per root wins) —
 * the map Overview/library grouping and tab dedupe consult.
 */
export function identityByRoot(
  members: readonly RepositoryMember[],
): Map<string, RepositoryIdentity> {
  const map = new Map<string, RepositoryIdentity>();
  for (const member of members) {
    if (member.identity && !map.has(member.root)) {
      map.set(member.root, member.identity);
    }
  }
  return map;
}
