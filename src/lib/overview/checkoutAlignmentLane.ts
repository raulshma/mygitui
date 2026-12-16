/**
 * Real lane factory for Checkout alignment (`checkoutAlignment.ts`).
 *
 * One handle per Checkout:
 * - local plain path → `openRepo` transient session (or an existing tab /
 *   warmed repo id), commands via `repoCommand` (Local-Host proxy or
 *   in-process engine, exactly like batch);
 * - legacy Device (`ssh://…`) → `remoteRepoOpen` transient session, same
 *   command lane (the backend's SSH poller owns the repo id);
 * - paired Host (`host://…`) → a daemon Session opened with
 *   `hostOpenSession`, every command sent as a session-framed
 *   `protocolRequest` to that Host. A Session that already existed (open
 *   tab / another Client) is borrowed and never closed; a Session this
 *   factory opened is detached (presence only — the Session itself stays
 *   Host-side, per ADR 0009 detach/attach).
 *
 * Safety bundles land in the Client-side secure location on every lane:
 * local/device bundles stream straight to the Client path; paired-Host
 * bundles are created Host-side under `.git/mygitui-align/`, verified
 * there, then relayed back through `hostRelayExport`.
 */

import {
  archiveSpec,
  bundleVerifyFile,
  closeRepo,
  cloneRepo,
  createEntry,
  deviceCloneCheckout,
  hostRelayExport,
  hostRelayImport,
  machineUploadToDevice,
  openRepo,
  readFile,
  remoteRepoOpen,
  repoCommand,
  statFile,
  streamLog,
  writeFile,
} from "$lib/ipc/client";
import {
  hostCloneCheckout,
  hostCreateDir,
  hostOpenSession,
  hostRemovePath,
  hostSessions,
  protocolRequest,
} from "$lib/ipc/hosts";
import type { LogFilter, LogPage, RepoStatus } from "$lib/ipc/types";
import { parseHostUri, parseSshUri, tabStore } from "$lib/stores/tabs.svelte";
import { machineCreate, machineWrite } from "$lib/machines/client";
import type { MachineRef } from "$lib/machines/types";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import {
  isRelayBasename,
  RELAY_MAX_BYTES,
  RELAY_MAX_FILES,
} from "$lib/stores/hostClone";
import type {
  AlignmentCheckoutRef,
  AlignmentDeps,
  LaneHandle,
} from "./checkoutAlignment";

function transferId(prefix: string): string {
  return `${prefix}-${Date.now()}-${Math.floor(Math.random() * 1e6).toString(36)}`;
}

