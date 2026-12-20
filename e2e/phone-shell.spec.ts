/**
 * The phone shell: the Android app's home screen and navigation. A
 * touch context narrower than 600px boots into it; these tests also
 * send an Android user agent, so the system Back button (the app
 * plugin's `back-button` event) and "leave the app" (the `shell`
 * plugin's `move_to_back`) run the code paths the device runs.
 *
 * - Boot: an app bar and bottom navigation, no desktop window chrome.
 * - Destinations switch in place (no history). A detail screen
 *   replaces its destination and hides the bar; its up arrow and system
 *   Back both pop it. Back at a root destination leaves the app.
 * - A repository: the app bar's up arrow and system Back both return to
 *   the library — leaving the repository, not the app.
 * - Sheets: the phone's dialog is flush with the screen's bottom edge
 *   and system Back closes it.
 * - Floating layers (toasts, the assistant button) clear the bottom
 *   dock: the navigation bar, the stacked tab bar, the commit composer
 *   and the status footer under it.
 * - Menus hang from their button's end edge, inside the viewport, and
 *   open away from the bar their button sits on.
 * - Change rows keep their touch actions centred on their row, visible
 *   without a hover, and they work by tap.
 * - Browser tab: the same shell without Tauri (a phone-sized tab, an
 *   installed PWA) keeps Back in the page through a history sentinel —
 *   Back pops a pushed detail, closes a sheet, and at a root destination
 *   simply stays (there is no launcher to go behind).
 *
 * Geometry assertions are on bounding boxes / attributes, matching
 * stacked_layout.spec.ts conventions. The phone layout itself is
 * verified by these numbers, not by screenshots.
 */

import { expect, test, type Browser, type Locator, type Page } from "@playwright/test";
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
const VIEWPORT = { width: 390, height: 844 } as const;

const UA_ANDROID =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/126.0.0.0 Mobile Safari/537.36 wv";

const PHONE = {
  hasTouch: true,
  isMobile: true,
  userAgent: UA_ANDROID,
  viewport: VIEWPORT,
} as const;

/** A phone browser tab: same shell, but no Tauri runtime in the page. */
const BROWSER_PHONE = {
  hasTouch: true,
  isMobile: true,
  userAgent:
    "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/126.0.0.0 Mobile Safari/537.36",
  viewport: VIEWPORT,
} as const;

/** Two paired Hosts and this device's own, as the Host commands answer. */
const HOSTS = {
  hosts_list: {
    hosts: [
      {
        host_id: "h-local",
        display_name: "This device",
        fingerprint: "aa".repeat(32),
        endpoints: [{ kind: "tcp", address: "192.168.1.10", port: 44321 }],
        host_pubkey_b64: "aG9zdA==",
        tls_spki_pin: null,
        paired_at: "2026-12-01T10:00:00Z",
        relay_url: null,
      },
      {
        host_id: "h-server",
        display_name: "Build server",
        fingerprint: "bb".repeat(32),
        endpoints: [{ kind: "tcp", address: "192.168.1.20", port: 44321 }],
        host_pubkey_b64: "aG9zdA==",
        tls_spki_pin: null,
        paired_at: "2026-12-02T10:00:00Z",
        relay_url: null,
      },
    ],
  },
  host_local_status: {
    host_id: "h-local",
    display_name: "This device",
    fingerprint: "aa".repeat(32),
    local: true,
    autostart: "enabled",
  },
};

type Mock = Awaited<ReturnType<typeof installTauriMock>>;

async function openPhonePage(browser: Browser): Promise<{
  page: Page;
  tracked: ReturnType<typeof trackErrors>;
  close: () => Promise<void>;
}> {
  const context = await browser.newContext(PHONE);
  const page = await context.newPage();
  return { page, tracked: trackErrors(page), close: () => context.close() };
}

