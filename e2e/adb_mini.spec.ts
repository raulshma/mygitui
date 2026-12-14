/**
 * Android mini menu e2e (native mini mode): the footer chip opens the
 * mini dialog over a mocked adb backend — daemon card with latency,
 * device rows (online + unauthorized), state-gated quick actions, the
 * Kill op dispatching to the backend, and the last-command footer.
 */

import { expect, test } from "@playwright/test";
import {
  installTauriMock,
  openRecentRepo,
  recentRepos,
  seedStorage,
  trackErrors,
} from "./tauri-mock";

test("Android mini menu: chip opens dialog, Kill dispatches, unauthorized shows Prompt RSA", async ({
  page,
}) => {
  const tracked = trackErrors(page);

  await seedStorage(page, recentRepos(["/tmp/repo"]));
  const mock = await installTauriMock(page, {
    commands: {
      adb_snapshot: {
        available: true,
        adb_path: "/usr/bin/adb",
        endpoint: "127.0.0.1:5037",
        daemon_running: true,
        latency_ms: 3.24,
        devices: [
          {
            serial: "42191FDKD0018A",
            model: "Pixel 9 Pro",
            state: "online",
            transport: "usb",
            transport_label: "USB-C · Direct",
            api_level: 35,
            android_version: "15",
            abi: "arm64-v8a",
          },
          {
            serial: "R58M20ABC",
            model: "Pixel 7",
            state: "unauthorized",
            transport: "usb",
            transport_label: "USB-C · Pending RSA key",
            api_level: 34,
            android_version: "14",
            abi: "arm64-v8a",
          },
        ],
        scrcpy_running: [],
      },
      adb_history: [
        { label: "adb start-server", response: "ok", duration_ms: 42, failed: false },
      ],
      adb_daemon_kill: {
        label: "adb kill-server",
        duration_ms: 9,
        failed: false,
        output: "adb kill-server",
      },
    },
  });

  await openRecentRepo(page);

  const chip = page.locator(".sb-adb-chip");
  await expect(chip).toBeVisible();
  await chip.click();

  const popover = page.getByRole("dialog", { name: "Android devices" });
  await expect(popover).toBeVisible();
  await expect(popover).toContainText(/Running · 3\.2 ms · poll 2000 ms/);
  await expect(popover).toContainText("1 online · 1 unauth");
  await expect(popover).toContainText("Pixel 9 Pro");
  // Default active target is the online phone: mini's quick actions show.
  await expect(popover.getByRole("button", { name: "scrcpy" })).toBeVisible();
  await expect(popover).toContainText("$ adb start-server · 42 ms");

  // Selecting the unauthorized target swaps to the RSA guidance.
  await popover.getByRole("button", { name: /Select Pixel 7/ }).click();
  await expect(popover).toContainText(/tap Prompt RSA on the phone/);
  await expect(popover.getByRole("button", { name: "Prompt RSA" }).first()).toBeVisible();
  await expect(popover.getByRole("button", { name: "scrcpy" })).toHaveCount(0);

  // Kill dispatches exactly one backend op.
  await popover.getByRole("button", { name: "Kill" }).click();
  await expect
    .poll(async () => (await mock.callsOf("adb_daemon_kill")).length)
    .toBe(1);

  expect(tracked.errors).toEqual([]);
  await tracked.attach(test.info());
});
