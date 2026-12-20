/**
 * Milestone 4 (spec 11 "Adaptive interface"): real device-class
 * viewports against the mocked Tauri backend.
 *
 * stacked_layout.spec.ts covers Stacked at 700px and Narrow at 900px.
 * This spec pushes to actual phone/tablet widths and asserts the
 * Milestone 4 exit properties the wider tests cannot see:
 *
 * - Phone portrait (390px, touch): a touch context this narrow boots
 *   into the phone shell (phone-shell.spec.ts covers that shell; here
 *   Home's row opens the repository). The stacked bottom bar is the
 *   navigation, switching by TAP (not hover/click-only affordances)
 *   swaps full-width views, the commit form is reachable and
 *   fillable with a visible keyboard target, and nothing overflows
 *   horizontally (the page itself never scrolls sideways).
 * - Narrow desktop window (390px, mouse): the Overview's
 *   short-viewport contract — it scrolls as one column and Devices
 *   stays reachable. (A mouse context never enters the phone shell.)
 * - Tablet portrait (834px, touch): Narrow mode keeps the activity
 *   rail, Files opens as an overlay drawer over the workspace, and
 *   there is no horizontal page overflow.
 * - Foldable-class resize: widening from phone to desktop flips the
 *   width mode and KEEPS the opened repo/editor (no remount loss).
 *
 * Geometry assertions are on bounding boxes / attributes, matching
 * stacked_layout.spec.ts conventions.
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

async function bootRepo(page: Page): Promise<void> {
  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page, {
    commands: historyCommands(linearLog(3)),
  });
  await openRecentRepo(page);
}

/** The page must never scroll horizontally at any width mode. */
async function expectNoHorizontalOverflow(page: Page): Promise<void> {
  await expect
    .poll(
      async () =>
        page.evaluate(
          () => document.documentElement.scrollWidth - window.innerWidth,
        ),
      {
        timeout: LAZY_TIMEOUT,
        message: "page scrolls horizontally",
      },
    )
    .toBeLessThanOrEqual(1);
}

test("phone portrait (390px, touch): tap-switching, reachable commit form, no sideways scroll", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const context = await browser.newContext({
    hasTouch: true,
    viewport: { width: 390, height: 844 },
  });
  const page = await context.newPage();
  const tracked = trackErrors(page);
  await bootRepo(page);

  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "stacked");
  const bar = page.locator(".stacked-tab-bar");
  await expect(bar).toBeVisible();
  await expectNoHorizontalOverflow(page);

  // The phone shell owns the chrome: no desktop title bar, an app bar
  // with the repository's name and an up arrow (the name is not
  // repeated in the repository header below it), and the phone's
  // bottom navigation is gone — the stacked bar is this screen's.
  await expect(page.locator("html")).toHaveAttribute("data-phone", "true");
  await expect(page.locator(".titlebar")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "All repositories" })).toBeVisible();
  await expect(page.locator(".repo-header .repo-name")).toBeHidden();
  await expect(page.getByTestId("phone-nav-bar")).toHaveCount(0);

  // Status is the boot view: the commit form is a visible, fillable
  // control at phone width (no hover-revealed actions needed).
  const commitForm = page.getByRole("form", { name: "Create commit" });
  await expect(commitForm).toBeVisible({ timeout: LAZY_TIMEOUT });
  const messageBox = commitForm.getByRole("textbox").first();
  await expect(messageBox).toBeVisible();
  await messageBox.fill("phone commit");
  await expect(messageBox).toHaveValue("phone commit");

  // Tap (touchscreen) to Files: the full-width view swaps in.
  await page.tap('[data-stacked-tab="files"]');
  await expect(
    page.locator('[data-stacked-view="files"]'),
  ).toHaveAttribute("data-state", "open", { timeout: LAZY_TIMEOUT });
  await expectWide(page.locator(".files"), 300);
  await expectNoHorizontalOverflow(page);

  // Tap to the diff: the editor path header is visible at 390px.
  await page.tap('[data-stacked-tab="diff"]');
  await expect(page.locator(".editor .file-editor .epath")).toHaveText("src/app.ts", {
    timeout: LAZY_TIMEOUT,
  });
  await expectWide(page.locator(".editor"), 300);
  await expectNoHorizontalOverflow(page);

  expect(tracked.errors).toEqual([]);
  await context.close();
});