/** Boots the phone shell with `recents` in the library and waits for it. */
async function bootPhone(
  page: Page,
  options: { recents?: string[]; storage?: Record<string, string> } = {},
): Promise<Mock> {
  await seedStorage(page, {
    ...recentRepos(options.recents ?? []),
    ...options.storage,
  });
  const mock = await installTauriMock(page, {
    commands: { ...historyCommands(linearLog(3)), ...HOSTS },
  });
  await page.goto("/");
  await expect(page.getByTestId("phone-shell")).toBeVisible({ timeout: LAZY_TIMEOUT });
  return mock;
}

/** The Android system Back button, as the app plugin delivers it to its
 *  listener (the Tauri 2.9+ path; a global `listen("back-button")` gets
 *  nothing). */
async function systemBack(mock: Mock): Promise<void> {
  const registered = (await mock.callsOf("plugin:app|register_listener")).map(
    (call) => call.event,
  );
  expect(registered, "the app listens for Back on the app plugin").toContain("back-button");
  await mock.emit("back-button", { canGoBack: false });
}

/** What the docked chrome at the bottom currently adds up to. */
function dockHeight(page: Page): Promise<number> {
  return page.evaluate(
    () =>
      parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--dock-bottom")) ||
      0,
  );
}

async function boxOf(locator: Locator, what: string) {
  const box = await locator.boundingBox();
  expect(box, `${what} is laid out`).not.toBeNull();
  return box!;
}

/** `above` ends at least `gap` px over the top edge of `below`. */
async function expectAbove(above: Locator, below: Locator, gap: number, what: string) {
  const [upper, lower] = await Promise.all([
    boxOf(above, what),
    boxOf(below, "what it must clear"),
  ]);
  expect(upper.y + upper.height, `${what} clears the dock by ${gap}px`).toBeLessThanOrEqual(
    lower.y - gap,
  );
}

async function expectNoHorizontalOverflow(page: Page): Promise<void> {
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

test("boots into the phone shell: app bar, bottom navigation, no window chrome", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  await bootPhone(page, { recents: ["/tmp/repo"] });

  await expect(page.locator("html")).toHaveAttribute("data-phone", "true");
  await expect(page.locator(".titlebar")).toHaveCount(0);
  await expect(page.getByRole("heading", { level: 1, name: "myGit UI" })).toBeVisible();

  // Three destinations, Home current, all of them on screen: the bar
  // is the viewport's width and every tab inside it (a wide Home once
  // stretched the shell, taking the last tab off screen).
  const nav = page.getByTestId("phone-nav-bar");
  await expect(nav).toBeVisible();
  const tabs = nav.locator("[data-phone-tab]");
  await expect(tabs).toHaveText(["Home", "Machines", "Settings"]);
  await expect(nav.locator('[aria-current="page"]')).toHaveAttribute("data-phone-tab", "home");
  const navBox = await boxOf(nav, "navigation bar");
  expect(navBox.x).toBe(0);
  expect(navBox.x + navBox.width).toBeCloseTo(VIEWPORT.width, 0);
  for (let i = 0; i < 3; i++) {
    const tab = await boxOf(tabs.nth(i), `navigation tab ${i}`);
    expect(tab.x).toBeGreaterThanOrEqual(0);
    expect(tab.x + tab.width).toBeLessThanOrEqual(VIEWPORT.width);
  }
  await expectNoHorizontalOverflow(page);

  // The bar reports its height to the bottom dock, which the floating
  // layers below it read; the list ends where the bar begins.
  expect(await dockHeight(page)).toBe(navBox.height);
  const list = await boxOf(page.getByTestId("phone-home-scroll"), "repository list");
  expect(list.y + list.height).toBeLessThanOrEqual(navBox.y + 0.5);

  await expect(page.getByTestId("phone-repo-row")).toHaveCount(1);
  expect(tracked.errors).toEqual([]);
  await close();
});

