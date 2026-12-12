import { expect, test } from "@playwright/test";
import { execSync, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, readFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/**
 * Browser Client E2E against a real Host daemon (spec 01.5/08 WP4):
 * the daemon serves the embedded bundle over TLS, the browser loads it,
 * pairs via the prompt flow (code read from the Host-side display file,
 * exactly what `mygitui host admin pair-code` prints), and drives a
 * Session over MGP/WSS. Requires `cargo build --bin mygitui` to have run
 * (CI does this before the browser job) and a frontend `dist/` build for
 * the embedded bundle.
 */

const BIN = join(process.cwd(), "src-tauri/target/debug/mygitui");
const PORT = 19433;

test.describe("browser client against daemon", () => {
  let daemon: ChildProcess | null = null;
  let dataDir = "";
  let repoDir = "";

  test.beforeAll(async () => {
    test.skip(!existsSync(BIN), "mygitui binary not built (cargo build --bin mygitui)");
    dataDir = mkdtempSync(join(tmpdir(), "mygitui-browser-e2e-"));
    repoDir = mkdtempSync(join(tmpdir(), "mygitui-browser-repo-"));
    execSync("git init -q .", { cwd: repoDir });
    execSync("git config user.email e2e@example.com && git config user.name E2E", {
      cwd: repoDir,
    });
    const { writeFileSync } = await import("node:fs");
    writeFileSync(join(repoDir, "README.md"), "hello\n");
    execSync("git add . && git commit -qm init", { cwd: repoDir });

    daemon = spawn(BIN, ["host", "daemon"], {
      env: {
        ...process.env,
        MYGITUI_HOST_DATA: dataDir,
        MYGITUI_HOST_TCP_PORT: String(PORT),
        MYGITUI_HOST_NO_MDNS: "1",
        XDG_RUNTIME_DIR: mkdtempSync(join(tmpdir(), "mygitui-run-")),
      },
      stdio: ["ignore", "pipe", "pipe"],
    });
    const deadline = Date.now() + 20_000;
    // Poll with curl (accepts the self-signed cert) until the bundle answers.
    for (;;) {
      try {
        const out = execSync(`curl -sk https://127.0.0.1:${PORT}/`, {
          encoding: "utf8",
          timeout: 5_000,
        });
        if (out.includes("mygitui")) break;
      } catch {}
      if (Date.now() > deadline) throw new Error("daemon bundle route never answered");
      await new Promise((r) => setTimeout(r, 250));
    }
  });

  test.afterAll(() => {
    daemon?.kill("SIGTERM");
  });

  test("loads bundle, pairs via prompt, opens a session over WSS", async ({ browser }) => {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();

    await page.goto(`https://127.0.0.1:${PORT}/`);

    // Answer the pairing PromptDialog (pre-mount, docs/contracts.md
    // dialog rule) with the code the Host displays.
    const displayFile = join(dataDir, "pairing", "pending.display");
    let code = "";
    const deadline = Date.now() + 20_000;
    while (!code && Date.now() < deadline) {
      try {
        const text = readFileSync(displayFile, "utf8");
        const candidate = text.split(":").slice(1).join(":").trim();
        if (/^\d{6}$/.test(candidate)) code = candidate;
      } catch {}
      if (!code) await new Promise((r) => setTimeout(r, 200));
    }
    expect(code, "pairing code displayed host-side").toBeTruthy();
    const codeBox = page.getByRole("textbox").first();
    await expect(codeBox).toBeVisible({ timeout: 10_000 });
    await codeBox.fill(code);
    await page.getByRole("button", { name: "Pair" }).click();

    // The app shell mounts (splash replaced by the real UI).
    await expect(page.getByText(/mygitui/i).first()).toBeVisible({ timeout: 20_000 });

    // Pairing completes asynchronously (prompt → confirm → paired
    // reconnect); wait for the MGP client ack to appear.
    await expect
      .poll(
        async () =>
          page.evaluate(() => {
            const client = (window as unknown as Record<string, unknown>)
              .__mygituiWsClient as { ack?: { host_id?: string } } | undefined;
            return client?.ack?.host_id ?? "";
          }),
        { timeout: 25_000, intervals: [500] },
      )
      .toBeTruthy();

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
    expect(result.hostId).toBeTruthy();
    expect(result.sessionId).toBeTruthy();
    await context.close();
  });
});
