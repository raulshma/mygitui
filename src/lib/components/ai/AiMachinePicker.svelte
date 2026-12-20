<script lang="ts">
  /**
   * AiMachinePicker — WHICH machine's opencode runs the assistant for one
   * repository (AI-machine routing, `aiTargets.svelte.ts`).
   *
   * A chip naming the machine ("on Workstation") that opens an anchored
   * menu: Automatic (follows the repository's own machine), one entry per
   * known machine with its live status (opencode version, or why it cannot
   * run AI right now — unreachable, older mygitui, opencode missing, a
   * grant short of unrestricted Full access, no checkout of this
   * repository), and a link to the "Where AI runs" settings. The choice
   * is this repository's; the default lives in AI settings.
   *
   * Hidden while this device is the only known machine: nothing to pick.
   * With `compact` the chip is a bare icon + label for dense strips.
   */
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { showMenuAtElement } from "$lib/components/menu/contextMenuStore.svelte";
  import type { MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import { untrack } from "svelte";
  import {
    aiTargets,
    describeAiProblem,
    type AiMachine,
    type AiMachineKey,
  } from "$lib/ai/aiTargets.svelte";

  let {
    /** The AI session key (the tab id) whose repository the choice is for. */
    repoId,
    /** Persistence fallback when the tab carries no repository key. */
    root,
    compact = false,
  }: { repoId: string; root: string; compact?: boolean } = $props();

  const iconMachine = $derived(appIcon("devices")!);

  // Machine facts go stale (a Host goes offline, opencode is installed
  // there): probe once on screen — untracked, the refresh writes the very
  // state this component reads — and again whenever the menu opens.
  $effect(() => {
    untrack(() => void aiTargets.refresh());
  });

  const target = $derived(aiTargets.resolve(repoId));
  const machines = $derived(aiTargets.list());
  const tab = $derived(aiTargets.tabFor(repoId));
  const pinned = $derived(aiTargets.targetFor(tab?.repositoryKey || tab?.root));

  /** Nothing to pick: this device alone, and it is the one in use. */
  const hidden = $derived(machines.length <= 1 && target.machine === "local");

  const hint = $derived.by(() => {
    const name = tab?.repositoryDisplayName || tab?.name || "this repository";
    const parts = [`AI for ${name} runs on ${target.label}`];
    parts.push(
      pinned !== null
        ? "chosen for this repository"
        : target.automatic
          ? "it follows the repository's own machine"
          : "the default from AI settings",
    );
    if (target.problem !== null) parts.push(describeAiProblem(target.problem, target.label));
    return parts.join(" — ");
  });

  function pick(machine: AiMachineKey | null): void {
    aiTargets.setForRepo(tab?.repositoryKey || tab?.root, root, machine);
  }

  /**
   * One machine's status line under its name (`null` = ready). A missing
   * checkout is said for the machine in use too: its agentic sessions are
   * refused for want of a directory to work in.
   */
  function statusOf(machine: AiMachine): string | null {
    const parts: string[] = [];
    if (machine.version) parts.push(`opencode ${machine.version}`);
    if (machine.problem !== null && machine.problem !== "unknown") {
      parts.push(describeAiProblem(machine.problem, "it").replace(/^it /, ""));
    } else if (machine.problem === "unknown") {
      parts.push("checking…");
    }
    if (machine.problem === null && !target.alternatives.includes(machine.key)) {
      parts.push(
        machine.key === target.machine
          ? "no checkout of this repository — tools are refused here"
          : "no checkout of this repository",
      );
    }
    return parts.length > 0 ? parts.join(" · ") : null;
  }

  function openMenu(event: MouseEvent): void {
    void aiTargets.refresh();
    // While "Automatic" is in effect the effective machine is named there,
    // so the machine rows carry a check mark only for an explicit choice.
    const chosen = (machine: AiMachine): boolean =>
      pinned === machine.key ||
      (pinned === null && !aiTargets.isAuto && aiTargets.defaultTarget === machine.key);
    const entries: MenuEntry[] = [
      {
        id: "machine-auto",
        label: `${pinned === null && aiTargets.isAuto ? "✓ " : ""}${
          aiTargets.isAuto
            ? `Automatic — the repository's own machine (${target.label})`
            : `Default — ${aiTargets.labelFor(aiTargets.defaultTarget as AiMachineKey)}`
        }`,
        run: () => pick(null),
      },
      ...machines.map((machine) => {
        const status = statusOf(machine);
        return {
          id: `machine-${machine.key}`,
          label: `${chosen(machine) ? "✓ " : ""}${machine.label}${status ? `  ·  ${status}` : ""}`,
          disabled: machine.problem !== null && machine.problem !== "unknown",
          run: () => pick(machine.key),
        };
      }),
      { separator: true as const },
      {
        id: "machine-settings",
        label: "Where AI runs…",
        run: () => emitUiEvent("open-ai-settings"),
      },
    ];
    showMenuAtElement(event.currentTarget as HTMLElement, entries, { align: "end" });
  }
</script>

{#if !hidden}
  <Hint label={hint}>
    {#snippet child({ props })}
      <button
        {...props}
        class="{compact
          ? 'h-auto gap-1 rounded-sm px-1.5 py-px text-ui-meta'
          : 'h-6 max-w-[13rem] gap-1 rounded-full border border-border px-2 text-ui-meta'} inline-flex min-w-0 cursor-pointer items-center whitespace-nowrap font-normal text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
        type="button"
        aria-label="AI runs on {target.label}"
        aria-haspopup="menu"
        onclick={openMenu}
      >
        <span class="flex-none {target.problem !== null ? 'text-[var(--app-modified)]' : ''}" aria-hidden="true">
          <Icon icon={iconMachine} size={12} />
        </span>
        <span class="min-w-0 truncate">on {target.label}</span>
      </button>
    {/snippet}
  </Hint>
{/if}
