/**
 * Milestone 4 (spec Q36): the GitHub journey at phone width — the
 * stacked bottom bar's forge destination opens the GitHub panel by
 * TAP, the PR list renders from the (mocked) forge, tapping a PR
 * shows its detail, and nothing scrolls sideways. Mirrors
 * mobile-layout.spec.ts conventions (390px touch context, geometry
 * assertions, tracked page errors). That context boots into the phone
 * shell, so the repository is opened from the phone Home.
 */

import { expect, test } from "@playwright/test";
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

const PR_OPEN = {
  number: 12,
  title: "Add the compact source-control view",
  head_ref_name: "main",
  base_ref_name: "develop",
  state: "OPEN",
  is_draft: false,
  url: "https://github.com/acme/repo/pull/12",
  created_at: "2026-10-01T10:00:00Z",
  updated_at: "2026-10-02T10:00:00Z",
  merged_at: null,
  closed_at: null,
  author: "octocat",
  body: "This PR makes the source-control rows compact.",
  additions: 12,
  deletions: 3,
  changed_files: 2,
  review_decision: "APPROVED",
  mergeable: "MERGEABLE",
  labels: ["ui", "compact"],
};

const PR_DRAFT = {
  ...PR_OPEN,
  number: 13,
  title: "WIP: mobile navigation polish",
  head_ref_name: "mobile-nav",
  state: "OPEN",
  is_draft: true,
  url: "https://github.com/acme/repo/pull/13",
  author: "hubot",
  additions: 40,
  deletions: 5,
  review_decision: null,
  labels: [],
};

async function expectNoHorizontalOverflow(page: import("@playwright/test").Page): Promise<void> {
  await expect
    .poll(
      async () =>
        page.evaluate(
          () => document.documentElement.scrollWidth - window.innerWidth,
        ),
      { timeout: LAZY_TIMEOUT, message: "page scrolls horizontally" },
    )
    .toBeLessThanOrEqual(1);
}

test("phone portrait: GitHub tab journey — PR list and detail by tap", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const context = await browser.newContext({
    hasTouch: true,
    viewport: { width: 390, height: 844 },
  });
  const page = await context.newPage();
  const tracked = trackErrors(page);

  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page, {
    commands: {
      ...historyCommands(linearLog(3)),
      forge_status: { available: true, version: "2.95.0", authed: true },
      forge_context: {
        owner: "acme",
        repo: "repo",
        branch: "main",
        remote_url: "git@github.com:acme/repo.git",
      },
      pr_list: [PR_OPEN, PR_DRAFT],
      pr_checks: [],
    },
  });
  await openRecentRepo(page);

  await expect(page.locator("html")).toHaveAttribute("data-width-mode", "stacked");
  const bar = page.locator(".stacked-tab-bar");
  await expect(bar).toBeVisible();

  // Tap the GitHub (forge) destination in the bottom bar.
  await page.tap('[data-stacked-tab="forge"]');
  await expect(
    page.locator('[data-stacked-view="forge"]'),
    { timeout: LAZY_TIMEOUT },
  ).toHaveAttribute("data-state", "open");

  // Both mocked PRs render as tappable rows at phone width.
  await expect(page.getByText("Add the compact source-control view")).toBeVisible({
    timeout: LAZY_TIMEOUT,
  });
  await expect(page.getByText("WIP: mobile navigation polish")).toBeVisible();
  await expect(page.getByText("octocat")).toBeVisible();
  await expectNoHorizontalOverflow(page);

  // Tap the first PR: its detail replaces the list while the bottom
  // bar stays available for navigation. The body lives in a collapsed
  // <details> — expand it like a touch user would.
  await page.getByText("Add the compact source-control view").first().click();
  await page.locator("details.pr-body summary").click();
  await expect(page.getByText("This PR makes the source-control rows compact.")).toBeVisible({
    timeout: LAZY_TIMEOUT,
  });
  await expect(bar).toBeVisible();
  await expectNoHorizontalOverflow(page);

  expect(tracked.errors).toEqual([]);
  await context.close();
});
