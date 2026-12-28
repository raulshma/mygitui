<!--
  RecoveryDialog — the full recovery plan for a diagnosed Git failure.

  Mounted once in App next to the Toaster; reads the singleton
  `recoveryStore`. Lists every applicable step with its explanation, shows
  the failure's evidence (files, server reason, …), asks for the missing
  inputs of parameterized steps (branch name, Git identity) and requires an
  explicit confirmation for steps the backend marked destructive.
-->
<script lang="ts">
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Label } from "$lib/components/ui/label/index.js";
  import { recoveryStore } from "$lib/recovery/recoveryStore.svelte";
  import { actionDescription, actionLabel } from "$lib/recovery/labels";
  import type { RecoveryAction, RecoveryStep } from "$lib/ipc/types";

  let branchName = $state("");
  let identityName = $state("");
  let identityEmail = $state("");

  const prompt = $derived(recoveryStore.prompt);

  $effect(() => {
    if (prompt !== null) {
      branchName = "";
      identityName = "";
      identityEmail = "";
    }
  });

  function needsBranchInput(action: RecoveryAction): boolean {
    return (
      typeof action !== "string" &&
      "create_branch" in action &&
      action.create_branch.name === null
    );
  }

  function needsIdentityInput(action: RecoveryAction): boolean {
    return (
      typeof action !== "string" &&
      "set_identity" in action &&
      (action.set_identity.name === null || action.set_identity.email === null)
    );
  }

  function inputValid(step: RecoveryStep): boolean {
    const action = step.action;
    if (typeof action === "string") return true;
    if ("create_branch" in action) {
      return action.create_branch.name !== null || branchName.trim().length > 0;
    }
    if ("set_identity" in action) {
      const name = action.set_identity.name ?? identityName.trim();
      const email = action.set_identity.email ?? identityEmail.trim();
      return name.length > 0 && email.length > 0;
    }
    return true;
  }

  function resolvedAction(step: RecoveryStep): RecoveryAction {
    const action = step.action;
    if (typeof action === "string") return action;
    if ("create_branch" in action) {
      const name = action.create_branch.name ?? (branchName.trim() || null);
      return { create_branch: { name } };
    }
    if ("set_identity" in action) {
      return {
        set_identity: {
          name: action.set_identity.name ?? (identityName.trim() || null),
          email: action.set_identity.email ?? (identityEmail.trim() || null),
        },
      };
    }
    return action;
  }

  async function run(step: RecoveryStep): Promise<void> {
    const current = recoveryStore.prompt;
    if (current === null) return;
    await recoveryStore.execute(
      { action: resolvedAction(step), destructive: step.destructive },
      current,
    );
  }
</script>