test("destinations switch in place; a detail hides the bar and Back pops it; Back at a root leaves the app", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  const mock = await bootPhone(page);

  const nav = page.getByTestId("phone-nav-bar");
  const home = page.locator('[data-phone-root="home"]');
  const machines = page.locator('[data-phone-root="machines"]');
  const settings = page.locator('[data-phone-root="settings"]');

  // Switching a destination replaces the screen; the bar stays.
  await page.locator('[data-phone-tab="machines"]').tap();
  await expect(machines).toBeVisible();
  await expect(home).toBeHidden();
  await expect(nav.locator('[aria-current="page"]')).toHaveAttribute("data-phone-tab", "machines");
  await expect(page.getByTestId("phone-host-row")).toHaveCount(2);

  // Tab switches build no history: Back on a destination is the app's
  // root, which puts it behind the launcher (never "previous tab").
  await page.locator('[data-phone-tab="settings"]').tap();
  await expect(settings).toBeVisible();
  await expect(machines).toBeHidden();
  await systemBack(mock);
  await expect
    .poll(async () => (await mock.callsOf("plugin:shell|move_to_back")).length)
    .toBe(1);
  await expect(settings).toBeVisible();

  // A detail replaces its destination, with its own app bar and no bar.
  await page.locator('[data-phone-tab="machines"]').tap();
  await expect(machines).toBeVisible();
  await page.getByTestId("phone-host-row").first().tap();
  const detail = page.locator('[data-phone-screen="host-detail"]');
  const up = detail.getByRole("button", { name: "Back" });
  await expect(up).toBeVisible();
  await expect(machines).toBeHidden();
  await expect(nav).toHaveCount(0);

  // System Back pops it: the destination and its bar return, and the
  // app was not left.
  await systemBack(mock);
  await expect(detail).toHaveCount(0);
  await expect(machines).toBeVisible();
  await expect(nav).toBeVisible();
  expect((await mock.callsOf("plugin:shell|move_to_back")).length).toBe(1);

  // The up arrow is the same step.
  await page.getByTestId("phone-host-row").first().tap();
  await expect(up).toBeVisible();
  await up.tap();
  await expect(detail).toHaveCount(0);
  await expect(machines).toBeVisible();

  expect(tracked.errors).toEqual([]);
  await close();
});

test("repository: the up arrow and system Back both return to the library", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  const mock = await bootPhone(page, { recents: ["/tmp/repo"] });
  const shell = page.getByTestId("phone-shell");

  await openRecentRepo(page);
  const up = page.getByRole("button", { name: "All repositories" });
  await expect(up).toBeVisible();
  // No window chrome and no bottom navigation: the stacked bar is this
  // screen's navigation.
  await expect(page.locator(".titlebar")).toHaveCount(0);
  await expect(page.getByTestId("phone-nav-bar")).toHaveCount(0);
  await expect(page.locator(".stacked-tab-bar")).toBeVisible();

  // System Back leaves the repository, not the app.
  await systemBack(mock);
  await expect(shell).toBeVisible();
  await expect(page.getByTestId("phone-repo-row")).toBeVisible();
  expect((await mock.callsOf("plugin:shell|move_to_back")).length).toBe(0);

  // The app bar's up arrow is the same step.
  await page.getByTestId("phone-repo-row").tap();
  await expect(up).toBeVisible();
  await up.tap();
  await expect(shell).toBeVisible();

  expect(tracked.errors).toEqual([]);
  await close();
});

test("the phone's sheet is flush with the screen edge and system Back closes it", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  const mock = await bootPhone(page);

  await page.locator('[data-phone-tab="machines"]').tap();
  await page.getByRole("button", { name: "Add machine" }).tap();
  const sheet = page.getByTestId("phone-sheet");
  await expect(sheet).toBeVisible();
  await expect(sheet.getByText("Scan a pairing QR code")).toBeVisible();
  // It slides in from below the edge: settled, it is flush with it and
  // no wider than the screen.
  const sheetBox = await boxOf(sheet, "sheet");
  expect(sheetBox.x).toBeGreaterThanOrEqual(0);
  expect(sheetBox.x + sheetBox.width).toBeLessThanOrEqual(VIEWPORT.width);
  await expect
    .poll(async () => {
      const settled = await sheet.boundingBox();
      return settled ? settled.y + settled.height : 0;
    })
    .toBeCloseTo(VIEWPORT.height, 0);

  // Back closes the sheet and nothing under it.
  await systemBack(mock);
  await expect(sheet).toBeHidden();
  await expect(page.locator('[data-phone-root="machines"]')).toBeVisible();
  expect((await mock.callsOf("plugin:shell|move_to_back")).length).toBe(0);

  expect(tracked.errors).toEqual([]);
  await close();
});