function basenameOf(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

function dirnameOf(path: string): string {
  const idx = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  return idx > 0 ? path.slice(0, idx) : path;
}

async function logRangeViaStream(
  repoId: string,
  fromExclusive: string,
  toInclusive: string,
): Promise<string[]> {
  const filter: LogFilter = {
    regex: false,
    refs: [toInclusive],
    follow: false,
    exclude_refs: fromExclusive ? [fromExclusive] : [],
    limit: 1000,
  };
  const shas: string[] = [];
  await streamLog(
    repoId,
    filter,
    (page: LogPage) => {
      for (const commit of page.commits) shas.push(commit.sha);
    },
    `align-log-${repoId}`,
  );
  // Streamed newest-first; rebase/cherry-pick replay oldest-first.
  return shas.reverse();
}

async function logRangeViaHost(
  handle: LaneHandle,
  fromExclusive: string,
  toInclusive: string,
): Promise<string[]> {
  const filter: LogFilter = {
    regex: false,
    refs: [toInclusive],
    follow: false,
    exclude_refs: fromExclusive ? [fromExclusive] : [],
    limit: 1000,
  };
  const result = await handle.invoke<unknown>("repo_log_stream", {
    repo_id: handle.repoId,
    filter,
  });
  const pages: LogPage[] = [];
  if (result && typeof result === "object") {
    const rec = result as Record<string, unknown>;
    if (Array.isArray(rec.pages)) pages.push(...(rec.pages as LogPage[]));
    else if (Array.isArray(rec.commits)) pages.push(result as LogPage);
  }
  const shas: string[] = [];
  for (const page of pages) for (const commit of page.commits) shas.push(commit.sha);
  return shas.reverse();
}

let sharedDefaultDeps: AlignmentDeps | null = null;

/** Process-wide default deps (the wizard reads this through a `$derived`). */
export function getDefaultAlignmentDeps(): AlignmentDeps {
  sharedDefaultDeps ??= createDefaultAlignmentDeps();
  return sharedDefaultDeps;
}

export function createDefaultAlignmentDeps(): AlignmentDeps {
  const open = async (ref: AlignmentCheckoutRef): Promise<LaneHandle> => {
    const hostParsed = parseHostUri(ref.root);
    const sshParsed = parseSshUri(ref.root);
    const lane = hostParsed ? "host" : sshParsed ? "device" : "local";
    const checkoutPath = ref.path;

    // Already-open tab: borrow its session/id, never close.
    const tab = ref.repoId
      ? tabStore.tabs.find((t) => t.id === ref.repoId && t.openError === null)
      : tabStore.tabs.find((t) => t.root === ref.root && t.openError === null);
    if (tab) {
      const hostId = tab.hostId ?? hostParsed?.hostId ?? null;
      const invoke = <T,>(op: string, args: Record<string, unknown>): Promise<T> =>
        hostId
          ? (protocolRequest(hostId, op, args, tab.sessionId ?? undefined) as Promise<T>)
          : repoCommand<T>(op, args);
      const handle: LaneHandle = {
        ref,
        repoId: tab.id,
        lane,
        hostId: hostId ?? null,
        deviceId: tab.deviceId ?? sshParsed?.deviceId ?? null,
        sessionId: tab.sessionId ?? null,
        checkoutPath,
        invoke,
        logRange: (from, to) =>
          hostId ? logRangeViaHost(handle, from, to) : logRangeViaStream(tab.id, from, to),
        close: async () => {},
      };
      return handle;
    }

    if (ref.repoId && lane !== "host") {
      // Warmed Overview session (local/Device): reuse, never close.
      const handle: LaneHandle = {
        ref,
        repoId: ref.repoId,
        lane,
        hostId: null,
        deviceId: sshParsed?.deviceId ?? null,
        sessionId: null,
        checkoutPath,
        invoke: (op, args) => repoCommand(op, args),
        logRange: (from, to) => logRangeViaStream(ref.repoId!, from, to),
        close: async () => {},
      };
      return handle;
    }

    if (lane === "host" && hostParsed) {
      const { hostId } = hostParsed;
      // Borrowed when a Session for this Checkout already exists (open tab
      // on another Client, live session): hostSessions lists them.
      let borrowed = false;
      try {
        const checkoutId = hostCheckouts.entries[hostId]?.checkouts.find(
          (c) => c.path === checkoutPath,
        )?.checkout_id;
        if (checkoutId) {
          const sessions = await hostSessions(hostId);
          borrowed = sessions.sessions.some(
            (s) => s.checkout_id === checkoutId && !s.closed,
          );
        }
      } catch {
        borrowed = false;
      }
      const opened = await hostOpenSession(hostId, checkoutPath);
      const repoId = opened.repoInfo.repo_id;
      const sessionId = opened.sessionId;
      const handle: LaneHandle = {
        ref,
        repoId,
        lane,
        hostId,
        deviceId: null,
        sessionId,
        checkoutPath,
        invoke: (op, args) =>
          protocolRequest(hostId, op, args, sessionId) as Promise<never>,
        logRange: (from, to) => logRangeViaHost(handle, from, to),
        close: async () => {
          if (borrowed) return;
          // Detach presence only; closing would kill buffers/terminals a
          // future attach expects to find (ADR 0009).
          try {
            await protocolRequest(hostId, "session.detach", { sessionId });
          } catch {
            // Best-effort.
          }
        },
      };
      return handle;
    }

    if (lane === "device" && sshParsed) {
      const info = await remoteRepoOpen(sshParsed.deviceId, checkoutPath);
      const repoId = info.repo_id;
      const handle: LaneHandle = {
        ref,
        repoId,
        lane,
        hostId: null,
        deviceId: sshParsed.deviceId,
        sessionId: null,
        checkoutPath,
        invoke: (op, args) => repoCommand(op, args),
        logRange: (from, to) => logRangeViaStream(repoId, from, to),
        close: async () => {
          await closeRepo(repoId).catch(() => {});
        },
      };
      return handle;
    }

    const info = await openRepo(checkoutPath);
    const repoId = info.repo_id;
    const handle: LaneHandle = {
      ref,
      repoId,
      lane: "local",
      hostId: null,
      deviceId: null,
      sessionId: null,
      checkoutPath,
      invoke: (op, args) => repoCommand(op, args),
      logRange: (from, to) => logRangeViaStream(repoId, from, to),
      close: async () => {
        await closeRepo(repoId).catch(() => {});
      },
    };
    return handle;
  };

  const bundle: AlignmentDeps["bundle"] = async (handle, opts) => {
    if (handle.lane === "host" && handle.hostId) {
      // Create Host-side under .git/, verify there, relay back to the
      // Client secure location, then clean the Host copy up.
      // `git bundle create` cannot make the parent dir (QA-ALIGN-5).
      const hostDir = `${handle.checkoutPath}/.git/mygitui-align`;
      await hostCreateDir(handle.hostId, hostDir);
      const hostPath = `${hostDir}/${basenameOf(opts.clientPath)}`;
      await handle.invoke("repo_bundle", {
        repo_id: handle.repoId,
        out_path: hostPath,
        refs: opts.refs,
        all: opts.all,
      });
      let verified = false;
      try {
        verified = await handle.invoke<boolean>("repo_bundle_verify", {
          repo_id: handle.repoId,
          path: hostPath,
        });
      } catch {
        verified = false;
      }
      await hostRelayExport(
        handle.hostId,
        [hostPath],
        dirnameOf(opts.clientPath),
        transferId("align-bundle"),
        "overwrite",
        false,
      );
      await hostRemovePath(handle.hostId, hostPath).catch(() => false);
      return {
        path: opts.clientPath,
        verified,
        detail: verified ? undefined : "bundle created on Host; verify unavailable",
      };
    }
    // The Client-side run folder may not exist yet (first bundle of the
    // run); older daemons' `git bundle create` cannot make it (QA-ALIGN-5).
    await machineCreate({ kind: "local" }, dirnameOf(opts.clientPath), "dir").catch(
      () => undefined,
    );
    await handle.invoke("repo_bundle", {
      repo_id: handle.repoId,
      out_path: opts.clientPath,
      refs: opts.refs,
      all: opts.all,
    });
    if (handle.lane === "device") {
      // The bundle bytes streamed to this Client path; verify the file
      // Client-side (throwaway empty repo — exact for --all Safety
      // bundles). Partial transfer bundles are proven by fetching them
      // on the target, so they report unverified here with that detail.
      if (!opts.all) {
        return {
          path: opts.clientPath,
          verified: false,
          detail:
            "partial bundle — verified by fetching it on the target, not at creation",
        };
      }
      let verified = false;
      try {
        verified = await bundleVerifyFile(opts.clientPath);
      } catch {
        verified = false;
      }
      return {
        path: opts.clientPath,
        verified,
        detail: verified
          ? undefined
          : "Client-side bundle verify failed (git bundle verify in throwaway repo)",
      };
    }
    let verified = false;
    try {
      verified = await handle.invoke<boolean>("repo_bundle_verify", {
        repo_id: handle.repoId,
        path: opts.clientPath,
      });
    } catch {
      verified = false;
    }
    return { path: opts.clientPath, verified };
  };

  const relayBundleToTarget: AlignmentDeps["relayBundleToTarget"] = async (
    target,
    clientBundlePath,
    refspecs,
  ) => {
    if (target.lane === "host" && target.hostId) {
      const hostDir = `${target.checkoutPath}/.git/mygitui-align`;
      await hostCreateDir(target.hostId, hostDir);
      await hostRelayImport(
        target.hostId,
        [clientBundlePath],
        hostDir,
        "",
        transferId("align-relay"),
        "overwrite",
      );
      const hostPath = `${hostDir}/${basenameOf(clientBundlePath)}`;
      await target.invoke("repo_fetch_bundle", {
        repo_id: target.repoId,
        bundle_path: hostPath,
        refspecs,
      });
      await hostRemovePath(target.hostId, hostPath).catch(() => false);
      return;
    }
    if (target.lane === "device" && target.deviceId) {
      const deviceDir = `${target.checkoutPath}/.git/mygitui-align`;
      await createEntry(target.repoId, ".git/mygitui-align", "dir").catch(() => {});
      await machineUploadToDevice(
        target.deviceId,
        [clientBundlePath],
        deviceDir,
        transferId("align-upload"),
        "overwrite",
        target.repoId,
        "to_repo",
      );
      await target.invoke("repo_fetch_bundle", {
        repo_id: target.repoId,
        bundle_path: `${deviceDir}/${basenameOf(clientBundlePath)}`,
        refspecs,
      });
      return;
    }
    await target.invoke("repo_fetch_bundle", {
      repo_id: target.repoId,
      bundle_path: clientBundlePath,
      refspecs,
    });
  };

  const archiveDirty: AlignmentDeps["archiveDirty"] = async (handle, clientPath) => {
    // Archive the just-created stash tree (tracked dirty content). The
    // lane's `archive` op writes `clientPath` on the executing machine;
    // Host targets archive Host-side then relay back like bundles.
    if (handle.lane === "host" && handle.hostId) {
      const hostDir = `${handle.checkoutPath}/.git/mygitui-align`;
      await hostCreateDir(handle.hostId, hostDir);
      const hostPath = `${hostDir}/${basenameOf(clientPath)}`;
      await handle.invoke("archive", {
        repo_id: handle.repoId,
        spec: "stash@{0}",
        format: "zip",
        destination: hostPath,
      });
      await hostRelayExport(
        handle.hostId,
        [hostPath],
        dirnameOf(clientPath),
        transferId("align-archive"),
        "overwrite",
        false,
      );
      await hostRemovePath(handle.hostId, hostPath).catch(() => false);
      return clientPath;
    }
    await machineCreate({ kind: "local" }, dirnameOf(clientPath), "dir").catch(
      () => undefined,
    );
    await archiveSpec(handle.repoId, "stash@{0}", "zip", clientPath);
    return clientPath;
  };

  const relayEnv: AlignmentDeps["relayEnv"] = async (source, target, overwrite) => {
    const status = await source.invoke<RepoStatus>("repo_status", {
      repo_id: source.repoId,
      include_ignored: true,
    });
    const candidates = [
      ...new Set(
        status.entries
          .filter((e) => e.worktree === "ignored" && !e.path.endsWith("/"))
          .map((e) => e.path)
          .filter((p) => isRelayBasename(p.split("/").pop() ?? ""))
          .filter((p) => !p.split("/").includes(".git")),
      ),
    ].sort();
    const relayed: string[] = [];
    const skipped: string[] = [];
    let totalBytes = 0;
    for (const path of candidates) {
      if (relayed.length >= RELAY_MAX_FILES) {
        skipped.push(path);
        continue;
      }
      try {
        if (!overwrite) {
          try {
            await target.invoke("repo_stat_file", { repo_id: target.repoId, path });
            skipped.push(path);
            continue;
          } catch {
            // Missing on target: relay proceeds.
          }
        }
        let bytes: Uint8Array<ArrayBuffer>;
        if (source.lane === "host" && source.hostId) {
          const payload = (await source.invoke<unknown>("repo_read_file", {
            repo_id: source.repoId,
            path,
          })) as { contentB64?: string; content_b64?: string } | null;
          const b64 = payload?.contentB64 ?? payload?.content_b64;
          if (!b64) {
            skipped.push(path);
            continue;
          }
          const bin = atob(b64);
          bytes = new Uint8Array(bin.length);
          for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        } else {
          bytes = await readFile(source.repoId, path);
          if (bytes.length === 0) {
            skipped.push(path);
            continue;
          }
        }
        if (totalBytes + bytes.length > RELAY_MAX_BYTES) {
          skipped.push(path);
          continue;
        }
        totalBytes += bytes.length;
        let expectedMtime: number | null = 0;
        if (overwrite) {
          try {
            const meta = await statFile(target.repoId, path);
            expectedMtime = meta.mtime_ms;
          } catch {
            expectedMtime = 0;
          }
        }
        if (target.lane === "host" && target.hostId) {
          let b64 = "";
          const CHUNK = 0x8000;
          for (let i = 0; i < bytes.length; i += CHUNK) {
            b64 += btoa(String.fromCharCode(...bytes.subarray(i, i + CHUNK)));
          }
          await target.invoke("repo_write_file", {
            repo_id: target.repoId,
            path,
            content_b64: b64,
            expected_mtime: expectedMtime,
          });
        } else {
          await writeFile(target.repoId, path, bytes, expectedMtime);
        }
        relayed.push(path);
      } catch {
        skipped.push(path);
      }
    }
    return { relayed, skipped };
  };

  const cloneMissing: AlignmentDeps["cloneMissing"] = async (_source, target, args) =>
    cloneMissingOnLane(target.root, args);

  const leaveReportCopy: NonNullable<AlignmentDeps["leaveReportCopy"]> = async (
    ref,
    destPath,
    markdown,
  ) => {
    const hostParsed = parseHostUri(ref.root);
    const sshParsed = parseSshUri(ref.root);
    const machineRef: MachineRef = hostParsed
      ? { kind: "host", hostId: hostParsed.hostId }
      : sshParsed
        ? { kind: "device", deviceId: sshParsed.deviceId }
        : { kind: "local" };
    try {
      await machineCreate(machineRef, dirnameOf(destPath), "dir");
    } catch (err) {
      // The Host/Device machine-files create errors AlreadyExists when
      // the dir is already there (e.g. from an earlier run's bundle
      // work); the write below is the real test (QA-ALIGN-19).
      if (!/already exists/i.test(err instanceof Error ? err.message : String(err))) throw err;
    }
    await machineWrite(
      machineRef,
      destPath,
      new TextEncoder().encode(markdown),
      null,
      null,
    );
    return destPath;
  };

  return {
    open,
    bundle,
    relayBundleToTarget,
    archiveDirty,
    relayEnv,
    cloneMissing,
    leaveReportCopy,
    now: () => Date.now(),
    sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  };
}

/**
 * Clone-missing onto a paired Host / Device target lane (the engine's
 * `cloneMissing` receives the source handle; the destination lane is a
 * different machine). The wizard's clone-missing mode calls this directly
 * per missing target instead of through the engine step.
 */
export async function cloneMissingOnLane(
  targetRoot: string,
  args: { url: string; destination: string; repositoryKey: string | null },
): Promise<{ path: string }> {
  const hostParsed = parseHostUri(targetRoot);
  if (hostParsed) {
    const result = await hostCloneCheckout(hostParsed.hostId, {
      url: args.url,
      destination: args.destination,
      repositoryKey: args.repositoryKey,
    });
    return { path: result.path };
  }
  const sshParsed = parseSshUri(targetRoot);
  if (sshParsed) {
    const result = await deviceCloneCheckout(sshParsed.deviceId, {
      url: args.url,
      destination: args.destination,
      repositoryKey: args.repositoryKey,
    });
    return { path: result.path };
  }
  const path = await cloneRepo(args.url, args.destination);
  return { path };
}
