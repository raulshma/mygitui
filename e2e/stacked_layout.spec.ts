/**
 * §10 small-window workspace: Stacked (<800px) full-screen views and the
 * Narrow (800–1023px) drawers must actually be VISIBLE.
 *
 * Regression: TabGroup's `.panel-body` carried `position: relative` (added
 * for the drag-and-drop split indicators), which made it the containing
 * block for the absolutely-positioned drawer/stacked hosts rendered inside
 * it. In Stacked every pane is drained to zero width, so each
 * TabGroup-hosted view (Files, Status, GitHub, …) got a zero-width host —
 * the bottom tab bar switched views but the workspace stayed blank. The
 * leaf-hosted Editor/History views were unaffected, which is why only
 * "most" sections looked empty. The fix keeps `.panel-body` static and
 * gives the drop indicators their own `relative` layer (see TabGroup).
 *
 * Assertions are on real geometry (bounding boxes) against the mocked
 * Tauri backend — see tauri-mock.ts and workspace_layout.spec.ts for the
 * boot pattern.
 */

import { expect, test, type Locator, type Page } from "@playwright/test";
import {
  historyCommands,
  installTauriMock,
  linearLog,
  openRecentRepo,
  recentRepos,
  seedStorage,
  trackErrors,
} from "./tauri-mock";

const LAZY_TIMEOUT = 60_000;

/** Polls until `locator` renders at least `minWidth` px wide. */
async function expectWide(locator: Locator, minWidth: number): Promise<void> {
  await expect(locator).toBeVisible({ timeout: LAZY_TIMEOUT });
  await expect
    .poll(async () => (await locator.boundingBox())?.width ?? 0)
    .toBeGreaterThan(minWidth);
}

/**
 * The host's containing block (`offsetParent`) must be the workspace frame,
 * never `.panel-body`: a panel-body containing block sizes/clips the host
 * to the (drained) sidebar pane — the original bug. A snapped box width
 * alone cannot see the Narrow case, where the host keeps its w-80 size but
 * is clipped to the sidebar width.
 */
async function expectEscapesPanelBody(locator: Locator): Promise<void> {
  const parentClass = await locator.evaluate(
    (el) => (el as HTMLElement).offsetParent?.className ?? "",
  );
  expect(parentClass).not.toContain("panel-body");
}

async function bootAt(page: Page, width: number, height: number): Promise<void> {
  await page.setViewportSize({ width, height });
  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page, {
    commands: {
      ...historyCommands(linearLog(3)),
      forge_status: { available: true, version: "2.95.0", authed: true },
      forge_context: {
        owner: "acme", repo: "repo", branch: "main",
        remote_url: "git@github.com:acme/repo.git",
      },
      workflow_runs: [],
      workflow_run_detail: { jobs: [] },
      workflow_run_logs: "",
    },
  });
  await openRecentRepo(page);
}

test("stacked (<800px): every bottom-bar view shows its panel full-width", async ({
  page,
}) => {
  // Five lazily-imported panels on a cold dev server; same budget class as
  // the multi-panel journeys in workspace_layout.spec.ts, wider headroom.
  test.setTimeout(240_000);
  const tracked = trackErrors(page);
  await bootAt(page, 700, 800);

  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "stacked");
  const bar = page.locator(".stacked-tab-bar");
  await expect(bar).toBeVisible();

  // Status is the boot fallback view (the wide mode's active sidebar tab).
  await expect(
    page.locator('[data-stacked-view="status"]'),
  ).toHaveAttribute("data-state", "open");
  await expectWide(page.locator(".changes-panel .row").first(), 600);

  // Files — the reported blank view: TabGroup-hosted, lazy chunk.
  await bar.locator('[data-stacked-tab="files"]').click();
  await expect(
    page.locator('[data-stacked-view="files"]'),
  ).toHaveAttribute("data-state", "open");
  await expectWide(page.getByRole("treeitem", { name: /^app\.ts/ }), 100);
  await expectWide(page.locator(".files"), 600);
  await expectEscapesPanelBody(page.locator('[data-stacked-view="files"]'));

  // Editor — leaf-hosted center pane (already mounted at boot).
  await bar.locator('[data-stacked-tab="diff"]').click();
  await expect(
    page.locator(".editor .file-editor .epath"),
  ).toHaveText("src/app.ts", { timeout: LAZY_TIMEOUT });
  await expectWide(page.locator(".editor"), 600);

  // History — leaf-hosted right column in the wide layout.
  await bar.locator('[data-stacked-tab="history"]').click();
  await expectWide(page.locator("#commit-row-0"), 100);
  await expectWide(page.locator(".history"), 600);

  // GitHub — TabGroup-hosted like Files/Status.
  await bar.locator('[data-stacked-tab="forge"]').click();
  await expect(
    page.locator('[data-stacked-view="forge"]'),
  ).toHaveAttribute("data-state", "open");
  await expectWide(page.locator(".forge-panel"), 600);

  // Back to Status: still mounted, still full-width (keep-alive switch).
  await bar.locator('[data-stacked-tab="status"]').click();
  await expectWide(page.locator(".changes-panel .row").first(), 600);

  expect(tracked.errors).toEqual([]);
});

test("narrow (800–1023px): Files/Status drawers escape the drained sidebar", async ({
  page,
}) => {
  test.setTimeout(180_000);
  const tracked = trackErrors(page);
  await bootAt(page, 900, 800);

  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "narrow");
  const activity = page.locator(".activity-bar");
  await expect(activity).toBeVisible();

  // Files drawer (left edge): w-80 against the workspace frame — NOT the
  // zero-width drained sidebar pane it is hosted in.
  await activity.getByRole("button", { name: "Files" }).click();
  const filesDrawer = page.locator('[data-overlay-drawer="files"]');
  await expect(filesDrawer).toHaveAttribute("data-state", "open");
  await expectWide(page.getByRole("treeitem", { name: /^app\.ts/ }), 100);
  await expect
    .poll(async () => (await filesDrawer.boundingBox())?.width ?? 0)
    .toBeGreaterThan(300);
  await expectEscapesPanelBody(filesDrawer);

  // Status drawer (right edge in Narrow; opening it yields the left edge).
  await activity.getByRole("button", { name: "Status" }).click();
  const statusDrawer = page.locator('[data-overlay-drawer="status"]');
  await expect(statusDrawer).toHaveAttribute("data-state", "open");
  await expectWide(page.locator(".changes-panel .row").first(), 100);
  await expect
    .poll(async () => (await statusDrawer.boundingBox())?.width ?? 0)
    .toBeGreaterThan(300);
  await expectEscapesPanelBody(statusDrawer);

  expect(tracked.errors).toEqual([]);
});
