import { expect, test } from "@playwright/test";
import {
  installTauriMock,
  seedStorage,
  trackErrors,
} from "./tauri-mock";

/**
 * Overview keep-alive regression (improvement plan task 0.1): showing the
 * Overview over open tabs must NOT unmount the workspace. `RepoView`'s
 * unmount cleanup disposes every terminal and drops dirty editor buffers,
 * so the Overview round-trip used to kill both. The contract pinned here:
 * while the Overview shows, `.repo-workspace` stays in the DOM (hidden via
 * `display:none` on the wrapper); toggling back reveals the SAME node
 * (probe marker preserved, like repo-switch-smoothness.spec.ts) with no
 * chunk-loading flash. DOM presence + same-node is the harness-level proxy
 * for "terminals and buffers survived" — an unmount is what kills both.
 *
 * Two tabs are seeded (same shape as repo-switch-smoothness.spec.ts) so the
 * workspace is genuinely open when the Overview overlays it.
 */

const SESSION = {
  roots: ["/tmp/repo", "ssh://dev1/tmp/other"],
  activeRoot: "/tmp/repo",
};

const DIFF_PAGE = [
  {
    path: "src/app.ts",
    old_path: null,
    binary: false,
    is_image: false,
    additions: 2,
    deletions: 1,
    hunks: [
      {
        old_start: 1,
        new_start: 1,
        lines: [
          { old_no: 1, new_no: 1, origin: " ", text: "export const app = 1;", highlights: [] },
          { old_no: 2, new_no: null, origin: "-", text: "export const old = 2;", highlights: [] },
          { old_no: null, new_no: 2, origin: "+", text: "export const fresh = 3;", highlights: [] },
        ],
      },
    ],
  },
];

test("showing the Overview keeps the workspace mounted (hidden), toggling back reveals the same node", async ({
  page,
}) => {
  const tracked = trackErrors(page);

  await seedStorage(page, {
    "mygitui.recent-repos": JSON.stringify([
      { path: "/tmp/repo", lastOpened: Date.now(), pinned: false },
      { path: "ssh://dev1/tmp/other", lastOpened: Date.now() - 1000, pinned: false },
    ]),
    "mygitui.session": JSON.stringify(SESSION),
  });

  await installTauriMock(page, {
    commands: {
      remote_repo_open: {
        repo_id: "r2",
        root: "/tmp/other",
        name: "other",
        bare: false,
        git_dir: "/tmp/other/.git",
      },
      repo_diff_stream: DIFF_PAGE,
    },
  });

  await page.goto("/");
  await expect(page.locator(".repo-workspace")).toBeVisible();
  await expect(page.locator(".tabbar button[role='tab']")).toHaveCount(2);
  // Let the launch loads (status, diff stream, history) settle before
  // marking the workspace node.
  await page.waitForTimeout(800);

  // Probe-mark the workspace root: a remount would produce a fresh node
  // without the marker (the repo-switch-smoothness.spec.ts trick).
  const marker = await page.evaluate(() => {
    const el = document.querySelector(".repo-workspace") as HTMLElement | null;
    if (!el) return null;
    const id = `keepalive-${Math.random().toString(36).slice(2)}`;
    el.dataset.probeId = id;
    return id;
  });
  expect(marker).not.toBeNull();

  const readProbe = () =>
    page.evaluate(
      () =>
        (document.querySelector(".repo-workspace") as HTMLElement | null)
          ?.dataset.probeId ?? null,
    );

  // Show the Overview over the open tabs via the header toggle.
  await page.locator(".overview-toggle").click();
  await expect(page.locator(".overview-toggle")).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  await expect(page.locator(".overview-host")).toBeVisible();

  // The workspace is still mounted (same node, marker intact) but hidden.
  await expect(page.locator(".repo-workspace")).toHaveCount(1);
  await expect(page.locator(".repo-workspace")).toBeHidden();
  await expect(page.locator(".repo-view")).toBeHidden();
  expect(await readProbe()).toBe(marker);
  await expect(page.locator(".repo-loading")).toHaveCount(0);

  // Toggle back: the same workspace node reappears — no remount, no
  // chunk-loading placeholder flash, same active repo.
  await page.locator(".overview-toggle").click();
  await expect(page.locator(".overview-toggle")).toHaveAttribute(
    "aria-pressed",
    "false",
  );
  await expect(page.locator(".overview-host")).toHaveCount(0);
  await expect(page.locator(".repo-workspace")).toBeVisible();
  expect(await readProbe()).toBe(marker);
  await expect(page.locator(".repo-loading")).toHaveCount(0);
  await expect(page.locator(".repo-header .repo-name")).toHaveText("repo");

  expect(tracked.errors).toEqual([]);
});
