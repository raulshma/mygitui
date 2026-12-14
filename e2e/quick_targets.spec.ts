/**
 * Quick targets footer menu e2e (adapted mini-mode dialog): the chip is
 * always shown in the status bar; clicking opens the dialog over the
 * Local Host / paired Hosts / legacy Devices; "Hide for this repo"
 * removes the chip for the active repository.
 */

import { expect, test } from "@playwright/test";
import {
  installTauriMock,
  openRecentRepo,
  recentRepos,
  seedStorage,
  trackErrors,
} from "./tauri-mock";

test("quick targets chip opens the dialog and can hide per repository", async ({ page }) => {
  const tracked = trackErrors(page);

  await seedStorage(page, recentRepos(["/tmp/repo"]));
  await installTauriMock(page, {
    commands: {
      hosts_list: {
        hosts: [
          {
            host_id: "h1",
            display_name: "Build box",
            fingerprint: "cd".repeat(32),
            endpoints: [{ transport: "tcp", address: "192.168.1.20", port: 9410 }],
            host_pubkey_b64: "",
            paired_at: "2026-01-01T00:00:00Z",
          },
        ],
      },
      host_local_status: {
        host_id: "local-1",
        display_name: "this machine",
        fingerprint: "ab".repeat(32),
        local: true,
        autostart: "enabled",
      },
      device_list: [
        {
          profile: {
            id: "d2",
            name: "CI runner",
            host: "10.0.0.5",
            port: 22,
            username: "raul",
            auth: { kind: "password", key_path: null, has_passphrase: false },
            poll_secs: 5,
            auto_connect: false,
            color: null,
          },
          status: "disconnected",
        },
      ],
    },
  });

  await openRecentRepo(page);

  const chip = page.locator(".sb-qt-chip");
  await expect(chip).toBeVisible();
  await chip.click();

  const popover = page.getByRole("dialog", { name: "Quick targets" });
  await expect(popover).toBeVisible();
  await expect(popover).toContainText("Build box");
  await expect(popover).toContainText("CI runner");
  await expect(popover).toContainText(/Daemon registered/);

  // Selecting the disconnected Device swaps the card to its Connect action.
  await popover.getByRole("button", { name: /CI runner/ }).click();
  await expect(popover.getByRole("button", { name: "Connect", exact: true })).toBeVisible();

  // Per-repo hide removes the chip for this repository (persisted).
  await popover.getByRole("button", { name: "Hide for this repo" }).click();
  await expect(page.locator(".sb-qt-chip")).toHaveCount(0);
  const stored = await page.evaluate(() => localStorage.getItem("mygitui.settings"));
  expect(stored).not.toBeNull();
  expect(stored).toContain("/tmp/repo");

  expect(tracked.errors).toEqual([]);
  await tracked.attach(test.info());
});
