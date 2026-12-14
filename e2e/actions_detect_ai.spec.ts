/**
 * AI detect-actions e2e: the Actions panel's "Detect with AI…" button
 * gathers project evidence (static summary + root layout + README head
 * through the mocked workspace FS), runs the single-shot detect-actions
 * feature against a routed OpenRouter fake, and the review dialog saves
 * the picked proposal as a repo custom action.
 */

import { expect, test, type Page, type Route } from "@playwright/test";
import {
  installTauriMock,
  openPanel,
  openRecentRepo,
  recentRepos,
  seedStorage,
  trackErrors,
} from "./tauri-mock";

const AI_KEY = "mygitui.ai";

const REPLY = JSON.stringify({
  actions: [
    {
      name: "Seed DB",
      command: "make seed",
      kind: "run",
      watch: false,
      why: "Makefile target seed",
    },
  ],
});

/** Routes OpenRouter (models probe + completions), capturing request bodies. */
async function interceptOpenRouter(
  page: Page,
  bodies: string[],
): Promise<void> {
  await page.route("**openrouter.ai/api/v1/models", async (route: Route) => {
    await route.fulfill({
      status: 200,
      content_type: "application/json",
      body: JSON.stringify({
        data: [{ id: "anthropic/claude-sonnet-4.5", name: "Claude Sonnet 4.5" }],
      }),
    });
  });
  await page.route("**openrouter.ai/api/v1/chat/completions", async (route: Route) => {
    const raw = route.request().postData() ?? "";
    bodies.push(raw);
    let stream = false;
    try {
      stream = (JSON.parse(raw) as { stream?: boolean }).stream === true;
    } catch {
      stream = false;
    }
    if (stream) {
      const events = [
        `data: ${JSON.stringify({ id: "c1", choices: [{ delta: { content: REPLY } }] })}\n\n`,
        `data: ${JSON.stringify({
          id: "c1",
          choices: [{ delta: {}, finish_reason: "stop" }],
          usage: { prompt_tokens: 12, completion_tokens: 6, total_tokens: 18 },
        })}\n\n`,
        "data: [DONE]\n\n",
      ];
      await route.fulfill({
        status: 200,
        content_type: "text/event-stream",
        body: events.join(""),
      });
      return;
    }
    await route.fulfill({
      status: 200,
      content_type: "application/json",
      body: JSON.stringify({
        id: "c1",
        choices: [
          {
            index: 0,
            message: { role: "assistant", content: REPLY },
            finish_reason: "stop",
          },
        ],
        usage: { prompt_tokens: 12, completion_tokens: 6, total_tokens: 18 },
      }),
    });
  });
}

test("AI-detected actions land in a review dialog and save as custom actions", async ({ page }) => {
  const tracked = trackErrors(page);
  const bodies: string[] = [];
  await interceptOpenRouter(page, bodies);

  await installTauriMock(page, {
    commands: {
      project_detect: [
        {
          kind: "node",
          name: "web",
          path: ".",
          detected_from: ["package.json"],
          scripts: [
            {
              id: "node:.:test",
              label: "test",
              command: "npm test",
              kind: "test",
              watch: false,
            },
          ],
        },
      ],
      secrets_get: "sk-or-v1-e2e-key",
      opencode_serve_status: { running: false, url: null, error: "no cli" },
      opencode_serve_start: { running: false, url: null, error: "no cli" },
    },
  });
  await seedStorage(page, {
    ...recentRepos(["/tmp/repo"]),
    [AI_KEY]: JSON.stringify({
      backend: "openrouter",
      allowFallback: true,
      repoOptIn: { r1: true },
    }),
  });

  await openRecentRepo(page);
  await openPanel(page, "Actions");

  const detect = page.getByRole("button", { name: "Detect actions with AI" });
  await expect(detect).toBeVisible();
  await detect.click();

  // The review dialog opens with the proposal; the request that produced
  // it carried the gathered evidence (static summary first).
  await expect(page.getByRole("heading", { name: "AI-detected actions" })).toBeVisible({
    timeout: 20_000,
  });
  await expect(page.getByLabel("Action command", { exact: true })).toHaveValue("make seed");
  expect(bodies.some((b) => b.includes("Already detected statically"))).toBe(true);
  expect(bodies.some((b) => b.includes("npm test"))).toBe(true);

  await page.getByRole("button", { name: /Save 1 custom action/ }).click();

  await expect(page.getByRole("heading", { name: "AI-detected actions" })).toBeHidden();
  const stored = await page.evaluate(() => localStorage.getItem("mygitui.actions"));
  expect(stored).not.toBeNull();
  const parsed = JSON.parse(stored as string) as {
    defs: Array<{ name: string; command: string; scope: string; repoRoot?: string }>;
  };
  expect(parsed.defs).toHaveLength(1);
  expect(parsed.defs[0]).toMatchObject({
    name: "Seed DB",
    command: "make seed",
    scope: "repo",
    repoRoot: "/tmp/repo",
  });

  expect(tracked.errors).toEqual([]);
  await tracked.attach(test.info());
});
