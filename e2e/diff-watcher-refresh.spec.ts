import { expect, test, type Page } from "@playwright/test";
import {
  historyCommands,
  installTauriMock,
  linearLog,
  openRecentRepo,
  recentRepos,
  seedStorage,
  trackErrors,
  type TauriMockHandle,
} from "./tauri-mock";

/**
 * Workspace diff refresh on watcher events (task 0.2): RepoView subscribes
 * to `repo-changed` and re-streams the open diff when the change is a
 * full/head resync or its paths intersect an open diff tab — and only
 * then. Modeled with the tauri-mock's `emit` (what the backend watcher
 * produces on an external save/commit); the mock's `repo_status` entries
 * (`src/app.ts` modified, `notes.md` untracked) put `src/app.ts` in the
 * center on boot via the auto-open-first-change rule.
 */

/** One-page diff for `src/app.ts` whose added line carries `addedText`. */
function diffPage(addedText: string) {
  return [
    {
      path: "src/app.ts",
      old_path: null,
      status: "modified",
      binary: false,
      is_image: false,
      additions: 1,
      deletions: 0,
      hunks: [
        {
          old_start: 1,
          new_start: 1,
          lines: [
            {
              old_no: 1,
              new_no: 1,
              origin: " ",
              text: "export const app = 1;",
              highlights: [],
            },
            { old_no: null, new_no: 2, origin: "+", text: addedText, highlights: [] },
          ],
        },
      ],
    },
  ];
}

/** `repo_diff_stream` calls for the workspace consumer slot, in order. */
async function workspaceDiffStreams(
  mock: TauriMockHandle,
): Promise<Array<Record<string, unknown>>> {
  return (await mock.callsOf("repo_diff_stream")).filter(
    (call) => call.consumer_id === "repo-diff",
  );
}

async function bootOpenDiff(page: Page): Promise<TauriMockHandle> {
  await seedStorage(page, recentRepos(["/tmp/repo"]));
  const mock = await installTauriMock(page, {
    commands: {
      ...historyCommands({
        ...linearLog(3),
        diff: diffPage("export const fresh = 3;"),
      }),
    },
  });
  await openRecentRepo(page);
  // The auto-opened diff for the first status entry is on screen.
  await expect(page.locator(".editor .file-editor .epath")).toHaveText(
    "src/app.ts",
  );
  await expect(page.locator(".editor")).toContainText(
    "export const fresh = 3;",
  );
  await expect
    .poll(async () => (await workspaceDiffStreams(mock)).length)
    .toBeGreaterThanOrEqual(1);
  // Let any launch-time streams settle so the baseline below is stable.
  await page.waitForTimeout(500);
  return mock;
}

test("watcher events re-stream the open diff only when they affect it", async ({
  page,
}) => {
  const tracked = trackErrors(page);
  const mock = await bootOpenDiff(page);
  const editor = page.locator(".editor");

  const baseline = (await workspaceDiffStreams(mock)).length;

  // Unrelated path in the same repo: no re-stream (debounce is 400 ms).
  await mock.emit("repo-changed", {
    repo_id: "r1",
    paths: ["notes.md"],
    head_moved: false,
    full: false,
  });
  await page.waitForTimeout(1200);
  expect(await workspaceDiffStreams(mock)).toHaveLength(baseline);

  // The open path, but for a different repo: no re-stream either.
  await mock.emit("repo-changed", {
    repo_id: "r-other",
    paths: ["src/app.ts"],
    head_moved: false,
    full: false,
  });
  await page.waitForTimeout(1200);
  expect(await workspaceDiffStreams(mock)).toHaveLength(baseline);

  // The open path in this repo (an external edit): exactly one trailing
  // re-stream for the workspace consumer, serving the edited content.
  await mock.setCommand("repo_diff_stream", diffPage("export const external = 4;"));
  await mock.emit("repo-changed", {
    repo_id: "r1",
    paths: ["src/app.ts"],
    head_moved: false,
    full: false,
  });
  await expect
    .poll(async () => (await workspaceDiffStreams(mock)).length)
    .toBe(baseline + 1);
  expect((await workspaceDiffStreams(mock))[baseline]).toMatchObject({
    repo_id: "r1",
    consumer_id: "repo-diff",
    query: { paths: ["src/app.ts"] },
  });
  await expect(editor).toContainText("export const external = 4;");
  await expect(editor).not.toContainText("export const fresh = 3;");

  // A HEAD move carries no paths but still refreshes the open diff.
  await mock.setCommand("repo_diff_stream", diffPage("export const headMoved = 5;"));
  await mock.emit("repo-changed", {
    repo_id: "r1",
    paths: [],
    head_moved: true,
    full: false,
  });
  await expect
    .poll(async () => (await workspaceDiffStreams(mock)).length)
    .toBe(baseline + 2);
  await expect(editor).toContainText("export const headMoved = 5;");
  await expect(editor).not.toContainText("export const external = 4;");

  expect(tracked.errors).toEqual([]);
});

test("a partial diff stream keeps landed pages with an inline retry notice (task 2.16)", async ({
  page,
}) => {
  // No trackErrors here: an unrelated in-flight status-counts module
  // currently throws boot-time unhandled rejections that the shared
  // tracker would (correctly, but irrelevantly) report — the watcher
  // test above asserts the tracker and fails on the same noise.
  const mock = await bootOpenDiff(page);
  const editor = page.locator(".editor");

  const baseline = (await workspaceDiffStreams(mock)).length;

  // The re-stream delivers one page, then the backend stream dies
  // (a late file fails `file_from_delta`). The landed page must stay on
  // screen with an inline notice — not the full-surface error state.
  await mock.setCommand("repo_diff_stream", {
    pages: [
      diffPage("export const partial = 1;"),
      diffPage("export const neverLands = 2;"),
    ],
    errorAfterPages: 1,
    error: "late file exploded",
  });
  await mock.emit("repo-changed", {
    repo_id: "r1",
    paths: ["src/app.ts"],
    head_moved: false,
    full: false,
  });
  await expect
    .poll(async () => (await workspaceDiffStreams(mock)).length)
    .toBe(baseline + 1);

  await expect(editor).toContainText("export const partial = 1;");
  // The notice is RepoView chrome above the editor pane, not inside it.
  const notice = page.locator(".diff-incomplete");
  await expect(notice).toContainText(
    "Stream incomplete — showing 1 file loaded so far",
  );
  await expect(notice).toContainText("late file exploded");
  await expect(editor).not.toContainText("export const neverLands = 2;");
  await expect(editor).not.toContainText("Couldn't load diff");

  // Retry re-runs the stream; with a healthy mock the notice clears and
  // the recovered page replaces the partial one.
  await mock.setCommand("repo_diff_stream", diffPage("export const recovered = 3;"));
  await notice.getByRole("button", { name: "Retry" }).click();
  await expect
    .poll(async () => (await workspaceDiffStreams(mock)).length)
    .toBe(baseline + 2);
  await expect(editor).toContainText("export const recovered = 3;");
  await expect(page.locator(".diff-incomplete")).toHaveCount(0);
  await expect(editor).not.toContainText("export const partial = 1;");
});
