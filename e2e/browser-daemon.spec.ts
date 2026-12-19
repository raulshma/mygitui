import { expect, test, type Page } from "@playwright/test";
import { execSync, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, readFileSync, existsSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/**
 * Browser Client E2E against a real Host daemon (spec 01.5/08 WP4,
 * Milestone 3 PWA): the daemon serves the embedded bundle over TLS,
 * the browser loads it, pairs via the prompt flow (code read from the
 * Host-side display file, exactly what `mygitui host admin pair-code`
 * prints), and drives a Session over MGP/WSS. The PWA surface
 * (manifest, service worker, cache controls, offline relaunch) and
 * transport reconnection across a daemon restart are exercised
 * against the same real Host.
 *
 * Requires `cargo build --bin mygitui` to have run (CI builds the
 * daemon before this job — see .github/workflows/ci.yml) and a
 * frontend `dist/` build for the embedded bundle. Locally the suite
 * SKIPS when the binary is absent; CI sets `MYGITUI_REQUIRE_DAEMON=1`
 * so an unbuilt daemon FAILS the job instead of silently skipping
 * (Milestone 3 exit check).
 */

const BIN = join(process.cwd(), "src-tauri/target/debug/mygitui");
const PORT = 19433;
const REQUIRE_DAEMON = process.env.MYGITUI_REQUIRE_DAEMON === "1";

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function spawnDaemon(dataDir: string): ChildProcess {
  return spawn(BIN, ["host", "daemon"], {
    env: {
      ...process.env,
      MYGITUI_HOST_DATA: dataDir,
      MYGITUI_HOST_TCP_PORT: String(PORT),
      MYGITUI_HOST_NO_MDNS: "1",
      XDG_RUNTIME_DIR: mkdtempSync(join(tmpdir(), "mygitui-run-")),
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
}

async function waitForBundle(): Promise<void> {
  const deadline = Date.now() + 20_000;
  // Poll with curl (accepts the self-signed cert) until the bundle answers.
  for (;;) {
    try {
      const out = execSync(`curl -sk https://127.0.0.1:${PORT}/`, {
        encoding: "utf8",
        timeout: 5_000,
      });
      if (out.includes("mygitui")) return;
    } catch {}
    if (Date.now() > deadline) throw new Error("daemon bundle route never answered");
    await sleep(250);
  }
}

/** Answer the pairing PromptDialog with the code displayed Host-side. */
async function pairViaPrompt(page: Page, dataDir: string): Promise<void> {
  const displayFile = join(dataDir, "pairing", "pending.display");
  // Drop any previous test's code so the poll below can only ever
  // observe THIS context's fresh pair.begin display.
  rmSync(displayFile, { force: true });
  await page.goto(`https://127.0.0.1:${PORT}/`);
  let code = "";
  const deadline = Date.now() + 20_000;
  while (!code && Date.now() < deadline) {
    try {
      const text = readFileSync(displayFile, "utf8");
      const candidate = text.split(":").slice(1).join(":").trim();
      if (/^\d{6}$/.test(candidate)) code = candidate;
    } catch {}
    if (!code) await sleep(200);
  }
  expect(code, "pairing code displayed host-side").toBeTruthy();
  const codeBox = page.getByRole("textbox").first();
  await expect(codeBox).toBeVisible({ timeout: 10_000 });
  await codeBox.fill(code);
  await page.getByRole("button", { name: "Pair" }).click();
}

/** The MGP client ack (set once pairing + handshake completed). */
async function waitForAck(page: Page): Promise<string> {
  let hostId = "";
  await expect
    .poll(
      async () => {
        hostId = await page.evaluate(() => {
          const client = (window as unknown as Record<string, unknown>)
            .__mygituiWsClient as { ack?: { host_id?: string } } | undefined;
          return client?.ack?.host_id ?? "";
        });
        return hostId;
      },
      { timeout: 25_000, intervals: [500] },
    )
    .toBeTruthy();
  return hostId;
}

test.describe("browser client against daemon", () => {
  // Serial: every test shares ONE daemon on a fixed port and one
  // pairing-display file, and the restart test kills that daemon —
  // parallel workers would race the display file and each other's
  // Host. (The config's fullyParallel stays for the other specs.)
  test.describe.configure({ mode: "serial" });
  let daemon: ChildProcess | null = null;
  let dataDir = "";
  let repoDir = "";

  test.beforeAll(async () => {
    if (!existsSync(BIN)) {
      if (REQUIRE_DAEMON) {
        throw new Error(
          "mygitui binary not built but MYGITUI_REQUIRE_DAEMON=1 " +
            "(CI must `cargo build --bin mygitui` before the browser job; " +
            "a skipped daemon test must never pass silently)",
        );
      }
      test.skip(true, "mygitui binary not built (cargo build --bin mygitui)");
    }
    dataDir = mkdtempSync(join(tmpdir(), "mygitui-browser-e2e-"));
    repoDir = mkdtempSync(join(tmpdir(), "mygitui-browser-repo-"));
    execSync("git init -q .", { cwd: repoDir });
    execSync("git config user.email e2e@example.com && git config user.name E2E", {
      cwd: repoDir,
    });
    writeFileSync(join(repoDir, "README.md"), "hello\n");
    execSync("git add . && git commit -qm init", { cwd: repoDir });

    daemon = spawnDaemon(dataDir);
    await waitForBundle();
  });

  test.afterAll(() => {
    daemon?.kill("SIGTERM");
  });

  test("loads bundle, pairs via prompt, opens a session over WSS", async ({ browser }) => {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();

    await pairViaPrompt(page, dataDir);

    // The app shell mounts (splash replaced by the real UI).
    await expect(page.getByText(/mygitui/i).first()).toBeVisible({ timeout: 20_000 });
    const hostId = await waitForAck(page);

    // The daemon MGP client paired and answered host.info.
    const result = await page.evaluate(
      async (repo: string) => {
        const client = (window as unknown as Record<string, unknown>)
          .__mygituiWsClient as {
          ack?: { host_id?: string; fingerprint?: string };
          request: (op: string, params: unknown) => Promise<unknown>;
        } | undefined;
        if (!client?.ack?.host_id) return { error: "no ack" };
        const opened = (await client.request("session.open", {
          path: repo,
        })) as { sessionId?: string };
        const status = (await client.request("repo_status", {
          // repo_id comes back from session.open's repoInfo
          repo_id: ((opened as Record<string, unknown>).repoInfo as
            | { repo_id?: string }
            | undefined)?.repo_id,
        })) as unknown;
        return { hostId: client.ack.host_id, sessionId: opened.sessionId, status };
      },
      repoDir,
    );
    expect(result.error).toBeUndefined();
    expect(result.hostId).toBe(hostId);
    expect(result.sessionId).toBeTruthy();
    await context.close();
  });

  test("browser UI opens a repo through the Host folder picker", async ({ browser }) => {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();

    await pairViaPrompt(page, dataDir);
    await waitForAck(page);

    // Developer grant host-side for every pairing in this shared
    // test daemon (repo_open is mutating-classified; fresh browser
    // pairings start as Viewer).
    let granted = false;
    const grantDeadline = Date.now() + 15_000;
    while (!granted && Date.now() < grantDeadline) {
      try {
        const list = JSON.parse(
          readFileSync(join(dataDir, "pairing", "clients.json"), "utf8"),
        ) as Array<{ client_id?: string }>;
        for (const entry of list) {
          if (entry.client_id) {
            execSync(`"${BIN}" host admin grant ${entry.client_id} developer`, {
              env: { ...process.env, MYGITUI_HOST_DATA: dataDir },
            });
          }
        }
        granted = list.length > 0;
      } catch {}
      if (!granted) await sleep(250);
    }
    expect(granted, "developer grant applied").toBe(true);

    // No native picker exists in the browser bundle: "Add folder…"
    // must open the in-app Host path picker (previously a silent
    // no-op — the browser Client could not open any repo in the UI).
    await page.getByRole("button", { name: "Add folder…" }).first().click();
    await expect(page.getByRole("dialog")).toBeVisible({ timeout: 10_000 });
    await page.getByLabel(/Folder path on Host/).fill(repoDir);
    await page.getByRole("button", { name: "Go", exact: true }).click();
    await page.getByRole("button", { name: "Use this folder" }).click();

    // Added to the library; its row opens the tab on the serving Host.
    const repoName = repoDir.split("/").pop() ?? "";
    const openButton = page.getByRole("button", { name: new RegExp(`^Open ${repoName}$`) });
    await expect(openButton).toBeVisible({ timeout: 15_000 });
    await openButton.click();

    // The tab lands selected with the fixture commit in History.
    await expect(
      page.getByRole("tab", { name: new RegExp(repoName) }),
    ).toBeVisible({ timeout: 20_000 });
    await expect(page.getByText("init", { exact: true }).first()).toBeVisible({
      timeout: 20_000,
    });
    await context.close();
  });

  test("serves PWA manifest, service worker and cache controls over HTTPS", async ({
    browser,
  }) => {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();
    await page.goto(`https://127.0.0.1:${PORT}/`);

    const pwa = await page.evaluate(async () => {
      async function probe(path: string) {
        const res = await fetch(path);
        return {
          status: res.status,
          contentType: res.headers.get("content-type") ?? "",
          cacheControl: res.headers.get("cache-control") ?? "",
          swAllowed: res.headers.get("service-worker-allowed") ?? "",
          body: await res.text(),
        };
      }
      const manifest = await probe("/manifest.webmanifest");
      const worker = await probe("/sw.js");
      const shell = await probe("/");
      const scriptSrc =
        document.querySelector<HTMLScriptElement>('script[type="module"]')?.src ?? "";
      const assetPath = scriptSrc ? new URL(scriptSrc).pathname : "";
      const asset = assetPath ? await probe(assetPath) : null;
      return { manifest, worker, shell, asset };
    });

    // Manifest: standalone installable app served as manifest+json.
    expect(pwa.manifest.status).toBe(200);
    expect(pwa.manifest.contentType).toContain("application/manifest+json");
    const manifestJson = JSON.parse(pwa.manifest.body) as {
      name?: string;
      display?: string;
      start_url?: string;
      icons?: Array<{ sizes?: string }>;
    };
    expect(manifestJson.name).toBe("mygitui");
    expect(manifestJson.display).toBe("standalone");
    expect(manifestJson.start_url).toBe("/");
    expect(manifestJson.icons?.length).toBeGreaterThanOrEqual(2);
    expect(pwa.manifest.cacheControl).toContain("no-cache");

    // Service worker: root scope, revalidating (fresh update checks).
    expect(pwa.worker.status).toBe(200);
    expect(pwa.worker.cacheControl).toContain("no-cache");
    expect(pwa.worker.swAllowed).toBe("/");
    expect(pwa.worker.body).toContain("mygitui-shell-");

    // Shell document revalidates; hashed assets are immutable.
    expect(pwa.shell.cacheControl).toContain("no-cache");
    expect(pwa.asset?.cacheControl).toContain("immutable");
    await context.close();
  });

  test("registers the service worker, survives refresh and relaunches offline", async ({
    browser,
  }) => {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();

    await pairViaPrompt(page, dataDir);
    await waitForAck(page);

    // The worker activates and takes control of the page.
    await expect
      .poll(
        async () =>
          page.evaluate(async () => {
            const reg = await navigator.serviceWorker.getRegistration();
            return Boolean(reg?.active);
          }),
        { timeout: 15_000, intervals: [250] },
      )
      .toBe(true);
    const controlled = await page.evaluate(
      () => navigator.serviceWorker.controller !== null,
    );
    expect(controlled).toBe(true);

    // Refresh: the paired identity persists (IndexedDB), so the
    // Client reconnects paired without another pairing prompt.
    await page.reload();
    await waitForAck(page);

    // Offline relaunch: the cached shell + assets boot the app (the
    // MGP transport stays down, labelled degraded, until the Host
    // is reachable again).
    await context.setOffline(true);
    try {
      await page.reload();
      await expect(page.getByText(/mygitui/i).first()).toBeVisible({ timeout: 20_000 });
      const offlineControlled = await page.evaluate(
        () => navigator.serviceWorker.controller !== null,
      );
      expect(offlineControlled).toBe(true);
    } finally {
      await context.setOffline(false);
      await context.close();
    }
  });

  // Last in this file: restarts the shared daemon.
  test("reconnects to the same Host after a daemon restart", async ({ browser }) => {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();

    await pairViaPrompt(page, dataDir);
    const hostId = await waitForAck(page);

    const exited = new Promise<void>((resolve) => daemon?.once("exit", () => resolve()));
    daemon?.kill("SIGTERM");
    await Promise.race([exited, sleep(5_000)]);
    // Wait for the listener to actually release the port so the
    // respawned daemon is the one answering waitForBundle.
    const downDeadline = Date.now() + 5_000;
    for (;;) {
      try {
        execSync(`curl -sk --max-time 2 https://127.0.0.1:${PORT}/`, {
          encoding: "utf8",
          timeout: 3_000,
        });
      } catch {
        break;
      }
      if (Date.now() > downDeadline) break;
      await sleep(250);
    }
    daemon = spawnDaemon(dataDir);
    await waitForBundle();

    // The browser transport notices the drop and reconnects paired
    // (backoff is sub-second initially), proving refresh/restart
    // resilience without a new pairing ceremony.
    await expect
      .poll(
        async () =>
          page.evaluate(async () => {
            const client = (window as unknown as Record<string, unknown>)
              .__mygituiWsClient as {
              ack?: { host_id?: string };
              request: (op: string, params: unknown) => Promise<unknown>;
            } | undefined;
            if (!client?.ack?.host_id) return "";
            try {
              await client.request("host.info", {});
              return client.ack.host_id;
            } catch {
              return "";
            }
          }),
        { timeout: 25_000, intervals: [500] },
      )
      .toBe(hostId);
    await context.close();
  });
});
