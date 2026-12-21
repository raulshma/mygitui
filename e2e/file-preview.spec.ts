/**
 * File preview golden paths (ADR 0020): the File workspace routes by
 * the classifier's verdict in the stat — content-detected image/SVG
 * render through blob `<img>` (SVG with its source toggle), and an
 * archive falls back to metadata + the bounded hex view. Fixtures in
 * the Tauri mock carry misleading names on purpose (`photo.dat` holds
 * PNG bytes), so an extension-driven route would fail these.
 */

import { expect, test, type Page } from "@playwright/test";
import { installTauriMock, trackErrors, type TauriMockHandle } from "./tauri-mock";

const RECENT_REPOS_KEY = "mygitui.recent-repos";

async function boot(
  page: Page,
  seedStorage: Record<string, string> = {},
): Promise<TauriMockHandle> {
  await page.addInitScript((seed) => {
    for (const [key, value] of Object.entries(seed)) {
      window.localStorage.setItem(key, value);
    }
  }, seedStorage);
  return installTauriMock(page);
}

async function openRepoFiles(page: Page): Promise<void> {
  await boot(page, {
    [RECENT_REPOS_KEY]: JSON.stringify([
      { path: "/tmp/repo", pinned: false, lastOpened: 1 },
    ]),
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Open repo" }).click();
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await expect(page.getByRole("treeitem", { name: /photo\.dat/ })).toBeVisible({
    timeout: 15_000,
  });
}

test("content-detected image opens as a preview, not an editor", async ({
  page,
}, testInfo) => {
  const tracked = trackErrors(page);
  await openRepoFiles(page);

  await page.getByRole("treeitem", { name: /photo\.dat/ }).click();
  await expect(page.getByRole("tab", { name: "photo.dat" })).toBeVisible({
    timeout: 15_000,
  });
  const preview = page.locator(".preview");
  const img = preview.locator("img");
  await expect(img).toBeVisible({ timeout: 15_000 });
  await expect(img).toHaveAttribute("src", /^blob:/);
  // No editor mounted for a non-text verdict.
  await expect(page.locator(".preview .cm-content")).toHaveCount(0);

  expect(tracked.errors, tracked.errors.join("\n")).toEqual([]);
  await tracked.attach(testInfo);
});

test("SVG renders through an image with a source toggle", async ({
  page,
}, testInfo) => {
  const tracked = trackErrors(page);
  await openRepoFiles(page);

  await page.getByRole("treeitem", { name: /icon\.svg/ }).click();
  const preview = page.locator(".preview");
  const img = preview.locator("img");
  await expect(img).toBeVisible({ timeout: 15_000 });
  await expect(img).toHaveAttribute("src", /^blob:/);

  await page.getByRole("button", { name: "Source", exact: true }).click();
  await expect(preview.locator("pre.source")).toContainText("<svg", {
    timeout: 15_000,
  });

  expect(tracked.errors, tracked.errors.join("\n")).toEqual([]);
  await tracked.attach(testInfo);
});

test("archive opens the fallback preview with a hex view", async ({
  page,
}, testInfo) => {
  const tracked = trackErrors(page);
  await openRepoFiles(page);

  await page.getByRole("treeitem", { name: /archive\.zip/ }).click();
  await expect(page.getByRole("tab", { name: "archive.zip" })).toBeVisible({
    timeout: 15_000,
  });
  const hex = page.locator('.preview [aria-label^="Hex view"]');
  await expect(hex).toBeVisible({ timeout: 15_000 });
  await expect(hex).toContainText("50 4b 03 04");

  expect(tracked.errors, tracked.errors.join("\n")).toEqual([]);
  await tracked.attach(testInfo);
});
