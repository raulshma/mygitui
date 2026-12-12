/**
 * Repo tab strip overflow (e2e): with more open repositories than the title
 * bar fits, tabs must keep their natural width and the strip scrolls (with
 * the UnifiedTabStrip "⋯" overflow menu) — never shrink every tab until its
 * name is squeezed to an ellipsis inside a still-wide tab cell.
 *
 * Regression guard for the user report "the top tabs repo name is getting
 * cut off even when there is plenty space left in the tab": the tab cell
 * was a shrinkable flex item (`min-w-0`, no `flex-none`), so a too-wide
 * strip compressed all cells proportionally. The reserved-but-invisible
 * badge slots (dirty dot, ahead/behind chip) then ate most of the shrunk
 * cell, leaving a few characters of name and a wide dead gap before the
 * close button — and defeating the strip's scroll/overflow machinery,
 * which only ever sees tabs that overflow, never squeezed ones.
 */

import { expect, test, type Page } from "@playwright/test";
import { installTauriMock, trackErrors } from "./tauri-mock";

const RECENT_REPOS_KEY = "mygitui.recent-repos";
const SESSION_KEY = "mygitui.session";

/** Names that each fit a tab's natural (max-w-64) width when not squeezed. */
const NAMES = [
  "jellyplay-android",
  "local-infra-docker",
  "video-transcoding",
  "adb-helper-scripts",
  "lenovo-laptop-tools",
  "mygitui-fork",
];

const REPOS: Record<string, Record<string, unknown>> = Object.fromEntries(
  NAMES.map((name, index) => {
    const root = `/tmp/tabstrip-${index + 1}`;
    return [
      root,
      {
        repo_id: `rt${index + 1}`,
        root,
        name,
        bare: false,
        git_dir: `${root}/.git`,
      },
    ];
  }),
);

/** Boot with all six repositories restored as tabs on a 1280px window. */
async function bootSixTabs(page: Page): Promise<void> {
  await page.addInitScript(
    (seed) => {
      for (const [key, value] of Object.entries(seed)) {
        window.localStorage.setItem(key, value);
      }
    },
    {
      [RECENT_REPOS_KEY]: JSON.stringify(
        NAMES.map((_, index) => ({
          path: `/tmp/tabstrip-${index + 1}`,
          pinned: false,
          lastOpened: index + 1,
        })),
      ),
      [SESSION_KEY]: JSON.stringify({
        roots: NAMES.map((_, index) => `/tmp/tabstrip-${index + 1}`),
        activeRoot: "/tmp/tabstrip-1",
      }),
    },
  );
  // The shared mock answers repo_open with one fixed repo; intercept it
  // (tab-reorder.spec.ts idiom) so each restored root opens under its name.
  await installTauriMock(page);
  await page.addInitScript((repos) => {
    const internals = window.__TAURI_INTERNALS__;
    const real = internals.invoke.bind(internals);
    internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "repo_open") {
        const repo = repos[(args?.path as string) ?? ""] ?? repos["/tmp/tabstrip-1"];
        return Promise.resolve(repo);
      }
      return real(cmd, args);
    };
  }, REPOS);

  await page.goto("/");
  await expect(
    page.getByRole("tab", { name: "jellyplay-android — /tmp/tabstrip-1" }),
  ).toBeVisible({ timeout: 20_000 });
  await expect(
    page.getByRole("tab", { name: "mygitui-fork — /tmp/tabstrip-6" }),
  ).toBeAttached();
  // Label metrics settle once the variable font swaps in (tab-reorder idiom).
  await page.evaluate(() => document.fonts.ready);
}

test.use({ viewport: { width: 1280, height: 800 } });

test("tabs keep natural width and overflow instead of squeezing names", async ({
  page,
}) => {
  const tracked = trackErrors(page);
  await bootSixTabs(page);

  // No tab's name is ellipsis-truncated at natural width: every name fits
  // its slot (scrollWidth <= clientWidth). The shrink bug squeezed each
  // name slot to a few characters (scrollWidth far beyond clientWidth).
  const squeezed = await page.evaluate(() =>
    Array.from(document.querySelectorAll("button[role='tab'] .name")).map(
      (el) => ({
        name: el.textContent ?? "",
        fits: el.scrollWidth <= el.clientWidth + 1,
      }),
    ),
  );
  expect(squeezed.map((entry) => entry.name)).toEqual(NAMES);
  expect(squeezed.filter((entry) => !entry.fits)).toEqual([]);

  // The strip overflows (scrollable) rather than fitting by shrinking…
  const overflow = await page.evaluate(() => {
    const strip = document.querySelector<HTMLElement>(".tabstrip")!;
    return { scrollWidth: strip.scrollWidth, clientWidth: strip.clientWidth };
  });
  expect(overflow.scrollWidth).toBeGreaterThan(overflow.clientWidth);

  // …and the ⋯ menu lists the width-hidden tabs (the last ones).
  await page.getByRole("button", { name: "More tabs" }).click();
  await expect(
    page.getByRole("menuitem", { name: /mygitui-fork/ }),
  ).toBeVisible();

  expect(tracked.errors, tracked.errors.join("\n")).toEqual([]);
});
