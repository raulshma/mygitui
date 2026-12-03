<script lang="ts">
  /**
   * BlameView (B3 lane) — virtualized line-by-line blame for one file.
   *
   * HOW TO MOUNT (HistoryView already wires this from its commit-detail file
   * list; to mount from RepoView or anywhere else):
   *   import BlameView from "$lib/components/panels/BlameView.svelte";
   *   <BlameView repoId={tab.id} path="src/main.rs" from={selectedSha} />
   * `from` is optional (blames the file as of HEAD when omitted).
   *
   * Rendering: contiguous lines with the same authoring sha are grouped under
   * one header row (sha chip + author + date + line count); line rows show
   * only line number + text, so the header "collapses" the repeated metadata.
   * All rows have a fixed height and are virtualized over an independently
   * scrolling pane via the shared VirtualList (spacer + absolute rows).
   * Clicking a sha shows the M2 placeholder toast (commit actions land in M2).
   *
   * M12 (lane C): every line row carries an age tint derived from its
   * authoring commit's signature time (newest = strongest accent, oldest =
   * faded; ratios computed once per result in blameModel.ts) plus a hover
   * tooltip (author + date). Clicking a LINE offers a re-blame action
   * "Blame from <sha>'s parent" (root commits have none) which pushes onto
   * a breadcrumb stack — "Back" pops it. Sha chips keep emitting
   * history-select-commit.
   */
  import { readFile, repoBlame, statFile, streamLog } from "$lib/ipc/client";
  import { toast } from "$lib/toast";
  import { emitUiEvent } from "$lib/palette/events";
  import type { BlameLine, LogFilter } from "$lib/ipc/types";
  import {
    formatDateTime,
    formatRelativeTime,
    hashHue,
  } from "$lib/git/format";
  import { ageBackground, ageRatios, buildBlameQuery } from "./blameModel";
  import { blameQueryPrefs } from "./blameQuery.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { showMenuAt, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import VirtualList from "$lib/components/layout/VirtualList.svelte";
  import { ai } from "$lib/ai/ai.svelte";
  import { aiResultMeta } from "$lib/ai/usage";

  const iconClose = $derived(appIcon("close")!);
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import EmptyState from "../layout/EmptyState.svelte";
  import { describeError } from "$lib/errors";

  let {
    repoId,
    path,
    from = undefined,
  }: {
    repoId: string;
    path: string;
    from?: string;
  } = $props();

  const ROW_HEIGHT = 24;
  const OVERSCAN = 12;

  /** One rendered row: either a group header or a blame line. */
  interface BlameRow {
    kind: "group" | "line";
    sha: string;
    line?: BlameLine;
    count?: number;
  }

  let lines = $state.raw<BlameLine[] | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let reqToken = 0;

  // -- M12: re-blame breadcrumb stack -----------------------------------------

  /** Parent `from` revisions to blame through, deepest last. */
  let blameFrom = $state<string[]>([]);
  /** Current re-blame offer ("Blame from <sha>'s parent"). */
  let reblame = $state<{ sha: string; parent: string } | null>(null);

  // -- extended blame query (repo_blame's BlameQuery) --------------------------
  //
  // The three toggles live in the session-level `blameQueryPrefs` store
  // (shared by every mounted BlameView, survives blame open/close);
  // `oldest` is a per-view bound (a query input, like the revision).

  /** Oldest commit bound (`git blame <oldest>..<from>`), as typed. */
  let oldest = $state("");
  /** Whether `.git-blame-ignore-revs` exists at the workdir root — the
   *  ignore-revs toggle only means something with the file present. */
  let hasIgnoreRevsFile = $state(false);

  // Cheap probe on view open (and repo switch): the backend statFile
  // rejects for a missing path, which maps to "no ignore-revs file".
  $effect(() => {
    const id = repoId;
    hasIgnoreRevsFile = false;
    statFile(id, ".git-blame-ignore-revs")
      .then(() => {
        if (id === repoId) hasIgnoreRevsFile = true;
      })
      .catch(() => {
        if (id === repoId) hasIgnoreRevsFile = false;
      });
  });

  // An ignore-revs toggle without the file is meaningless — flip it off
  // when the file vanishes (branch switch, new clone).
  $effect(() => {
    if (!hasIgnoreRevsFile) blameQueryPrefs.ignoreRevs = false;
  });

  /** sha → parents (blame commits are immutable; cache for the view's life). */
  const parentsCache = new Map<string, string[]>();

  const PARENT_LOG_FILTER: LogFilter = {
    text: null,
    regex: false,
    author: null,
    path: null,
    refs: [],
    follow: false,
    limit: 1,
  };

  /** The revision currently being blamed (stack top, else the prop). */
  const effectiveFrom = $derived(
    blameFrom.length > 0 ? blameFrom[blameFrom.length - 1] : from,
  );

  // A new target file/repo/prop rev invalidates the re-blame walk.
  $effect(() => {
    void repoId;
    void path;
    void from;
    blameFrom = [];
    reblame = null;
  });

  /** Parents of `sha` (fetch once through the log stream; null = unknown). */
  async function parentsOf(sha: string): Promise<string[] | null> {
    const cached = parentsCache.get(sha);
    if (cached) return cached;
    try {
      const parents = await new Promise<string[]>((resolve, reject) => {
        let settled = false;
        void streamLog(
          repoId,
          { ...PARENT_LOG_FILTER, refs: [sha], limit: 1 },
          (page) => {
            if (settled) return;
            settled = true;
            resolve(page.commits.find((c) => c.sha === sha)?.parents ?? []);
          },
          "blame-parent",
        )
          .then(() => {
            if (!settled) {
              settled = true;
              reject(new Error("log stream ended without delivering a page"));
            }
          })
          .catch(reject);
      });
      parentsCache.set(sha, parents);
      return parents;
    } catch {
      return null;
    }
  }

  async function lineClick(sha: string): Promise<void> {
    if (loading) return;
    const parents = await parentsOf(sha);
    if (parents === null) {
      toast(`Could not look up ${sha.slice(0, 8)} — cannot re-blame`, {
        kind: "error",
      });
      return;
    }
    if (parents.length === 0) {
      toast(`${sha.slice(0, 8)} is the root commit — no parent to blame from`);
      return;
    }
    reblame = { sha, parent: parents[0] };
  }

  /** Pushes the offered parent onto the stack (the load effect follows). */
  function doReblame(): void {
    if (!reblame) return;
    blameFrom = [...blameFrom, reblame.parent];
    reblame = null;
  }

  /** Pops one breadcrumb level ("Back"). */
  function reblameBack(): void {
    blameFrom = blameFrom.slice(0, -1);
    reblame = null;
  }

  // Flat render list: group headers interleaved with their lines.
  const rows = $derived.by(() => {
    const ls = lines ?? [];
    const out: BlameRow[] = [];
    let i = 0;
    while (i < ls.length) {
      let j = i;
      const sha = ls[i]?.sha ?? "";
      while (j < ls.length && ls[j]?.sha === sha) j++;
      out.push({ kind: "group", sha, count: j - i, line: ls[i] });
      for (let k = i; k < j; k++) out.push({ kind: "line", sha, line: ls[k] });
      i = j;
    }
    return out;
  });

  /** M12: per-sha freshness (1 = newest commit in this result). */
  const heat = $derived(ageRatios(lines ?? []));

  $effect(() => {
    const repo = repoId;
    const file = path;
    const rev = effectiveFrom; // tracked: reload when any of these change
    // Extended query options are tracked too: flipping a toggle (or editing
    // the oldest bound) re-runs the blame. Null = every option at default,
    // the arg stays off the wire.
    const query = buildBlameQuery({
      from: rev ?? null,
      oldest,
      ignoreWhitespace: blameQueryPrefs.ignoreWhitespace,
      firstParent: blameQueryPrefs.firstParent,
      ignoreRevs: blameQueryPrefs.ignoreRevs,
    });
    const token = ++reqToken;
    lines = null;
    error = null;
    loading = true;
    repoBlame(repo, file, rev, query)
      .then((result) => {
        if (token !== reqToken) return;
        lines = result;
        loading = false;
      })
      .catch((err: unknown) => {
        if (token !== reqToken) return;
        loading = false;
        error = describeError(err);
        toast(`Blame failed: ${error}`, { kind: "error" });
      });
  });

  // -- virtualizer -----------------------------------------------------------
  //
  // The shared VirtualList owns the viewport tracking + windowing now; the
  // view only renders rows through its snippet (group headers and lines
  // keep their original markup, roles and handlers).

  function shaColor(sha: string): string {
    return `hsl(${hashHue(sha)} 60% 55%)`;
  }

  /** M9: selecting the authoring commit in history (typed event bus). */
  function shaClick(sha: string): void {
    emitUiEvent("history-select-commit", { sha });
  }

  // -- M13: explain-blame (per-line context menu) -------------------------------

  /** sha → one-line summary (immutable blame commits; cached like parents). */
  const summaryCache = new Map<string, string | null>();

  async function summaryOf(sha: string): Promise<string | null> {
    if (summaryCache.has(sha)) return summaryCache.get(sha) ?? null;
    try {
      const summary = await new Promise<string | null>((resolve, reject) => {
        let settled = false;
        void streamLog(
          repoId,
          { ...PARENT_LOG_FILTER, refs: [sha], limit: 1 },
          (page) => {
            if (settled) return;
            settled = true;
            resolve(page.commits.find((c) => c.sha === sha)?.summary ?? null);
          },
          "blame-summary",
        )
          .then(() => {
            if (!settled) {
              settled = true;
              reject(new Error("log stream ended without delivering a page"));
            }
          })
          .catch(reject);
      });
      summaryCache.set(sha, summary);
      return summary;
    } catch {
      return null;
    }
  }

  /** Decode + slice ±15 lines around `lineNo` (best-effort; binary → null). */
  async function fileSliceAround(lineNo: number): Promise<string | null> {
    try {
      const bytes = await readFile(repoId, path);
      const text = new TextDecoder("utf-8", { fatal: false }).decode(bytes);
      if (text.includes("\u0000")) return null; // binary — no useful slice
      const all = text.split("\n");
      const start = Math.max(0, lineNo - 1 - 15);
      const end = Math.min(all.length, lineNo + 15);
      return all
        .slice(start, end)
        .map((l, i) => `${start + i + 1}${start + i + 1 === lineNo ? " →" : "  "}| ${l}`)
        .join("\n")
        .slice(0, 4_000);
    } catch {
      return null;
    }
  }

  /** Line row context menu (right-click): AI explain + the click offer. */
  function lineMenu(event: MouseEvent, row: BlameRow): void {
    if (row.kind !== "line" || row.line === undefined) return;
    const entries: MenuEntry[] = [
      { id: "blame-parent", label: "Blame from this commit's parent", run: () => void lineClick(row.sha) },
    ];
    if (ai.isEnabled() && ai.isFeatureEnabled("explain-blame")) {
      entries.push({
        id: "ai-explain-line",
        label: "Explain with AI…",
        run: () => void explainLine(row.sha, row.line!),
      });
    }
    showMenuAt(event, entries);
  }

  /** Headless explain-blame for one line; result → shared dialog. */
  async function explainLine(sha: string, line: BlameLine): Promise<void> {
    try {
      const [summary, slice] = await Promise.all([
        summaryOf(sha),
        fileSliceAround(line.line_no),
      ]);
      const outcome = await ai.run("explain-blame", {
        repoId,
        path,
        line: line.line_no,
        lineText: line.text,
        commitSummary: summary ?? undefined,
        fileSlice: slice ?? undefined,
      });
      emitUiEvent("ai-show-result", {
        title: `${path}:${line.line_no}`,
        text: outcome.text ?? outcome.result.text,
        meta: aiResultMeta(outcome.result),
      });
    } catch (err) {
      toast(`AI explain failed: ${describeError(err)}`, { kind: "error" });
    }
  }