{#if recoveryStore.prompt}
  <Dialog.Root
    open={true}
    onOpenChange={(open) => {
      if (!open) recoveryStore.close();
    }}
  >
    <Dialog.Overlay class="scrim bg-black/40" role="presentation" />
    <Dialog.Content
      class="dialog flex max-h-[min(36rem,calc(100vh-4rem))] w-[32rem] max-w-none flex-col text-sm text-popover-foreground sm:max-w-none"
      aria-modal="true"
      aria-labelledby="recovery-title"
      aria-describedby="recovery-message"
    >
      <Dialog.Title id="recovery-title" class="m-0 font-medium">
        Recovery options
      </Dialog.Title>
      <p
        class="m-0 mt-1 text-xs font-medium uppercase tracking-wide text-muted-foreground"
      >
        {recoveryStore.prompt.title}
      </p>
      <p
        id="recovery-message"
        class="m-0 mt-2 text-muted-foreground [overflow-wrap:anywhere]"
      >
        {recoveryStore.prompt.errorMessage}
      </p>

      {#if recoveryStore.prompt.plan.evidence.length > 0}
        <ul
          class="evidence m-0 mt-2 max-h-32 shrink-0 list-none overflow-auto rounded-md border border-border bg-muted/40 px-2.5 py-1.5 text-xs text-muted-foreground"
        >
          {#each recoveryStore.prompt.plan.evidence as line, i (i)}
            <li class="font-mono [overflow-wrap:anywhere]">{line}</li>
          {/each}
        </ul>
      {/if}

      <div class="actions mt-3 flex min-h-0 flex-1 flex-col gap-2 overflow-auto">
        {#each recoveryStore.prompt.plan.actions as step, index (index)}
          <div
            class="action-row rounded-md border border-border px-3 py-2.5"
            data-destructive={step.destructive}
          >
            <div class="flex items-start justify-between gap-3">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-1.5 font-medium">
                  <span>{actionLabel(step.action)}</span>
                  {#if step.destructive}
                    <span
                      class="destructive-badge rounded-full bg-destructive/15 px-1.5 py-0.5 text-ui-micro font-semibold uppercase tracking-wide text-destructive"
                      >Can discard work</span
                    >
                  {/if}
                </div>
                <p class="m-0 mt-0.5 text-xs text-muted-foreground">
                  {actionDescription(step.action)}
                </p>
              </div>
              {#if recoveryStore.confirmIndex !== index}
                <Button
                  class="flex-none"
                  size="sm"
                  variant={step.destructive ? "outline" : "default"}
                  type="button"
                  disabled={recoveryStore.running || !inputValid(step)}
                  onclick={() => {
                    if (step.destructive) recoveryStore.requestConfirm(index);
                    else void run(step);
                  }}
                >
                  {step.destructive ? "Review" : "Run"}
                </Button>
              {/if}
            </div>

            {#if needsBranchInput(step.action)}
              <div class="mt-2 flex flex-col gap-1">
                <Label for="recovery-branch-name" class="text-xs">Branch name</Label>
                <Input
                  id="recovery-branch-name"
                  bind:value={branchName}
                  placeholder="feature/my-branch"
                  onkeydown={(e) => {
                    if (e.key === "Enter" && inputValid(step)) void run(step);
                  }}
                />
              </div>
            {/if}

            {#if needsIdentityInput(step.action)}
              <div class="mt-2 flex flex-col gap-2">
                <div class="flex flex-col gap-1">
                  <Label for="recovery-identity-name" class="text-xs">Name</Label>
                  <Input
                    id="recovery-identity-name"
                    bind:value={identityName}
                    placeholder="Ada Lovelace"
                  />
                </div>
                <div class="flex flex-col gap-1">
                  <Label for="recovery-identity-email" class="text-xs">Email</Label>
                  <Input
                    id="recovery-identity-email"
                    type="email"
                    bind:value={identityEmail}
                    placeholder="ada@example.com"
                  />
                </div>
              </div>
            {/if}

            {#if recoveryStore.confirmIndex === index}
              <div
                class="confirm mt-2 flex flex-wrap items-center justify-end gap-2 rounded-md bg-destructive/10 px-2.5 py-2"
              >
                <span class="mr-auto text-xs text-destructive">
                  This can discard work. Continue?
                </span>
                <Button
                  size="sm"
                  variant="outline"
                  type="button"
                  disabled={recoveryStore.running}
                  onclick={() => recoveryStore.cancelConfirm()}
                >
                  Cancel
                </Button>
                <Button
                  size="sm"
                  variant="destructive"
                  type="button"
                  disabled={recoveryStore.running || !inputValid(step)}
                  onclick={() => void run(step)}
                >
                  {recoveryStore.running ? "Running…" : "Confirm"}
                </Button>
              </div>
            {/if}
          </div>
        {/each}
      </div>

      {#if recoveryStore.actionError}
        <p class="m-0 mt-2 text-xs text-destructive" role="alert">
          {recoveryStore.actionError}
        </p>
      {/if}

      <div class="mt-3 flex justify-end">
        <Button
          size="sm"
          variant="outline"
          type="button"
          onclick={() => recoveryStore.close()}
        >
          Close
        </Button>
      </div>
    </Dialog.Content>
  </Dialog.Root>
{/if}