test("floating layers clear the bottom dock: the bar, the tab bar and the commit composer", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  // A pairing link that is no pairing code arrives before the shell
  // mounts: it is reported (a toast), not thrown.
  await bootPhone(page, {
    recents: ["/tmp/repo"],
    storage: { "mygitui.pending-pair-payload": "https://example.com/nope" },
  });

  // Home: the toast sits over the navigation bar, 8px above the dock.
  const toast = page.getByRole("alert").filter({ hasText: "pairing QR code" });
  await expect(toast).toBeVisible();
  await expectAbove(page.locator(".toaster"), page.getByTestId("phone-nav-bar"), 8, "toasts");

  // Status: the composer, the stacked tab bar and the status footer
  // under it are the dock — everything from the composer down — and the
  // assistant button floats over it (it once covered the More tab).
  await openRecentRepo(page);
  await page.locator('[data-stacked-tab="status"]').tap();
  const fab = page.locator("[data-floating-assistant]");
  await expect(fab).toBeVisible();
  const composer = page.locator(".commit-bar");
  await expect(composer).toBeVisible();
  await expect(fab).toBeVisible();
  // (The dock is rounded up to whole pixels.)
  await expect
    .poll(async () => {
      const bar = await boxOf(composer, "commit composer");
      return Math.abs((await dockHeight(page)) - (VIEWPORT.height - bar.y));
    })
    .toBeLessThanOrEqual(1);
  await expectAbove(fab, composer, 8, "the assistant button");

  // History: no composer, so the tab bar is the top of the dock.
  await page.locator('[data-stacked-tab="history"]').tap();
  const tabBar = page.locator(".stacked-tab-bar");
  await expect(tabBar).toBeVisible();
  await expect
    .poll(async () => {
      const bar = await boxOf(tabBar, "stacked tab bar");
      return Math.abs((await dockHeight(page)) - (VIEWPORT.height - bar.y));
    })
    .toBeLessThanOrEqual(1);
  await expectAbove(fab, tabBar, 8, "the assistant button");

  expect(tracked.errors).toEqual([]);
  await close();
});

test("menus hang from their button's end edge, inside the viewport, away from the bar", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  await bootPhone(page, { recents: ["/tmp/repo"] });
  const menu = page.getByRole("menu");

  // Home's overflow is in the top app bar: it opens downward, its right
  // edge on the button's.
  const homeMore = page.getByRole("button", { name: "More options" });
  await homeMore.tap();
  await expect(menu).toBeVisible();
  let [menuBox, button] = await Promise.all([boxOf(menu, "menu"), boxOf(homeMore, "button")]);
  expect(Math.abs(menuBox.x + menuBox.width - (button.x + button.width))).toBeLessThanOrEqual(12);
  expect(menuBox.x).toBeGreaterThanOrEqual(0);
  expect(menuBox.x + menuBox.width).toBeLessThanOrEqual(VIEWPORT.width);
  expect(menuBox.y).toBeGreaterThanOrEqual(button.y + button.height - 1);
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();

  // The stacked bar's More is at the bottom: its menu opens upward.
  await openRecentRepo(page);
  const more = page.locator('[data-stacked-tab="more"]');
  await more.tap();
  await expect(menu).toBeVisible();
  [menuBox, button] = await Promise.all([boxOf(menu, "menu"), boxOf(more, "More tab")]);
  expect(menuBox.y + menuBox.height).toBeLessThanOrEqual(button.y + 1);
  expect(Math.abs(menuBox.x + menuBox.width - (button.x + button.width))).toBeLessThanOrEqual(12);
  expect(menuBox.x).toBeGreaterThanOrEqual(0);

  expect(tracked.errors).toEqual([]);
  await close();
});

