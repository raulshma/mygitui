<script lang="ts">
  /**
   * DetectActionsDialog — review surface for AI-detected repo actions.
   *
   * The AI run only PROPOSES `{ name, command, kind, watch, why }` rows;
   * nothing persists until the user reviews them here and saves. Rows
   * whose command already exists as a saved custom action or a statically
   * detected script start UNCHECKED with a badge (the gatherer's
   * `classifyDetectedActions`); every field stays editable, and scope is
   * chosen per row (this repo / global). Saving re-plans through
   * `planDetectedSaves` (trim, validate, dedupe against saved commands
   * and within the batch — an edit that now collides is skipped, not
   * duplicated) and lands via `actionsStore.addDefs` (one persist).
   */
  import type { DetectedAction } from "$lib/ai/features";
  import {
    classifyDetectedActions,
    planDetectedSaves,
    type DetectedSaveRow,
  } from "./detectActionsGather";
  import { actionsStore } from "$lib/stores/actions.svelte";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { toast } from "$lib/toast";

  let {
    open = $bindable(false),
    actions,
    repoRoot,
    savedCommands,
    detectedCommands,
    onSaved = undefined,
  }: {
    /** Review dialog visibility (the panel binds it). */
    open?: boolean;
    /** The AI run's validated proposals (seed; re-seeded when it changes). */
    actions: DetectedAction[];
    /** Repo root path bound to `scope: "repo"` saves. */
    repoRoot: string;
    /** Commands of already-saved custom actions (duplicate pre-check + save dedupe). */
    savedCommands: string[];
    /** Commands of statically detected scripts (duplicate pre-check). */
    detectedCommands: string[];
    /** Fired with the number of actions actually saved. */
    onSaved?: (savedCount: number) => void;
  } = $props();

  const titleId = "detect-actions-title";

  interface ReviewRow extends DetectedSaveRow {
    kind: DetectedAction["kind"];
    watch: boolean;
    why: string;
    duplicate: "saved" | "detected" | null;
  }

  function seedRows(source: DetectedAction[]): ReviewRow[] {
    return classifyDetectedActions(source, savedCommands, detectedCommands).map(
      ({ action, duplicate }) => ({
        name: action.name,
        command: action.command,
        kind: action.kind,
        watch: action.watch,
        why: action.why,
        scope: "repo" as const,
        selected: duplicate === null,
        duplicate,
      }),
    );
  }

  // svelte-ignore state_referenced_locally -- initial seed; the effect below re-seeds on change
  let rows = $state<ReviewRow[]>(seedRows(actions));
  // svelte-ignore state_referenced_locally -- initial seed identity (see above)
  let seededFor: DetectedAction[] = actions;
  // Re-seed when the parent hands us a fresh proposal list (a second AI
  // run while this dialog instance is still mounted in the panel).
  $effect(() => {
    if (actions !== seededFor) {
      seededFor = actions;
      rows = seedRows(actions);
    }
  });

  const selectedCount = $derived(rows.filter((row) => row.selected).length);

  function save(): void {
    const plan = planDetectedSaves(rows, savedCommands);
    const defs = actionsStore.addDefs(
      plan.accepted.map((row) => ({
        name: row.name,
        command: row.command,
        scope: row.scope,
        ...(row.scope === "repo" ? { repoRoot } : {}),
        ...(row.kind !== undefined ? { kind: row.kind } : {}),
        ...(row.watch === true ? { watch: true } : {}),
      })),
    );
    const skipped: string[] = [];
    if (plan.skippedDuplicate > 0) {
      skipped.push(`${plan.skippedDuplicate} duplicate${plan.skippedDuplicate === 1 ? "" : "s"}`);
    }
    if (plan.skippedInvalid > 0) {
      skipped.push(`${plan.skippedInvalid} invalid`);
    }
    if (defs.length > 0) {
      toast(
        `Saved ${defs.length} custom action${defs.length === 1 ? "" : "s"}${skipped.length > 0 ? ` (skipped ${skipped.join(", ")})` : ""}`,
        { kind: "success" },
      );
      onSaved?.(defs.length);
      open = false;
    } else {
      toast(
        `No actions saved — selected actions were duplicates or invalid (${skipped.join(", ") || "none selected"}).`,
        { kind: "error" },
      );
    }
  }
</script>

<DialogShell
  bind:open
  labelledBy={titleId}
  width="44rem"
  onCancel={() => {
    open = false;
  }}
  onsubmit={save}
>
  <h2 class="sdlg-title" id={titleId}>AI-detected actions</h2>
  <p class="sdlg-message">
    Review the actions the AI found in this repository's project files. Edit anything, untick
    what you don't want, and choose each action's scope — nothing is saved until you confirm.
  </p>

  {#if rows.length === 0}
    <p class="text-ui-meta text-muted-foreground">The AI found no additional actions.</p>
  {:else}
    <div class="flex max-h-[52vh] flex-col gap-2 overflow-y-auto pr-0.5">
      {#each rows as row, i (i)}
        <div
          class="flex flex-col gap-1.5 rounded-lg border border-border bg-card px-2.5 py-2"
          class:opacity-60={row.duplicate !== null && !row.selected}
        >
          <div class="flex items-center gap-2">
            <Checkbox
              bind:checked={row.selected}
              aria-label={`Save action ${row.name || i + 1}`}
            />
            <Input
              class="min-w-0 flex-[1_1_9rem]"
              type="text"
              aria-label="Action name"
              bind:value={row.name}
            />
            <!-- kind/watch are proposal metadata (custom actions store
                 name+command only): shown as badges, not editors. -->
            <Badge
              variant="outline"
              class="h-auto flex-none rounded-full border-transparent bg-secondary px-2 py-px text-ui-micro font-semibold text-secondary-foreground"
            >
              {row.watch ? "watch" : row.kind}
            </Badge>
            <select
              class="flex-none rounded border border-border bg-background px-1.5 py-1 text-ui-meta focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-primary"
              aria-label="Action scope"
              bind:value={row.scope}
            >
              <option value="repo">this repo</option>
              <option value="global">global</option>
            </select>
            {#if row.duplicate === "saved"}
              <Badge
                variant="outline"
                class="h-auto flex-none rounded-full border-transparent bg-muted px-2 py-px text-ui-micro font-semibold text-muted-foreground"
              >
                Already saved
              </Badge>
            {:else if row.duplicate === "detected"}
              <Badge
                variant="outline"
                class="h-auto flex-none rounded-full border-transparent bg-muted px-2 py-px text-ui-micro font-semibold text-muted-foreground"
              >
                Already detected
              </Badge>
            {/if}
          </div>
          <Input
            class="w-full min-w-0 font-mono text-ui-meta"
            type="text"
            spellcheck="false"
            aria-label="Action command"
            bind:value={row.command}
          />
          {#if row.why}
            <p class="m-0 truncate text-ui-micro text-muted-foreground" title={row.why}>
              {row.why}
            </p>
          {/if}
        </div>
      {/each}
    </div>
  {/if}

  {#snippet actions()}
    <button class="sdlg-secondary" type="button" onclick={() => (open = false)}>Cancel</button>
    <button
      class="sdlg-primary"
      type="submit"
      disabled={rows.length === 0 || selectedCount === 0}
    >
      Save {selectedCount === 0 ? "" : `${selectedCount} `}custom action{selectedCount === 1
        ? ""
        : "s"}
    </button>
  {/snippet}
</DialogShell>