</script>

<div
  class="blame flex h-full min-h-0 flex-col bg-background"
  aria-label={"Blame for " + path}
>
  <header class="bhead flex items-baseline gap-2 border-b border-border bg-muted/50 px-2.5 py-1 text-xs">
    <Hint label={path}>
      {#snippet child({ props })}
        <span
          {...props}
          class="bpath overflow-hidden text-ellipsis whitespace-nowrap font-mono text-foreground"
        >{path}</span>
      {/snippet}
    </Hint>
    {#if effectiveFrom}
      <span class="bfrom shrink-0 font-mono text-muted-foreground"
        >@ {effectiveFrom.slice(0, 8)}</span
      >
    {/if}
    {#if blameFrom.length > 0}
      <Hint
        label={blameFrom.length > 1
          ? `Back to ${blameFrom[blameFrom.length - 2].slice(0, 8)}`
          : "Back to the original revision"}
      >
        {#snippet child({ props })}
          <Button
            {...props}
            class="h-auto shrink-0 whitespace-nowrap rounded-full px-2 py-0 text-ui-micro font-normal text-muted-foreground"
            variant="outline"
            type="button"
            onclick={reblameBack}
          >
            ← Back
          </Button>
        {/snippet}
      </Hint>
      {#if blameFrom.length > 1}
        <span class="bdepth shrink-0 text-ui-micro text-muted-foreground"
          >{blameFrom.length} steps</span
        >
      {/if}
    {/if}
    <!-- Extended blame query: session-level toggles (shared by every
         mounted BlameView via blameQueryPrefs) + the oldest bound. The
         ignore-revs toggle is only enabled while .git-blame-ignore-revs
         exists at the workdir root (probed on view open below). -->
    <span class="bquery ml-auto flex shrink-0 items-center gap-2">
      <Hint label="Ignore whitespace-only changes (-w)">
        {#snippet child({ props })}
          <label
            {...props}
            class="flex cursor-pointer items-center gap-1 whitespace-nowrap text-ui-micro text-muted-foreground"
          >
            <input type="checkbox" class="m-0 accent-primary" bind:checked={blameQueryPrefs.ignoreWhitespace} />
            <span>-w</span>
          </label>
        {/snippet}
      </Hint>
      <Hint label="Follow only the first-parent chain (--first-parent)">
        {#snippet child({ props })}
          <label
            {...props}
            class="flex cursor-pointer items-center gap-1 whitespace-nowrap text-ui-micro text-muted-foreground"
          >
            <input type="checkbox" class="m-0 accent-primary" bind:checked={blameQueryPrefs.firstParent} />
            <span>first-parent</span>
          </label>
        {/snippet}
      </Hint>
      <Hint label={hasIgnoreRevsFile
        ? "Honor .git-blame-ignore-revs (re-attribute lines from listed commits)"
        : ".git-blame-ignore-revs does not exist in this repository"}>
        {#snippet child({ props })}
          <label
            {...props}
            class="flex items-center gap-1 whitespace-nowrap text-ui-micro text-muted-foreground {hasIgnoreRevsFile
              ? "cursor-pointer"
              : "cursor-not-allowed opacity-50"}"
          >
            <input
              type="checkbox"
              class="m-0 accent-primary"
              bind:checked={blameQueryPrefs.ignoreRevs}
              disabled={!hasIgnoreRevsFile}
            />
            <span>ignore-revs</span>
          </label>
        {/snippet}
      </Hint>
      <Input
        class="h-auto w-28 shrink-0 rounded bg-background px-1.5 py-0 font-mono text-ui-micro md:text-ui-micro"
        type="text"
        placeholder="oldest bound…"
        aria-label="Oldest commit bound (sha, short sha, or branch)"
        value={oldest}
        onchange={(e) => (oldest = e.currentTarget.value)}
        onkeydown={(e) => {
          // Escape reverts the draft (the change event only fires on Enter
          // / blur, so typing never triggers a reload storm).
          if (e.key === "Escape") {
            e.currentTarget.value = oldest;
            e.currentTarget.blur();
          }
        }}
      />
    </span>
    {#if loading}
      <span class="bstate ml-auto text-muted-foreground" role="status"
        >Loading blame…</span
      >
    {:else if error}
      <span class="bstate berror ml-auto text-destructive" role="alert"
        >{error}</span
      >
    {:else if rows.length === 0}
      <span class="bstate ml-auto text-muted-foreground">No blame data</span>
    {:else}
      <!-- Age heat key: the same ageBackground swatches the line rows
           render, newest → oldest. Decorative (aria-hidden) — the row
           tooltips carry the actual author/date data. -->
      <span
        class="blegend ml-auto inline-flex shrink-0 items-center gap-1 text-ui-micro text-muted-foreground"
        aria-hidden="true"
      >
        newest
        <span
          class="bsw inline-block size-2.5 rounded-[3px] border border-border"
          style:background={ageBackground(1)}
        ></span>
        <span
          class="bsw inline-block size-2.5 rounded-[3px] border border-border"
          style:background={ageBackground(0.66)}
        ></span>
        <span
          class="bsw inline-block size-2.5 rounded-[3px] border border-border"
          style:background={ageBackground(0.33)}
        ></span>
        <span
          class="bsw inline-block size-2.5 rounded-[3px] border border-border"
          style:background={ageBackground(0)}
        ></span>
        oldest
      </span>
    {/if}
  </header>

  {#if reblame}
    <div
      class="breblame flex shrink-0 items-center gap-2 border-b border-border bg-muted/50 px-3 py-1 text-xs"
      role="status"
    >
      <span
        class="breblame-text min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap text-muted-foreground"
      >
        Blame from <strong>{reblame.sha.slice(0, 8)}</strong>'s parent
        ({reblame.parent.slice(0, 8)})
      </span>
      <Button
        class="h-auto shrink-0 whitespace-nowrap rounded-full px-2.5 py-0.5 text-ui-micro"
        type="button"
        onclick={doReblame}
      >
        Blame from {reblame.parent.slice(0, 8)}
      </Button>
      <Button
        class="h-auto shrink-0 whitespace-nowrap rounded-full px-1.5 py-0 font-normal text-muted-foreground [&_svg:not([class*='size-'])]:size-3"
        variant="outline"
        type="button"
        aria-label="Dismiss re-blame"
        onclick={() => (reblame = null)}
      >
        <Icon icon={iconClose} size={12} />
      </Button>
    </div>
  {/if}

  {#if loading}
    <p class="empty m-auto text-ui-base text-muted-foreground" role="status">
      Loading blame for {path}…</p
    >
  {:else if error}
    <p class="empty m-auto text-ui-base text-muted-foreground" role="alert">
      Blame failed: {error}</p
    >
  {:else if rows.length === 0}
    <EmptyState title={`No blame lines for ${path}.`} />
  {:else}
    <VirtualList
      items={rows}
      rowHeight={ROW_HEIGHT}
      overscan={OVERSCAN}
      scrollerClass="bscroll min-h-0 flex-1 overflow-auto"
      ariaRole="list"
      ariaLabel={"Blame lines for " + path}
      {row}
    />
  {/if}
</div>

{#snippet row(v: BlameRow, idx: number)}
  {#if v.kind === "group"}
    <!-- Positioned by the VirtualList wrapper; the row fills its box. -->
    <div
      class="bgroup flex h-full items-center gap-2 bg-muted/70 py-0 pl-2 pr-3 text-xs text-muted-foreground whitespace-pre"
    >
      <Hint label="Show this commit in history">
        {#snippet child({ props })}
          <button
            {...props}
            class="bsha shrink-0 cursor-pointer border-0 bg-transparent px-1 font-mono text-xs hover:underline focus-visible:rounded-xs focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary"
            style:color={shaColor(v.sha)}
            onclick={() => shaClick(v.sha)}
          >
            {v.sha.slice(0, 8)}
          </button>
        {/snippet}
      </Hint>
      <span class="bauthor max-w-48 shrink-0 overflow-hidden text-ellipsis text-foreground"
        >{v.line?.signature.name ?? ""}</span
      >
      <span class="bdate shrink-0 text-muted-foreground">
        {v.line ? formatRelativeTime(v.line.signature.time) : ""}
      </span>
      {#if v.line?.ignored}
        <!-- The group's lines come from a commit listed in
             .git-blame-ignore-revs that could not be re-attributed. -->
        <Hint label="Ignored commit — listed in .git-blame-ignore-revs">
          {#snippet child({ props })}
            <span
              {...props}
              class="ignored-chip shrink-0 rounded-full border border-border bg-muted px-1 text-ui-micro italic leading-[1.4] text-muted-foreground"
            >ignored</span
            >
          {/snippet}
        </Hint>
      {/if}
      <span class="bcount ml-auto shrink-0 text-muted-foreground"
        >{v.count} {v.count === 1 ? "line" : "lines"}</span
      >
    </div>
  {:else}
    <Hint
      label={v.line
        ? `${v.line.signature.name} · ${formatDateTime(v.line.signature.time)}${v.line.ignored ? " — ignored commit (listed in .git-blame-ignore-revs)" : ""} — click to blame from this commit's parent`
        : ""}
    >
      {#snippet child({ props })}
        <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
        <!-- svelte-ignore a11y_click_events_have_key_events -->
        <div
          {...props}
          tabindex="-1"
          class="bline group/bline flex h-full cursor-pointer items-center gap-2 py-0 pl-2 pr-3 text-xs whitespace-pre {v.line
            ?.ignored
            ? "text-muted-foreground"
            : "text-foreground"}"
          role="listitem"
          aria-posinset={idx + 1}
          style:background={ageBackground(heat.get(v.sha) ?? 0)}
          onclick={() => lineClick(v.sha)}
          oncontextmenu={(e) => lineMenu(e, v)}
        >
          <span
            class="bno w-12 shrink-0 select-none text-right font-mono text-muted-foreground"
            >{v.line?.line_no}</span
          >
          <span
            class="btext font-mono [tab-size:4] group-hover/bline:underline group-hover/bline:decoration-dotted group-hover/bline:underline-offset-3 {v.line
              ?.ignored
              ? "italic"
              : ""}"
            >{v.line?.text ?? ""}</span
          >
        </div>
      {/snippet}
    </Hint>
  {/if}
{/snippet}
