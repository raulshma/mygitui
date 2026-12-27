/**
 * Machine files screen (ADR 0011, e2e): the top-level dual-pane file
 * manager over the mocked Local lane — toggle in, folder listing in
 * both panes, F5 copy-to-other-pane conflict preflight, Skip choice.
 * Cross-machine/host lanes are proven at the protocol level in Rust
 * (`two_daemons_cross_copy_move_over_mgp`); this spec covers the GUI
 * wiring in the browser harness.
 */

import { expect, test } from "@playwright/test";
import {
  installTauriMock,
  openRecentRepo,
  recentRepos,
  seedStorage,
  trackErrors,
} from "./tauri-mock";

test("machine files: open screen, copy to other pane, skip conflict", async ({ page }) => {
  const tracked = trackErrors(page);
  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page);
  await openRecentRepo(page);

  // Toggle the screen in from the header cluster.
  await page
    .getByRole("button", { name: "Machine files — browse files on all your machines" })
    .click();
  await expect(page.getByRole("heading", { name: "Machine files" })).toBeVisible();

  // Both panes list the mocked Local home folder.
  await expect(page.getByText("a.txt").first()).toBeVisible();
  await expect(page.getByText("docs").first()).toBeVisible();

  // Navigate the right pane into docs/, then copy a.txt there (F5).
  await page.getByRole("listbox", { name: /Files on/ }).nth(1).getByText("docs").dblclick();
  await expect(page.getByText("readme.md")).toBeVisible();

  await page.getByText("a.txt").first().click();
  await page.getByRole("listbox", { name: /Files on/ }).first().press("F5");
  await expect(page.getByText(/Copied: 1 done/)).toBeVisible();
  await expect
    .poll(async () =>
      page.evaluate(() =>
        window.__TAURI_MOCK__.calls
          .filter((c) => c.cmd === "machine_copy_local")
          .map((c) => (c.args as { dest_dir?: string }).dest_dir),
      ),
    )
    .toEqual(["/home/u/docs"]);

  // Copying again now conflicts at the destination: the preflight
  // dialog appears and Skip sends nothing more to the backend.
  await page.getByRole("listbox", { name: /Files on/ }).first().press("F5");
  await expect(page.getByRole("heading", { name: "Destination conflicts" })).toBeVisible();
  await page.getByLabel("Conflict policy for a.txt").selectOption("skip");
  await page.getByRole("button", { name: "Start transfer" }).click();

  await expect(page.getByText(/1 skipped/)).toBeVisible();
  const copyCalls = await page.evaluate(() =>
    window.__TAURI_MOCK__.calls.filter((c) => c.cmd === "machine_copy_local"),
  );
  expect(copyCalls).toHaveLength(1);

  expect(tracked.errors, tracked.errors.join("\n")).toEqual([]);
});

test("machine files: toggle off returns to the workspace", async ({ page }) => {
  const tracked = trackErrors(page);
  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page);
  await openRecentRepo(page);

  await page
    .getByRole("button", { name: "Machine files — browse files on all your machines" })
    .click();
  await expect(page.getByRole("heading", { name: "Machine files" })).toBeVisible();

  await page
    .getByRole("button", { name: "Exit Machine files — back to the workspace" })
    .click();
  await expect(page.getByRole("heading", { name: "Machine files" })).toHaveCount(0);
  await expect(page.getByRole("tablist", { name: "Open repositories" })).toBeVisible();

  expect(tracked.errors, tracked.errors.join("\n")).toEqual([]);
});

test("machine files opens text in the editor", async ({ page }) => {
  const tracked = trackErrors(page);
  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page);
  await openRecentRepo(page);
  await page
    .getByRole("button", { name: "Machine files — browse files on all your machines" })
    .click();
  await page.getByText("a.txt").first().dblclick();
  await expect(page.locator(".cm-content")).toContainText("hello");
  expect(tracked.errors).toEqual([]);
});