test("change rows keep their touch actions centred on their row, and they work by tap", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  const { page, tracked, close } = await openPhonePage(browser);
  await bootPhone(page, { recents: ["/tmp/repo"] });
  await openRecentRepo(page);
  await page.locator('[data-stacked-tab="status"]').tap();

  const stage = page.getByRole("button", { name: "Stage src/app.ts" });
  await expect(stage).toBeVisible();
  // On a touch screen the actions are in the row's flow and always
  // shown (no hover). They are 28px targets on a 24px row, so what
  // must hold is that they sit centred on the row: a half-height
  // shift was once clipped away by the row's paint containment.
  expect(await stage.evaluate((el) => getComputedStyle(el.parentElement!).opacity)).toBe("1");
  const rows = page.locator(".file-row");
  for (let i = 0; i < (await rows.count()); i++) {
    const row = await rows.nth(i).boundingBox();
    if (!row || row.y < 0 || row.y + row.height > VIEWPORT.height) continue;
    const actions = await boxOf(rows.nth(i).locator(".row-actions"), `row ${i} actions`);
    expect(Math.abs(actions.y + actions.height / 2 - (row.y + row.height / 2))).toBeLessThanOrEqual(
      1,
    );
  }

  await stage.tap();
  const unstage = page.getByRole("button", { name: "Unstage src/app.ts" });
  await expect(unstage).toBeVisible();
  await unstage.tap();
  await expect(stage).toBeVisible();

  expect(tracked.errors).toEqual([]);
  await close();
});

test("browser tab: Back pops a pushed detail, closes a sheet, and stays at a root", async ({
  browser,
}) => {
  test.setTimeout(240_000);
  // No Tauri mock installed: `isTauri()` is false, so Back arrives only
  // as `popstate` on the sentinel entry `App.svelte` keeps in history.
  const context = await browser.newContext(BROWSER_PHONE);
  const page = await context.newPage();
  const tracked = trackErrors(page);
  const close = () => context.close();

  const expectSentinel = () =>
    expect
      .poll(
        async () =>
          page.evaluate(
            () =>
              (history.state as { mygituiBackSentinel?: boolean } | null)
                ?.mygituiBackSentinel === true,
          ),
        { timeout: LAZY_TIMEOUT, message: "history sentinel is in place" },
      )
      .toBe(true);
  /** The browser's Back button (or the Android gesture in a PWA). */
  const browserBack = () => page.evaluate(() => history.back());

  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await page.goto("/");
  await expect(page.getByTestId("phone-shell")).toBeVisible({ timeout: LAZY_TIMEOUT });
  await expect(page.locator("html")).toHaveAttribute("data-phone", "true");
  await expectSentinel();

  // A pushed detail (a settings section): Back pops it to the list.
  await page.locator('[data-phone-tab="settings"]').tap();
  const settingsList = page.getByTestId("phone-settings-list");
  await expect(settingsList).toBeVisible({ timeout: LAZY_TIMEOUT });
  await page.locator('[data-phone-settings-section="general"]').tap();
  const section = page.getByTestId("phone-settings-section");
  await expect(section).toBeVisible();
  await browserBack();
  await expect(section).toHaveCount(0);
  await expect(settingsList).toBeVisible();
  await expectSentinel();
  expect(new URL(page.url()).pathname).toBe("/");

  // A sheet over a destination: Back closes the sheet, nothing under it.
  await page.locator('[data-phone-tab="machines"]').tap();
  await expect(page.locator('[data-phone-root="machines"]')).toBeVisible();
  await page.getByRole("button", { name: "Add machine" }).tap();
  const sheet = page.getByTestId("phone-sheet");
  await expect(sheet).toBeVisible();
  await browserBack();
  await expect(sheet).toBeHidden();
  await expect(page.locator('[data-phone-root="machines"]')).toBeVisible();
  await expectSentinel();

  // At a root destination there is nowhere to go: Back stays in the
  // page, and stays staying (the sentinel is re-armed each press).
  await browserBack();
  await expect(page.locator('[data-phone-root="machines"]')).toBeVisible();
  await expectSentinel();
  await browserBack();
  await expect(page.getByTestId("phone-shell")).toBeVisible();
  await expectSentinel();
  expect(new URL(page.url()).pathname).toBe("/");

  expect(tracked.errors).toEqual([]);
  await close();
});