test("narrow desktop window (390px, mouse): Overview scrolls as one column — Devices reachable", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  // A mouse context: the Overview, not the phone Home (which has its
  // own scroller — phone-shell.spec.ts).
  const context = await browser.newContext({
    viewport: { width: 390, height: 844 },
  });
  const page = await context.newPage();
  const tracked = trackErrors(page);
  await seedStorage(page, recentRepos([]));
  await installTauriMock(page, {
    commands: historyCommands(linearLog(3)),
  });
  await page.goto("/");
  await expect(page.locator("html")).not.toHaveAttribute("data-phone", "true");
  await expect(page.locator(".overview-scroll")).toBeAttached({
    timeout: LAZY_TIMEOUT,
  });

  // Short-viewport contract: the Overview root is the scroller.
  // Before this, the stats header squeezed the list scrollport to
  // ~95px on phones, stranding Devices/Hosts below it (POCO-verified).
  const layout = await page.evaluate(() => {
    const root = document.querySelector(".overview");
    const port = document.querySelector(".overview-scroll");
    if (!root || !port) return null;
    return {
      overflowY: getComputedStyle(root).overflowY,
      rootScrolls: root.scrollHeight > root.clientHeight,
      // The single-column switch must not blow out horizontally:
      // the scrollport stays within the viewport (a flex-none
      // override once made it content-width, clipping controls).
      portFitsViewport:
        port.getBoundingClientRect().width <= window.innerWidth,
    };
  });
  expect(layout?.overflowY).toBe("auto");
  expect(layout?.rootScrolls).toBe(true);
  expect(layout?.portFitsViewport).toBe(true);

  // Wheel-scroll toward the bottom: the Devices heading (Hosts
  // pairing lives under it) enters the viewport.
  await page.mouse.move(195, 420);
  for (let i = 0; i < 12; i++) await page.mouse.wheel(0, 900);
  const heading = page.locator("#devices-heading");
  await expect
    .poll(async () => (await heading.boundingBox())?.y ?? 99_999, {
      timeout: LAZY_TIMEOUT,
      message: "Devices heading never entered the viewport",
    })
    .toBeLessThan(844);
  await expectNoHorizontalOverflow(page);

  expect(tracked.errors).toEqual([]);
  await context.close();
});

test("tablet portrait (834px, touch): rail + Files drawer, no sideways scroll", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const context = await browser.newContext({
    hasTouch: true,
    viewport: { width: 834, height: 1112 },
  });
  const page = await context.newPage();
  const tracked = trackErrors(page);
  await bootRepo(page);

  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "narrow");
  await expect(page.locator(".activity-bar")).toBeVisible();
  await expectNoHorizontalOverflow(page);

  await page
    .locator(".activity-bar")
    .getByRole("button", { name: "Files" })
    .tap();
  const drawer = page.locator('[data-overlay-drawer="files"]');
  await expect(drawer).toHaveAttribute("data-state", "open", { timeout: LAZY_TIMEOUT });
  const drawerBox = await drawer.boundingBox();
  expect(drawerBox?.width ?? 0).toBeGreaterThan(280);
  await expectNoHorizontalOverflow(page);

  expect(tracked.errors).toEqual([]);
  await context.close();
});

test("resize phone → desktop keeps the opened repo and editor", async ({ page }) => {
  test.setTimeout(240_000);
  const tracked = trackErrors(page);
  await page.setViewportSize({ width: 390, height: 844 });
  await bootRepo(page);

  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "stacked");
  await page.locator('[data-stacked-tab="diff"]').click();
  await expect(page.locator(".editor .file-editor .epath")).toHaveText("src/app.ts", {
    timeout: LAZY_TIMEOUT,
  });

  // Foldable / rotation-class widening: mode flips to wide and the
  // same editor stays mounted (no blank remount, no lost repo).
  await page.setViewportSize({ width: 1440, height: 900 });
  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "wide");
  await expect(page.locator(".editor .file-editor .epath")).toHaveText("src/app.ts");
  await expect(page.locator(".activity-bar")).toBeVisible();
  await expectNoHorizontalOverflow(page);

  // …and back down to phone width the stacked bar returns with the
  // editor intact.
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "stacked");
  await expect(page.locator(".stacked-tab-bar")).toBeVisible();
  await expectNoHorizontalOverflow(page);

  expect(tracked.errors).toEqual([]);
});

async function expectWide(locator: Locator, minWidth: number): Promise<void> {
  await expect(locator).toBeVisible({ timeout: LAZY_TIMEOUT });
  await expect
    .poll(async () => (await locator.boundingBox())?.width ?? 0)
    .toBeGreaterThan(minWidth);
}
