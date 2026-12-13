<script lang="ts">
  /**
   * Properties dialog for one Machine entry (ADR 0011): identity,
   * size (recursive for folders, computed on demand), dates, link
   * target, on-demand SHA-256, and OS-native permission editing —
   * POSIX rwx/special bits (+ recursive) where the Machine reports a
   * mode, read-only toggle everywhere. Windows ACL entry editing is
   * applied through the same dialog's read-only surface until the
   * daemon ACL ops land; failures are per-entry backend errors.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import {
    machineAclApply,
    machineAclList,
    machineAclRemove,
    machineChmod,
    machineHash,
    machineSetReadonly,
    machineStat,
    walkMachineFiles,
  } from "$lib/machines/client";
  import type { MachineAclEntry } from "$lib/ipc/types";
  import { machineDirname, type MachineEntry, type MachineRef } from "$lib/machines/types";
  import { machineFilesStore } from "$lib/stores/machineFiles.svelte";
  import { formatTransferBytes } from "$lib/stores/fileTransfer.svelte";
  import { toast } from "$lib/toast";

  const iconVerified = $derived(appIcon("verified")!);

  let {
    open = $bindable(false),
    ref,
    entry = null,
    onMutated = undefined,
  }: {
    open?: boolean;
    ref: MachineRef;
    entry: MachineEntry | null;
    onMutated?: () => void;
  } = $props();

  let hashValue = $state<string | null>(null);
  let hashBusy = $state(false);
  let sizeBusy = $state(false);
  let dirSize = $state<{ bytes: number; files: number } | null>(null);
  let modeBits = $state(0o644);
  let readonlyBit = $state(false);
  let recursive = $state(false);
  let applying = $state(false);
  let freshEntry = $state<MachineEntry | null>(null);
  let aclEntries = $state<MachineAclEntry[] | null>(null);
  let aclBusy = $state(false);
  let aclPrincipal = $state("");
  let aclRights = $state("F");
  let aclDeny = $state(false);

  const shown = $derived(freshEntry ?? entry);
  const readonlyMachine = $derived(machineFilesStore.isReadonly(ref));

  $effect(() => {
    if (open && entry) {
      hashValue = null;
      dirSize = null;
      freshEntry = null;
      modeBits = entry.mode ?? 0o644;
      readonlyBit = entry.readonly;
      recursive = false;
      aclEntries = null;
      aclPrincipal = "";
      aclRights = "F";
      aclDeny = false;
    }
  });

  function formatDate(ms: number | null): string {
    if (ms === null) return "—";
    return new Date(ms).toLocaleString();
  }

  function bit(shift: number): boolean {
    return (modeBits & shift) !== 0;
  }

  function setBit(shift: number, on: boolean): void {
    modeBits = on ? modeBits | shift : modeBits & ~shift;
  }

  async function computeHash(): Promise<void> {
    if (!shown || shown.kind === "dir") return;
    hashBusy = true;
    try {
      hashValue = await machineHash(ref, shown.path);
    } catch (err) {
      toast(String(err), { kind: "error" });
    } finally {
      hashBusy = false;
    }
  }

  async function computeSize(): Promise<void> {
    if (!shown || shown.kind !== "dir") return;
    sizeBusy = true;
    try {
      const files = await walkMachineFiles(ref, shown.path);
      let bytes = 0;
      for (const f of files) {
        try {
          const st = await machineStat(ref, f);
          bytes += st.size ?? 0;
        } catch {
          // Vanished mid-walk: count what remains.
        }
      }
      dirSize = { bytes, files: files.length };
    } catch (err) {
      toast(String(err), { kind: "error" });
    } finally {
      sizeBusy = false;
    }
  }

  async function applyPermissions(): Promise<void> {
    if (!shown || readonlyMachine) return;
    applying = true;
    try {
      const changed = await machineFilesStore.queueBackgroundWork(
        ref,
        machineDirname(shown.path),
        "Updating permissions",
        async () =>
          shown.mode !== null
            ? machineChmod(ref, shown.path, modeBits, recursive && shown.kind === "dir")
            : machineSetReadonly(ref, shown.path, readonlyBit, recursive && shown.kind === "dir"),
      );
      if (shown.mode !== null) {
        toast(`Permissions applied to ${changed} entr${changed === 1 ? "y" : "ies"}`);
      } else {
        toast(`Read-only ${readonlyBit ? "set on" : "cleared from"} ${changed} entr${changed === 1 ? "y" : "ies"}`);
      }
      freshEntry = await machineStat(ref, shown.path).catch(() => null);
      onMutated?.();
    } catch (err) {
      toast(String(err), { kind: "error" });
    } finally {
      applying = false;
    }
  }

  async function loadAcl(): Promise<void> {
    if (!shown) return;
    aclBusy = true;
    try {
      aclEntries = await machineAclList(ref, shown.path);
    } catch (err) {
      toast(String(err), { kind: "error" });
      aclEntries = [];
    } finally {
      aclBusy = false;
    }
  }

  async function applyAcl(): Promise<void> {
    if (!shown || !aclPrincipal.trim()) return;
    aclBusy = true;
    try {
      const changed = await machineFilesStore.queueBackgroundWork(
        ref,
        machineDirname(shown.path),
        "Updating ACL",
        () =>
          machineAclApply(
            ref,
            shown.path,
            aclPrincipal.trim(),
            aclRights,
            aclDeny,
            recursive && shown.kind === "dir",
          ),
      );
      toast(`${aclDeny ? "Denied" : "Granted"} ${aclRights} to ${aclPrincipal.trim()} on ${changed} entr${changed === 1 ? "y" : "ies"}`);
      await loadAcl();
      onMutated?.();
    } catch (err) {
      toast(String(err), { kind: "error" });
    } finally {
      aclBusy = false;
    }
  }

  async function removeAcl(entry: MachineAclEntry): Promise<void> {
    if (!shown) return;
    aclBusy = true;
    try {
      await machineFilesStore.queueBackgroundWork(
        ref,
        machineDirname(shown.path),
        "Removing ACL entry",
        () => machineAclRemove(ref, shown.path, entry.principal, entry.deny, recursive && shown.kind === "dir"),
      );
      await loadAcl();
      onMutated?.();
    } catch (err) {
      toast(String(err), { kind: "error" });
    } finally {
      aclBusy = false;
    }
  }

  const PERM_ROWS: Array<{ label: string; shifts: [number, number, number] }> = [
    { label: "Owner", shifts: [0o400, 0o200, 0o100] },
    { label: "Group", shifts: [0o040, 0o020, 0o010] },
    { label: "Other", shifts: [0o004, 0o002, 0o001] },
  ];
</script>

<DialogShell bind:open labelledBy="mf-props-title" width="30rem" onCancel={() => (open = false)}>
  {#snippet children()}
    <div class="sdlg-body">
      <h2 id="mf-props-title" class="sdlg-title">Properties</h2>
      {#if shown}
        <dl class="mt-3 grid grid-cols-[7rem_1fr] gap-x-3 gap-y-1.5 text-ui-sm">
          <dt class="text-muted-foreground">Name</dt>
          <dd class="min-w-0 truncate font-medium" title={shown.name}>{shown.name}</dd>
          <dt class="text-muted-foreground">Path</dt>
          <dd class="min-w-0 break-all font-mono text-ui-micro">{shown.path}</dd>
          <dt class="text-muted-foreground">Machine</dt>
          <dd>{machineFilesStore.machineLabel(ref)}</dd>
          <dt class="text-muted-foreground">Type</dt>
          <dd>{shown.kind === "dir" ? "Folder" : shown.kind === "symlink" ? "Symlink" : shown.kind === "file" ? "File" : "Other"}</dd>
          <dt class="text-muted-foreground">Size</dt>
          <dd class="inline-flex items-center gap-2">
            {#if shown.kind === "dir"}
              {#if dirSize}
                <span>{formatTransferBytes(dirSize.bytes)} · {dirSize.files} files</span>
              {:else}
                <Button type="button" variant="ghost" size="xs" disabled={sizeBusy} onclick={() => void computeSize()}>
                  {#if sizeBusy}<Spinner class="size-3" />{/if}
                  Calculate
                </Button>
              {/if}
            {:else if shown.size !== null}
              <span>{formatTransferBytes(shown.size)}</span>
            {:else}
              <span>—</span>
            {/if}
          </dd>
          <dt class="text-muted-foreground">Modified</dt>
          <dd>{formatDate(shown.modified_ms)}</dd>
          {#if shown.owner || shown.group}
            <dt class="text-muted-foreground">Owner</dt>
            <dd>{shown.owner ?? "—"}{shown.group ? ` · ${shown.group}` : ""}</dd>
          {/if}
          {#if shown.link_target}
            <dt class="text-muted-foreground">Link target</dt>
            <dd class="min-w-0 break-all font-mono text-ui-micro">{shown.link_target}</dd>
          {/if}
          <dt class="text-muted-foreground">SHA-256</dt>
          <dd class="min-w-0">
            {#if shown.kind === "dir"}
              <span class="text-muted-foreground">folders hash per file</span>
            {:else if hashValue}
              <span class="break-all font-mono text-ui-micro">{hashValue}</span>
            {:else}
              <Button type="button" variant="ghost" size="xs" disabled={hashBusy} onclick={() => void computeHash()}>
                <Icon icon={iconVerified} size={13} />
                {#if hashBusy}<Spinner class="size-3" />{/if}
                Compute
              </Button>
            {/if}
          </dd>
        </dl>

        <div class="mt-4 border-t border-border pt-3">
          <h3 class="text-ui-sm font-medium">Permissions</h3>
          {#if readonlyMachine}
            <p class="mt-1 text-ui-sm text-muted-foreground">
              Observer on this Host — permissions are read-only here.
            </p>
          {/if}
          {#if shown.mode !== null}
            <div class="mt-2 space-y-1 text-ui-sm">
              {#each PERM_ROWS as row (row.label)}
                <div class="flex items-center gap-3">
                  <span class="w-14 text-muted-foreground">{row.label}</span>
                  {#each row.shifts as shift, i (shift)}
                    <label class="inline-flex items-center gap-1">
                      <input
                        type="checkbox"
                        checked={bit(shift)}
                        disabled={readonlyMachine || applying}
                        onchange={(e) => setBit(shift, (e.target as HTMLInputElement).checked)}
                      />
                      <span>{["read", "write", "execute"][i]}</span>
                    </label>
                  {/each}
                </div>
              {/each}
              <div class="flex items-center gap-3">
                <span class="w-14 text-muted-foreground">Special</span>
                <label class="inline-flex items-center gap-1">
                  <input type="checkbox" checked={bit(0o4000)} disabled={readonlyMachine || applying} onchange={(e) => setBit(0o4000, (e.target as HTMLInputElement).checked)} />
                  <span>setuid</span>
                </label>
                <label class="inline-flex items-center gap-1">
                  <input type="checkbox" checked={bit(0o2000)} disabled={readonlyMachine || applying} onchange={(e) => setBit(0o2000, (e.target as HTMLInputElement).checked)} />
                  <span>setgid</span>
                </label>
                <label class="inline-flex items-center gap-1">
                  <input type="checkbox" checked={bit(0o1000)} disabled={readonlyMachine || applying} onchange={(e) => setBit(0o1000, (e.target as HTMLInputElement).checked)} />
                  <span>sticky</span>
                </label>
              </div>
              <p class="font-mono text-ui-micro text-muted-foreground">mode {modeBits.toString(8).padStart(4, "0")}</p>
            </div>
          {:else}
            <label class="mt-2 inline-flex items-center gap-2 text-ui-sm">
              <input
                type="checkbox"
                checked={readonlyBit}
                disabled={readonlyMachine || applying}
                onchange={(e) => (readonlyBit = (e.target as HTMLInputElement).checked)}
              />
              <span>Read-only</span>
            </label>
            <p class="mt-1 text-ui-micro text-muted-foreground">
              This Machine does not report POSIX modes — edit Windows ACL entries below (read-only attribute above).
            </p>
            <div class="mt-2">
              <div class="flex items-center gap-2">
                <span class="text-ui-sm font-medium">Windows ACLs</span>
                <Button type="button" variant="ghost" size="xs" disabled={aclBusy || readonlyMachine} onclick={() => void loadAcl()}>
                  {#if aclBusy}<Spinner class="size-3" />{/if}
                  Load
                </Button>
              </div>
              {#if aclEntries !== null}
                {#if aclEntries.length === 0}
                  <p class="mt-1 text-ui-micro text-muted-foreground">No entries loaded.</p>
                {:else}
                  <ul class="mt-1.5 max-h-40 list-none space-y-1 overflow-y-auto">
                    {#each aclEntries as acl (acl.principal + acl.deny + acl.rights)}
                      <li class="flex items-center gap-2 text-ui-sm">
                        <span class="min-w-0 flex-1 truncate" title={acl.principal}>{acl.principal}</span>
                        <span class="font-mono text-ui-micro text-muted-foreground">{acl.deny ? "DENY" : "Allow"} {acl.rights}{acl.inherited ? " · inherited" : ""}</span>
                        <Button type="button" variant="ghost" size="xs" disabled={aclBusy || readonlyMachine} onclick={() => void removeAcl(acl)}>
                          Remove
                        </Button>
                      </li>
                    {/each}
                  </ul>
                {/if}
                <div class="mt-2 flex flex-wrap items-center gap-2">
                  <input
                    class="h-7 min-w-36 flex-1 rounded border border-border bg-background px-2 text-ui-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
                    placeholder="Principal (user or group)"
                    bind:value={aclPrincipal}
                    aria-label="ACL principal"
                  />
                  <select class="h-7 rounded border border-border bg-background px-1 text-ui-sm" bind:value={aclRights} aria-label="ACL rights">
                    <option value="F">Full</option>
                    <option value="M">Modify</option>
                    <option value="RX">Read+execute</option>
                    <option value="R">Read</option>
                    <option value="W">Write</option>
                  </select>
                  <label class="inline-flex items-center gap-1 text-ui-sm">
                    <input type="checkbox" bind:checked={aclDeny} disabled={readonlyMachine} />
                    <span>Deny</span>
                  </label>
                  <Button type="button" size="xs" disabled={aclBusy || readonlyMachine || !aclPrincipal.trim()} onclick={() => void applyAcl()}>
                    {aclDeny ? "Deny" : "Grant"}
                  </Button>
                </div>
              {/if}
            </div>
          {/if}
          {#if shown.kind === "dir"}
            <label class="mt-2 inline-flex items-center gap-2 text-ui-sm">
              <input type="checkbox" bind:checked={recursive} disabled={readonlyMachine || applying} />
              <span>Apply recursively to contents</span>
            </label>
          {/if}
        </div>
      {:else}
        <p class="mt-3 text-ui-sm text-muted-foreground">Nothing selected.</p>
      {/if}
    </div>
  {/snippet}
  {#snippet actions()}
    {#if shown && !readonlyMachine}
      <Button
        type="button"
        size="sm"
        disabled={applying}
        onclick={() => void applyPermissions()}
      >
        {#if applying}<Spinner class="size-3" />{/if}
        Apply permissions
      </Button>
    {/if}
    <Button type="button" variant="ghost" size="sm" onclick={() => (open = false)}>Close</Button>
  {/snippet}
</DialogShell>
