/**
 * Clone-on-target logic (ADR 0009 Phase 3): relay candidate filtering,
 * capped reads (local/Device via `readFile`, Host via daemon
 * `repo_read_file`), cache-sourced URL resolution, and destination
 * suggestion. The IPC client + hosts surfaces are mocked.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";
import { pickFolder, pickSaveFile, readFile, repoStatus } from "$lib/ipc/client";
import { protocolRequest } from "$lib/ipc/hosts";
import { tabStore } from "$lib/stores/tabs.svelte";
import { exportDestination } from "$lib/stores/exportDestination.svelte";
import type { StatusEntry } from "$lib/ipc/types";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import { repositoryIdentityCache } from "$lib/stores/repositoryIdentityCache.svelte";
import {
  RELAY_MAX_BYTES,
  RELAY_MAX_FILES,
  basenameOfHostPath,
  detectRelayCandidates,
  destinationFromPickedDir,
  isRelayBasename,
  isValidRelativeSuffix,
  parentHostPath,
  pickExistingFolderDestination,
  pickExportDestination,
  pickWorktreeDestination,
  relativeSuffixSegments,
  readRelayFiles,
  relayCandidatesFromStatus,
  sourceRemoteUrlForTab,
  suggestCloneDestination,
  suggestDeviceCloneDestination,
  type CloneSourceTab,
} from "./hostClone";

vi.mock("$lib/ipc/client", () => ({
  repoStatus: vi.fn(),
  readFile: vi.fn(),
  pickSaveFile: vi.fn(),
  pickFolder: vi.fn(),
  // The real shared helper (chunked btoa), inlined for the mock factory.
  bytesToBase64: (bytes: Uint8Array): string => {
    let binary = "";
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
      binary += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
    }
    return btoa(binary);
  },
}));

vi.mock("$lib/stores/tabs.svelte", () => ({
  tabStore: { tabs: [] as unknown[] },
  hostUri: (hostId: string, path: string) =>
    `host://${hostId}/${path.replace(/^\/+/, "")}`,
  parseSshUri: (uri: string) => {
    if (!uri.startsWith("ssh://")) return null;
    const rest = uri.slice("ssh://".length);
    const slash = rest.indexOf("/");
    if (slash <= 0) return null;
    const deviceId = rest.slice(0, slash);
    const path = rest.slice(slash);
    return deviceId !== "" && path !== "" ? { deviceId, path } : null;
  },
}));

vi.mock("$lib/ipc/hosts", () => ({
  protocolRequest: vi.fn(),
  hostSessions: vi.fn(async () => ({ sessions: [], checkouts: [], host_id: "h" })),
}));

const mockRepoStatus = vi.mocked(repoStatus);
const mockReadFile = vi.mocked(readFile);
const mockPickSaveFile = vi.mocked(pickSaveFile);
const mockPickFolder = vi.mocked(pickFolder);
const mockProtocolRequest = vi.mocked(protocolRequest);

function entry(path: string, worktree = "ignored"): StatusEntry {
  return { path, old_path: null, index: "ignored", worktree } as StatusEntry;
}

const baseTab: CloneSourceTab = {
  id: "tab-1",
  root: "/home/u/jellyplay",
  hostId: null,
  checkoutId: null,
  sessionId: null,
  checkoutPath: "/home/u/jellyplay",
  repositoryKey: "github.com/acme/jellyplay",
};

beforeEach(() => {
  (tabStore.tabs as unknown[]).length = 0;
  exportDestination.settle(null);
  mockPickSaveFile.mockReset();
  mockPickFolder.mockReset();
  mockRepoStatus.mockReset();
  mockReadFile.mockReset();
  mockProtocolRequest.mockReset();
  repositoryIdentityCache.clear();
  hostCheckouts.entries = {};
  hostCheckouts.labels = {};
});

describe("isRelayBasename", () => {
  it("matches the env family and rejects lookalikes", () => {
    expect(isRelayBasename(".env")).toBe(true);
    expect(isRelayBasename(".env.local")).toBe(true);
    expect(isRelayBasename(".envrc")).toBe(true);
    expect(isRelayBasename(".dev.vars")).toBe(true);
    expect(isRelayBasename(".dev.vars.local")).toBe(true);
    expect(isRelayBasename("env.example")).toBe(false);
    expect(isRelayBasename("notes.env.txt")).toBe(false);
    expect(isRelayBasename(".gitignore")).toBe(false);
  });
});

describe("relayCandidatesFromStatus", () => {
  it("keeps ignored env files only (sorted, deduped, no dirs)", () => {
    const candidates = relayCandidatesFromStatus([
      entry(".env"),
      entry(".env.local"),
      entry("apps/web/.dev.vars"),
      entry(".envrc"),
      entry("debug.log"),
      entry("src/.env", "untracked"),
      entry("node_modules/", "ignored"),
      entry(".git/.env"),
      entry(".env"),
    ]);
    expect(candidates).toEqual([".env", ".env.local", ".envrc", "apps/web/.dev.vars"]);
  });
});

describe("detectRelayCandidates", () => {
  it("asks for ignored entries and filters them", async () => {
    mockRepoStatus.mockResolvedValue({
      entries: [entry(".env"), entry("README.md", "unmodified")],
    } as never);
    await expect(detectRelayCandidates("tab-1")).resolves.toEqual([".env"]);
    expect(mockRepoStatus).toHaveBeenCalledWith("tab-1", undefined, {
      includeIgnored: true,
    });
  });
});

describe("readRelayFiles", () => {
  it("reads local files and base64-encodes them", async () => {
    mockReadFile.mockResolvedValue(new TextEncoder().encode("SECRET=1\n") as never);
    const { files, skipped } = await readRelayFiles(baseTab, [".env"]);
    expect(skipped).toEqual([]);
    expect(files).toHaveLength(1);
    expect(files[0]!.path).toBe(".env");
    expect(atob(files[0]!.contentB64)).toBe("SECRET=1\n");
  });

  it("reads Host-tab files through the daemon repo_read_file envelope", async () => {
    mockProtocolRequest.mockResolvedValue({
      contentB64: btoa("TOKEN=x\n"),
    } as never);
    const tab: CloneSourceTab = {
      ...baseTab,
      hostId: "host_a",
      sessionId: "sess-1",
      root: "host://host_a/home/u/jellyplay",
    };
    const { files, skipped } = await readRelayFiles(tab, [".env"]);
    expect(mockProtocolRequest).toHaveBeenCalledWith(
      "host_a",
      "repo_read_file",
      { repo_id: "tab-1", path: ".env" },
      "sess-1",
    );
    expect(files).toHaveLength(1);
    expect(skipped).toEqual([]);
  });

  it("skips missing/empty reads and failures per file", async () => {
    mockReadFile
      .mockResolvedValueOnce(new Uint8Array(0) as never)
      .mockRejectedValueOnce(new Error("boom"))
      .mockResolvedValueOnce(new TextEncoder().encode("ok") as never);
    const { files, skipped } = await readRelayFiles(baseTab, [
      ".env.missing",
      ".env.unreadable",
      ".env.local",
    ]);
    expect(files.map((f) => f.path)).toEqual([".env.local"]);
    expect(skipped).toEqual([".env.missing", ".env.unreadable"]);
  });

  it("enforces the file-count and byte caps", async () => {
    mockReadFile.mockResolvedValue(new TextEncoder().encode("x".repeat(64)) as never);
    const many = Array.from({ length: RELAY_MAX_FILES + 5 }, (_, i) => `.env.${i}`);
    const counted = await readRelayFiles(baseTab, many);
    expect(counted.files).toHaveLength(RELAY_MAX_FILES);
    expect(counted.skipped).toHaveLength(5);

    // One file bigger than the whole budget is skipped, smaller later
    // files still relay.
    mockReadFile.mockReset();
    const big = new Uint8Array(RELAY_MAX_BYTES + 16);
    mockReadFile
      .mockResolvedValueOnce(big as never)
      .mockResolvedValueOnce(new TextEncoder().encode("tiny") as never);
    const budgeted = await readRelayFiles(baseTab, [".env.big", ".env.small"]);
    expect(budgeted.files.map((f) => f.path)).toEqual([".env.small"]);
    expect(budgeted.skipped).toEqual([".env.big"]);
  });
});

describe("sourceRemoteUrlForTab", () => {
  it("prefers the tab's own Host checkout identity", () => {
    hostCheckouts.entries = {
      host_a: {
        fetchedAt: 1,
        online: true,
        error: null,
        sessions: [],
        checkouts: [
          {
            checkout_id: "co-a",
            path: "/home/u/jellyplay",
            display_name: "jellyplay",
            last_opened: "2026-01-01T00:00:00Z",
            identity: {
              canonical_key: "github.com/acme/jellyplay",
              display_name: "acme/jellyplay",
              remote_url: "git@github.com:acme/jellyplay.git",
            },
          },
        ],
      },
    };
    const url = sourceRemoteUrlForTab({
      ...baseTab,
      hostId: "host_a",
      checkoutId: "co-a",
      root: "host://host_a/home/u/jellyplay",
    });
    expect(url).toBe("git@github.com:acme/jellyplay.git");
  });

  it("falls back to the identity cache by root, then by repository key", () => {
    repositoryIdentityCache.record("/home/u/jellyplay", {
      canonical_key: "github.com/acme/jellyplay",
      display_name: "acme/jellyplay",
      remote_url: "https://github.com/acme/jellyplay.git",
    });
    expect(sourceRemoteUrlForTab(baseTab)).toBe(
      "https://github.com/acme/jellyplay.git",
    );

    repositoryIdentityCache.clear();
    repositoryIdentityCache.record("ssh://dev-1/home/u/jellyplay", {
      canonical_key: "github.com/acme/jellyplay",
      display_name: "acme/jellyplay",
      remote_url: "ssh://git@github.com/acme/jellyplay.git",
    });
    expect(sourceRemoteUrlForTab(baseTab)).toBe(
      "ssh://git@github.com/acme/jellyplay.git",
    );
  });

  it("returns null when nothing is cached", () => {
    expect(sourceRemoteUrlForTab(baseTab)).toBeNull();
  });
});

describe("Host path picker helpers", () => {
  it("basenameOfHostPath handles both separators and roots", () => {
    expect(basenameOfHostPath("/home/u/jellyplay")).toBe("jellyplay");
    expect(basenameOfHostPath("/home/u/jellyplay/")).toBe("jellyplay");
    expect(basenameOfHostPath("C:\\repos\\jellyplay")).toBe("jellyplay");
    expect(basenameOfHostPath("/")).toBe("");
    expect(basenameOfHostPath("C:\\")).toBe("C:");
  });

  it("parentHostPath walks to the root then stops", () => {
    expect(parentHostPath("/home/u/jellyplay")).toBe("/home/u");
    expect(parentHostPath("/jellyplay")).toBe("/");
    expect(parentHostPath("/")).toBeNull();
    expect(parentHostPath("C:\\repos\\jellyplay")).toBe("C:\\repos");
    expect(parentHostPath("C:\\repos")).toBe("C:\\");
    expect(parentHostPath("C:\\")).toBeNull();
    expect(parentHostPath("relative/path")).toBe("relative");
  });

  it("destinationFromPickedDir appends the leaf unless already there", () => {
    expect(destinationFromPickedDir("/home/u/projects", "jellyplay")).toBe(
      "/home/u/projects/jellyplay",
    );
    expect(destinationFromPickedDir("/home/u/jellyplay", "jellyplay")).toBe(
      "/home/u/jellyplay",
    );
    expect(destinationFromPickedDir("C:\\repos", "jellyplay")).toBe(
      "C:\\repos\\jellyplay",
    );
    expect(destinationFromPickedDir("/", "jellyplay")).toBe("/jellyplay");
    expect(destinationFromPickedDir("/home/u", "")).toBe("/home/u");
  });

  it("relativeSuffixSegments validates multi-segment suffixes", () => {
    expect(relativeSuffixSegments("new/nested/repo")).toEqual([
      "new",
      "nested",
      "repo",
    ]);
    expect(relativeSuffixSegments("new\\nested")).toEqual(["new", "nested"]);
    expect(relativeSuffixSegments("repo/")).toEqual(["repo"]);
    expect(isValidRelativeSuffix("a/b")).toBe(true);
    expect(isValidRelativeSuffix("../escape")).toBe(false);
    expect(isValidRelativeSuffix("a/../b")).toBe(false);
    expect(isValidRelativeSuffix("/absolute")).toBe(false);
    expect(isValidRelativeSuffix("C:\\abs")).toBe(false);
    expect(isValidRelativeSuffix(".git/evil")).toBe(false);
    expect(isValidRelativeSuffix("")).toBe(false);
    expect(isValidRelativeSuffix("   ")).toBe(false);
    expect(isValidRelativeSuffix("./repo")).toBe(false);
  });

  it("destinationFromPickedDir joins multi-segment suffixes in the dir's style", () => {
    expect(destinationFromPickedDir("/home/u/projects", "new/nested/repo")).toBe(
      "/home/u/projects/new/nested/repo",
    );
    expect(destinationFromPickedDir("C:\\repos", "new\\nested\\repo")).toBe(
      "C:\\repos\\new\\nested\\repo",
    );
    expect(destinationFromPickedDir("/home/u/projects", "new\\nested")).toBe(
      "/home/u/projects/new/nested",
    );
    // Invalid suffixes yield the directory unchanged (picker disables).
    expect(destinationFromPickedDir("/home/u/projects", "../escape")).toBe(
      "/home/u/projects",
    );
  });
});

describe("suggestCloneDestination", () => {
  it("sits beside the target's first checkout, else beside the source", () => {
    hostCheckouts.entries = {
      host_b: {
        fetchedAt: 1,
        online: true,
        error: null,
        sessions: [],
        checkouts: [
          {
            checkout_id: "co-b",
            path: "/srv/repos/other",
            display_name: "other",
            last_opened: "2026-01-01T00:00:00Z",
            identity: null,
          },
        ],
      },
    };
    expect(suggestCloneDestination("host_b", "/home/u/jellyplay", "jellyplay")).toBe(
      "/srv/repos/jellyplay",
    );
    expect(suggestCloneDestination("host_unknown", "/home/u/jellyplay", "jellyplay")).toBe(
      "/home/u/jellyplay",
    );
    expect(
      suggestCloneDestination("host_unknown", "C:\\repos\\jellyplay", "jellyplay"),
    ).toBe("C:\\repos\\jellyplay");
  });
});

describe("pickExportDestination", () => {
  const FILTERS = [{ name: "Zip archive", extensions: ["zip"] }];

  it("opens the Host picker for a paired-Host tab (no native save dialog)", async () => {
    (tabStore.tabs as unknown[]).push({
      id: "repo-host",
      root: "host://host_a/home/u/jellyplay",
      hostId: "host_a",
      checkoutId: "co-a",
      checkoutPath: "/home/u/jellyplay",
    });
    hostCheckouts.labels = { host_a: "minipc" };

    const pending = pickExportDestination({
      repoId: "repo-host",
      title: "Export archive",
      defaultFilename: "archive.zip",
      filters: FILTERS,
    });

    expect(exportDestination.request).toEqual({
      hostId: "host_a",
      label: "minipc",
      suggestedPath: "/home/u/archive.zip",
      title: "Export archive",
      suffixMode: "file-name",
    });
    expect(mockPickSaveFile).not.toHaveBeenCalled();

    exportDestination.settle("/home/u/archive.zip");
    await expect(pending).resolves.toBe("/home/u/archive.zip");
    expect(exportDestination.request).toBeNull();
  });

  it("uses the native save dialog for local tabs", async () => {
    (tabStore.tabs as unknown[]).push({
      id: "repo-1",
      root: "/home/u/jellyplay",
      hostId: null,
    });
    mockPickSaveFile.mockResolvedValue("C:/out/archive.zip");

    await expect(
      pickExportDestination({
        repoId: "repo-1",
        title: "Export archive",
        defaultFilename: "archive.zip",
        filters: FILTERS,
      }),
    ).resolves.toBe("C:/out/archive.zip");
    expect(mockPickSaveFile).toHaveBeenCalledWith(
      "Export archive",
      "archive.zip",
      FILTERS,
    );
    expect(exportDestination.request).toBeNull();
  });

  it("uses the native save dialog for Device tabs (bytes stream back) and unknown repos", async () => {
    (tabStore.tabs as unknown[]).push({
      id: "repo-dev",
      root: "ssh://dev-1/home/u/jellyplay",
      hostId: null,
      deviceId: "dev-1",
    });
    mockPickSaveFile.mockResolvedValue("/tmp/a.zip");

    await expect(
      pickExportDestination({
        repoId: "repo-dev",
        title: "Export archive",
        defaultFilename: "archive.zip",
        filters: FILTERS,
      }),
    ).resolves.toBe("/tmp/a.zip");
    await expect(
      pickExportDestination({
        repoId: "repo-gone",
        title: "Export archive",
        defaultFilename: "archive.zip",
        filters: FILTERS,
      }),
    ).resolves.toBe("/tmp/a.zip");
    expect(exportDestination.request).toBeNull();
  });
});

describe("pickWorktreeDestination", () => {
  it("opens the Host picker in folder mode for a paired-Host tab (no native folder dialog)", async () => {
    (tabStore.tabs as unknown[]).push({
      id: "repo-host",
      root: "host://host_a/home/u/jellyplay",
      hostId: "host_a",
      checkoutId: "co-a",
      checkoutPath: "/home/u/jellyplay",
    });
    hostCheckouts.labels = { host_a: "minipc" };

    const pending = pickWorktreeDestination({
      repoId: "repo-host",
      leafName: "feature",
    });

    expect(exportDestination.request).toEqual({
      hostId: "host_a",
      label: "minipc",
      suggestedPath: "/home/u/feature",
      title: "Worktree folder",
      suffixMode: "folder-path",
    });
    expect(mockPickFolder).not.toHaveBeenCalled();

    exportDestination.settle("/srv/wts/feature");
    await expect(pending).resolves.toBe("/srv/wts/feature");
    expect(exportDestination.request).toBeNull();
  });

  it("falls back to a <repo>-worktree leaf when the caller suggests none", async () => {
    (tabStore.tabs as unknown[]).push({
      id: "repo-host",
      root: "host://host_a/home/u/jellyplay",
      hostId: "host_a",
      checkoutId: "co-a",
      checkoutPath: "/home/u/jellyplay",
    });

    const pending = pickWorktreeDestination({ repoId: "repo-host", leafName: " " });
    expect(exportDestination.request?.suggestedPath).toBe(
      "/home/u/jellyplay-worktree",
    );

    exportDestination.settle(null);
    await expect(pending).resolves.toBeNull();
  });

  it("uses the native folder picker for local, Device and unknown tabs", async () => {
    (tabStore.tabs as unknown[]).push(
      { id: "repo-1", root: "/home/u/jellyplay", hostId: null },
      {
        id: "repo-dev",
        root: "ssh://dev-1/home/u/jellyplay",
        hostId: null,
        deviceId: "dev-1",
      },
    );
    mockPickFolder.mockResolvedValue("/tmp/picked-wt");

    await expect(
      pickWorktreeDestination({ repoId: "repo-1", leafName: "feature" }),
    ).resolves.toBe("/tmp/picked-wt");
    await expect(
      pickWorktreeDestination({ repoId: "repo-dev", leafName: "feature" }),
    ).resolves.toBe("/tmp/picked-wt");
    await expect(
      pickWorktreeDestination({ repoId: "repo-gone", leafName: "feature" }),
    ).resolves.toBe("/tmp/picked-wt");
    expect(mockPickFolder).toHaveBeenCalledTimes(3);
    expect(exportDestination.request).toBeNull();
  });
});

describe("pickExistingFolderDestination", () => {
  it("opens the Host picker in existing-folder mode for a paired-Host tab (no native dialog)", async () => {
    (tabStore.tabs as unknown[]).push({
      id: "repo-host",
      root: "host://host_a/home/u/jellyplay",
      hostId: "host_a",
      checkoutId: "co-a",
      checkoutPath: "/home/u/jellyplay",
    });
    hostCheckouts.labels = { host_a: "minipc" };

    const pending = pickExistingFolderDestination({
      repoId: "repo-host",
      title: "Choose destination folder",
    });

    // Suggested folder is the Checkout's parent (exists on the Host);
    // existing-folder mode opens inside it.
    expect(exportDestination.request).toEqual({
      hostId: "host_a",
      label: "minipc",
      suggestedPath: "/home/u",
      title: "Choose destination folder",
      suffixMode: "existing-folder",
    });
    expect(mockPickFolder).not.toHaveBeenCalled();

    exportDestination.settle("/home/u/downloads");
    await expect(pending).resolves.toBe("/home/u/downloads");
    expect(exportDestination.request).toBeNull();
  });

  it("uses the native folder picker (with the caller's title) for local, Device and unknown tabs", async () => {
    (tabStore.tabs as unknown[]).push(
      { id: "repo-1", root: "/home/u/jellyplay", hostId: null },
      {
        id: "repo-dev",
        root: "ssh://dev-1/home/u/jellyplay",
        hostId: null,
        deviceId: "dev-1",
      },
    );
    mockPickFolder.mockResolvedValue("/tmp/downloads");

    for (const repoId of ["repo-1", "repo-dev", "repo-gone"]) {
      await expect(
        pickExistingFolderDestination({
          repoId,
          title: "Choose destination folder",
        }),
      ).resolves.toBe("/tmp/downloads");
    }
    expect(mockPickFolder).toHaveBeenCalledTimes(3);
    expect(mockPickFolder).toHaveBeenCalledWith("Choose destination folder");
    expect(exportDestination.request).toBeNull();
  });
});

describe("suggestDeviceCloneDestination", () => {
  it("anchors beside a known Device checkout from the identity cache", () => {
    repositoryIdentityCache.entries = {
      "ssh://dev-1/srv/code/other": {
        canonical_key: "github.com/o/other",
        display_name: "o/other",
        remote_url: "git@github.com:o/other.git",
      } as never,
      "/home/u/jellyplay": {
        canonical_key: "github.com/o/jellyplay",
        display_name: "o/jellyplay",
        remote_url: "git@github.com:o/jellyplay.git",
      } as never,
    };

    expect(
      suggestDeviceCloneDestination("dev-1", "/home/u/jellyplay", "jellyplay"),
    ).toBe("/srv/code/jellyplay");
  });

  it("anchors beside an open tab on that device, else beside the source", () => {
    (tabStore.tabs as unknown[]).push({
      id: "tab-dev",
      root: "ssh://dev-2/home/u/work/app",
      deviceId: "dev-2",
      hostId: null,
      checkoutPath: "/home/u/work/app",
    });

    expect(
      suggestDeviceCloneDestination("dev-2", "/home/u/jellyplay", "jellyplay"),
    ).toBe("/home/u/work/jellyplay");
    expect(
      suggestDeviceCloneDestination("dev-unknown", "/home/u/jellyplay", "jellyplay"),
    ).toBe("/home/u/jellyplay");
  });
});
