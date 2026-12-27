import { expect, test } from "@playwright/test";
import { installTauriMock, seedStorage, trackErrors } from "./tauri-mock";

/**
 * ADR 0009 host-switch repro: one Tab per Repository, "Run on" switches
 * the tab's Checkout in place. The workspace must end up showing the NEW
 * host's state (branch/files) without an app reload, from both entry
 * points: the header HostSwitcher menu and the Overview host badge.
 * A wedge (blank workspace / stale branch) is the reported bug.
 */

const IDENTITY = {
  canonical_key: "github.com/acme/jellyplay",
  display_name: "acme/jellyplay",
  origin_key: null,
  remote_url: "https://github.com/acme/jellyplay.git",
};

const CHECKOUT = {
  checkout_id: "co-1",
  path: "/srv/jellyplay",
  display_name: "acme/jellyplay",
  last_opened: new Date().toISOString(),
  identity: IDENTITY,
};

const HOST_STATUS = {
  branch: "host-branch",
  head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  detached: false,
  ahead: 0,
  behind: 0,
  merging: false,
  rebasing: false,
  sequencer: false,
  bisecting: false,
  entries: [
    { path: "src/host-only.ts", old_path: null, index: "unmodified", worktree: "modified" },
  ],
};

async function seed(page: import("@playwright/test").Page) {
  await seedStorage(page, {
    "mygitui.session": JSON.stringify({
      roots: ["/tmp/repo"],
      activeRoot: "/tmp/repo",
    }),
    "mygitui.recent-repos": JSON.stringify([
      { path: "/tmp/repo", lastOpened: Date.now(), pinned: false },
    ]),
    "mygitui.repository-identity-cache.v1": JSON.stringify({
      "/tmp/repo": IDENTITY,
    }),
    "mygitui.host-checkout-cache.v2": JSON.stringify({
      entries: {
        host_1: {
          fetchedAt: Date.now(),
          online: true,
          error: null,
          checkouts: [CHECKOUT],
          sessions: [],
        },
      },
      labels: { host_1: "minipc" },
    }),
  });
  await installTauriMock(page, {
    commands: {
      worktrees: [{ path: "/tmp/metrics", name: "metrics", branch: "feature/metrics", head: null, detached: false, locked: false, prunable: null, is_main: false }],
      hosts_list: {
        hosts: [
          { host_id: "local_1", display_name: "This machine", endpoints: [{ transport: "local" }] },
          {
            host_id: "host_1",
            display_name: "minipc",
            endpoints: [{ transport: "tcp", address: "192.168.1.201", port: 4711 }],
          },
        ],
      },
      host_sessions: { host_id: "host_1", sessions: [], checkouts: [CHECKOUT] },
      host_open_session: {
        sessionId: "sess-1",
        checkoutId: "co-1",
        checkout: CHECKOUT,
        repoInfo: {
          repo_id: "r-host",
          root: "/srv/jellyplay",
          name: "jellyplay",
          bare: false,
          git_dir: "/srv/jellyplay/.git",
        },
      },
      hooks_list: [],
      host_local_status: {
        host_id: "local_1",
        display_name: "This machine",
        fingerprint: "",
        local: true,
        autostart: "none",
      },
      protocol_request: { byOp: { repo_status: HOST_STATUS } },
    },
  });
}

test("header Run-on switch loads the new host's state without reload", async ({ page }) => {
  const tracked = trackErrors(page);
  await seed(page);
  await page.goto("/");
  await expect(page.locator(".repo-workspace")).toBeVisible({
    timeout: 30_000,
  });
  // The branch chip is icon-only by design; the branch rides its aria-label.
  await expect(page.locator(".repo-header .branch-chip")).toHaveAttribute(
    "aria-label",
    /main/,
  );

  await page.getByRole("button", { name: /Run on .* switch host/ }).click();
  await page.getByRole("menuitem", { name: /minipc/ }).click();

  // The retargeted tab shows the HOST's branch + name, workspace alive.
  await expect(page.locator(".repo-header .branch-chip")).toHaveAttribute(
    "aria-label",
    /host-branch/,
  );
  await expect(page.locator(".repo-header .repo-name")).toHaveText("acme/jellyplay");
  await expect(page.locator(".repo-workspace")).toBeVisible();
  expect(tracked.errors).toEqual([]);
});

test("opening another host from the Overview badge loads its workspace (no black wedge)", async ({
  page,
}) => {
  const tracked = trackErrors(page);
  await seed(page);
  await page.goto("/");
  await expect(page.locator(".repo-workspace")).toBeVisible({ timeout: 30_000 });
  await page.waitForTimeout(500);

  await page.locator(".overview-toggle").click();
  await expect(page.locator(".overview-host")).toBeVisible();
  const badge = page.locator("button[title^='Open on minipc']");
  await expect(badge).toBeVisible();
  await badge.click();

  await expect(page.locator(".overview-host")).toHaveCount(0);
  await expect(page.locator(".repo-workspace")).toBeVisible();
  await expect(page.locator(".repo-header .branch-chip")).toHaveAttribute(
    "aria-label",
    /host-branch/,
  );
  await expect(page.locator(".repo-header .repo-name")).toHaveText("acme/jellyplay");
  expect(tracked.errors).toEqual([]);
});

test("repository picker searches worktree branches and switches machines by keyboard", async ({ page }) => {
  const tracked = trackErrors(page);
  await seed(page);
  await page.goto("/");
  await page.locator(".repo-header .repo-name").click({ timeout: 30_000 });
  const picker = page.getByRole("dialog", { name: "Quick switcher" });
  const search = picker.getByRole("combobox");
  await expect(search).toBeFocused();
  await search.fill("feature/metrics");
  await expect(picker.getByRole("option")).toContainText("/tmp/metrics");
  await search.fill("minipc");
  await expect(picker.getByRole("option")).toContainText("/srv/jellyplay");
  await search.press("Enter");
  await expect(picker).toBeHidden();
  await expect(page.locator(".repo-header .branch-chip")).toHaveAttribute("aria-label", /host-branch/);
  expect(tracked.errors).toEqual([]);
});

test("a late worktree list keeps the selected machine highlighted", async ({ page }) => {
  await seed(page);
  await page.goto("/");
  await expect(page.locator(".repo-header .repo-name")).toBeVisible({ timeout: 30_000 });
  await page.evaluate(() => {
    const runtime = window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, ...args: unknown[]) => Promise<unknown> };
      releaseWorktrees: () => void;
    };
    const ipc = runtime.__TAURI_INTERNALS__;
    const invoke = ipc.invoke.bind(ipc);
    const gate = new Promise<void>((resolve) => { runtime.releaseWorktrees = resolve; });
    ipc.invoke = async (cmd, ...args) => {
      if (cmd === "worktrees") await gate;
      return invoke(cmd, ...args);
    };
  });
  await page.locator(".repo-header .repo-name").click();
  const picker = page.getByRole("dialog", { name: "Quick switcher" });
  const search = picker.getByRole("combobox");
  await expect(picker.getByText("Loading worktrees…")).toBeVisible();
  await expect(picker.getByRole("option", { name: /minipc/ })).toBeVisible();
  await search.press("ArrowDown");
  const selected = picker.getByRole("option", { selected: true });
  await expect(selected).toContainText("minipc");
  await page.evaluate(() => (window as unknown as { releaseWorktrees: () => void }).releaseWorktrees());
  await expect(picker.getByText("feature/metrics")).toBeVisible();
  await expect(selected).toContainText("minipc");
  await search.press("Escape");
  await expect(page.locator(".repo-header .repo-name")).toBeFocused();
});
