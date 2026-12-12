import { expect, test, type Page } from "@playwright/test";
import {
  historyCommands,
  installTauriMock,
  linearLog,
  seedStorage,
  SESSION_KEY,
  trackErrors,
} from "./tauri-mock";

/**
 * Clicking a change INSIDE a submodule (the embedded accordion in the
 * Changes panel) must open that file's diff — streamed from the submodule's
 * own repo id — and keep the submodule accordion on screen.
 *
 * Regression: RepoView's repo-switch wipe effect incidentally tracked
 * `diffRepoId` (read by `cancelDiffStream()` inside the wipe), so opening
 * a diff re-ran the wipe: it reset `hasSubmodules` (the accordion collapsed
 * to the flat list until a manual refresh) and bumped the diff-stream
 * token, cancelling the stream the click had just started — the diff never
 * opened. Cross-repo diff tabs (path-keyed, no repo identity) compounded
 * it: the submodule open appended to the auto-opened main-repo tab set.
 *
 * The page-side simulator models the real backend contract (repo_open
 * dedupes by root with a fresh id per root, repo_status/submodules reject
 * unknown ids) over the static Tauri mock (see
 * remote-submodule-open.spec.ts for the remote twin).
 */

const MAIN_ROOT = "/tmp/repo";
const SUB_ROOT = "/tmp/repo/child";

/** One-page diff for the submodule's `src/sub.ts`. */
const SUB_PAGE = [
  {
    path: "src/sub.ts",
    old_path: null,
    status: "modified",
    binary: false,
    is_image: false,
    additions: 1,
    deletions: 0,
    hunks: [
      {
        old_start: 1,
        new_start: 1,
        lines: [
          { old_no: 1, new_no: 1, origin: " ", text: "export const sub = 1;", highlights: [] },
          { old_no: null, new_no: 2, origin: "+", text: "SUB_DIFF_LINE", highlights: [] },
        ],
      },
    ],
  },
];

async function installSim(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const internals = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    const orig = internals.invoke.bind(internals);
    const byRoot = new Map<string, string>();
    const rootById = new Map<string, string>();
    const closed: string[] = [];
    let counter = 0;
    (window as unknown as Record<string, unknown>).__SUBMODULE_SIM__ = {
      idFor(root: string): string | undefined {
        return byRoot.get(root);
      },
      closed,
    };
    const statusFor = (root: string) => {
      const base = {
        branch: "main",
        head: "0123456789abcdef0123456789abcdef01234567",
        detached: false,
        ahead: 0,
        behind: 0,
        merging: false,
        rebasing: false,
        sequencer: false,
        bisecting: false,
      };
      if (root === "/tmp/repo") {
        // The superproject sees only the dirty gitlink.
        return {
          ...base,
          entries: [
            { path: "child", old_path: null, index: "unmodified", worktree: "modified" },
          ],
        };
      }
      if (root === "/tmp/repo/child") {
        return {
          ...base,
          entries: [
            { path: "src/sub.ts", old_path: null, index: "unmodified", worktree: "modified" },
          ],
        };
      }
      return { ...base, entries: [] };
    };
    internals.invoke = (cmd, args) => {
      const a = args ?? {};
      if (cmd === "repo_open") {
        const root = String(a.path ?? "");
        let id = byRoot.get(root);
        if (!id) {
          id = `sim-${counter++}`;
          byRoot.set(root, id);
          rootById.set(id, root);
        }
        return Promise.resolve({
          repo_id: id,
          root,
          name: root.split("/").filter(Boolean).pop() ?? root,
          bare: false,
          git_dir: `${root}/.git`,
        });
      }
      if (cmd === "repo_close") {
        const id = String(a.repo_id ?? "");
        closed.push(id);
        const root = rootById.get(id);
        rootById.delete(id);
        if (root) byRoot.delete(root);
        return Promise.resolve(null);
      }
      if (cmd === "repo_status") {
        const id = String(a.repo_id ?? "");
        const root = rootById.get(id);
        if (!root) return Promise.reject(new Error(`repo not open: ${id}`));
        return Promise.resolve(statusFor(root));
      }
      if (cmd === "submodules") {
        const id = String(a.repo_id ?? "");
        const root = rootById.get(id);
        if (!root) return Promise.reject(new Error(`repo not open: ${id}`));
        if (root !== "/tmp/repo") return Promise.resolve([]);
        return Promise.resolve([
          {
            path: "child",
            name: "child",
            url: "https://example.com/child.git",
            head_sha: "622213b622213b622213b622213b622213b622213b",
            recorded_sha: "622213b622213b622213b622213b622213b622213b",
            initialized: true,
            status: "modified content",
          },
        ]);
      }
      return orig(cmd, args);
    };
  });
}

test("clicking a submodule change opens its diff and keeps the accordion", async ({ page }) => {
  test.setTimeout(60_000);
  const tracked = trackErrors(page);
  const mock = await installTauriMock(page, {
    commands: { ...historyCommands({ ...linearLog(2), diff: [] }) },
  });
  await installSim(page);
  await seedStorage(page, {
    [SESSION_KEY]: JSON.stringify({ roots: [MAIN_ROOT], activeRoot: MAIN_ROOT }),
  });
  await page.goto("/");

  // Boot lands in submodule-accordion mode with the submodule's change
  // listed (the auto-opened main-repo gitlink diff must not collapse it).
  const subRow = page.locator('[data-row-key="child:changes:src/sub.ts"]');
  await expect(page.locator(".multi-repo-tree")).toBeVisible({ timeout: 20000 });
  await expect(subRow).toBeVisible();

  const subId = await page.evaluate(
    (root) =>
      (window as unknown as {
        __SUBMODULE_SIM__: { idFor(root: string): string | undefined };
      }).__SUBMODULE_SIM__.idFor(root),
    SUB_ROOT,
  );
  expect(subId, "submodule repo was opened for its status").toBeTruthy();

  // Serve the submodule file's diff page for the click's stream.
  await mock.setCommand("repo_diff_stream", SUB_PAGE);
  const streamsBefore = (await mock.callsOf("repo_diff_stream")).filter(
    (c) => c.consumer_id === "repo-diff",
  ).length;

  await subRow.click();

  // The diff opens: active tab is the submodule file, streamed from the
  // submodule's repo id, with the file's hunks on screen.
  await expect(page.locator(".editor .epath")).toHaveText("src/sub.ts");
  await expect(page.locator(".editor")).toContainText("SUB_DIFF_LINE");
  const streams = (await mock.callsOf("repo_diff_stream")).filter(
    (c) => c.consumer_id === "repo-diff",
  );
  expect(streams.length).toBeGreaterThan(streamsBefore);
  expect(streams[streams.length - 1]).toMatchObject({ repo_id: subId });

  // The submodule accordion is still there (no flat-mode collapse), and
  // the submodule backend handle was not closed under the open diff.
  await expect(page.locator(".multi-repo-tree")).toBeVisible();
  await expect(subRow).toBeVisible();
  const closed = await page.evaluate(
    () =>
      (window as unknown as { __SUBMODULE_SIM__: { closed: string[] } })
        .__SUBMODULE_SIM__.closed,
  );
  expect(closed).not.toContain(subId);

  expect(tracked.errors.filter((e) => e.includes("repo not open"))).toEqual([]);
});
