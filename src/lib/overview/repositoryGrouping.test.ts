/**
 * Repository grouping (ADR 0009): normalizer collapse rules, fork
 * grouping by origin, identity-less singletons, and default-member
 * precedence (last-used → Local → alphabetical).
 */
import { describe, expect, it } from "vitest";
import {
  buildRepositoryGroups,
  groupingKeyOf,
  normalizeGitRemote,
  pickDefaultMember,
  type RepositoryMember,
} from "./repositoryGrouping";

function member(partial: Partial<RepositoryMember> & { root: string }): RepositoryMember {
  return {
    source: "host",
    hostId: "host_a",
    path: "/home/u/jellyplay",
    label: "host-a",
    ...partial,
  };
}

const jellyplay = {
  canonical_key: "github.com/acme/jellyplay",
  display_name: "acme/jellyplay",
};

describe("normalizeGitRemote", () => {
  it("collapses SSH and HTTPS spellings to one key", () => {
    const expected = "github.com/acme/jellyplay";
    expect(normalizeGitRemote("git@github.com:acme/jellyplay.git")?.canonicalKey).toBe(expected);
    expect(normalizeGitRemote("https://github.com/acme/jellyplay.git")?.canonicalKey).toBe(expected);
    expect(normalizeGitRemote("https://github.com/acme/jellyplay/")?.canonicalKey).toBe(expected);
    expect(normalizeGitRemote("ssh://git@github.com:22/acme/jellyplay.git")?.canonicalKey).toBe(expected);
  });

  it("strips credentials, ports and www; keeps display case", () => {
    const n = normalizeGitRemote("https://user:secret@www.github.com:8443/Owner/Repo.git");
    expect(n?.canonicalKey).toBe("github.com/owner/repo");
    expect(n?.displayName).toBe("Owner/Repo");
  });

  it("rejects local paths and junk", () => {
    expect(normalizeGitRemote("/home/u/repo")).toBeNull();
    expect(normalizeGitRemote("../repo")).toBeNull();
    expect(normalizeGitRemote("C:\\repos\\jellyplay")).toBeNull();
    expect(normalizeGitRemote("")).toBeNull();
    expect(normalizeGitRemote(null)).toBeNull();
    expect(normalizeGitRemote("https://github.com/")).toBeNull();
  });
});

describe("buildRepositoryGroups", () => {
  it("groups the same repository across Hosts into one entry", () => {
    const groups = buildRepositoryGroups([
      member({ root: "host://h1/home/u/jellyplay", hostId: "h1", label: "minipc", identity: jellyplay }),
      member({ root: "/home/u/jellyplay", source: "local", hostId: "local", label: "laptop", identity: jellyplay }),
    ]);
    expect(groups).toHaveLength(1);
    expect(groups[0]!.key).toBe("github.com/acme/jellyplay");
    expect(groups[0]!.displayName).toBe("acme/jellyplay");
    expect(groups[0]!.members).toHaveLength(2);
  });

  it("groups forks under their origin key", () => {
    const fork = {
      canonical_key: "github.com/acme/jellyplay-fork",
      display_name: "acme/jellyplay-fork",
      origin_key: "github.com/acme/jellyplay",
    };
    const groups = buildRepositoryGroups([
      member({ root: "a", identity: jellyplay }),
      member({ root: "b", hostId: "h2", label: "laptop", identity: fork }),
    ]);
    expect(groups).toHaveLength(1);
    expect(groups[0]!.key).toBe("github.com/acme/jellyplay");
  });

  it("never merges identity-less members", () => {
    const groups = buildRepositoryGroups([
      member({ root: "host://h1/home/u/scratch", path: "/home/u/scratch", identity: null }),
      member({ root: "/home/u/scratch", source: "local", hostId: "local", label: "laptop", path: "/home/u/scratch", identity: null }),
    ]);
    // Same folder name on two machines, no identity → no merge.
    expect(groups).toHaveLength(2);
  });

  it("separates different repositories", () => {
    const groups = buildRepositoryGroups([
      member({ root: "a", identity: jellyplay }),
      member({
        root: "b",
        identity: { canonical_key: "github.com/acme/vidgens", display_name: "acme/vidgens" },
      }),
    ]);
    expect(groups).toHaveLength(2);
  });
});

describe("pickDefaultMember", () => {
  const local = member({ root: "/local/jelly", source: "local", hostId: "local-host", label: "this machine" });
  const remote = member({ root: "host://h1/jelly", hostId: "h1", label: "minipc" });
  const device = member({ root: "ssh://d1/jelly", source: "device", deviceId: "d1", hostId: null, label: "oldbox" });

  it("prefers the last-used member", () => {
    expect(pickDefaultMember([local, remote], { lastUsedRoot: remote.root, localHostId: "local-host" })).toBe(remote);
  });

  it("falls back to the Local Host member", () => {
    expect(pickDefaultMember([remote, local], { localHostId: "local-host" })).toBe(local);
    expect(pickDefaultMember([remote, local], { localHostId: "other" })).toBe(local);
  });

  it("falls back to alphabetical Host label, Devices last", () => {
    expect(pickDefaultMember([device, remote], {})).toBe(remote);
    const beta = member({ root: "h2", hostId: "h2", label: "beta" });
    const alpha = member({ root: "h3", hostId: "h3", label: "alpha" });
    expect(pickDefaultMember([beta, alpha], {})).toBe(alpha);
  });
});

describe("groupingKeyOf", () => {
  it("prefers origin_key over canonical_key", () => {
    expect(groupingKeyOf({ canonical_key: "a/b", display_name: "a/b", origin_key: "up/stream" })).toBe("up/stream");
    expect(groupingKeyOf(null)).toBeNull();
    expect(groupingKeyOf(undefined)).toBeNull();
  });
});
