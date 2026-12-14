<script module lang="ts">
/** Cached-promise lazy import (the RepoView pattern): the panel chunk —
 * markdown rendering included — loads on first open, never at launch. */
function lazyImport<T>(load: () => Promise<T>): () => Promise<T> {
	let cached: Promise<T> | null = null;
	return () => (cached ??= load());
}
const assistantPanelImport = lazyImport(() => import("./AssistantPanel.svelte"));
</script>

<script lang="ts">
	/**
	 * One repo's floating-assistant panel instance (ADR 0012). The host
	 * keeps instances mounted-but-inert per repo root after first open,
	 * so drafts/scroll/streams survive collapse and repo switches.
	 * Explicit opens arrive as `requestNonce` bumps: the instance resets
	 * its tab to `requestTab` (deterministic per-entry destinations —
	 * FAB/shortcut/pill → Chat, status bar → Activity).
	 */
	import type { AssistantRepoContext } from "./floatingAssistantStore.svelte";

	let {
		ctx,
		diffPath = null,
		highlightJobId = null,
		requestTab = "chat",
		requestNonce = 0,
	}: {
		ctx: AssistantRepoContext;
		diffPath?: string | null;
		highlightJobId?: string | null;
		requestTab?: "chat" | "activity";
		requestNonce?: number;
	} = $props();

	let tab = $state<"chat" | "activity">("chat");
	let handledNonce = 0;
	$effect(() => {
		if (requestNonce === 0 || requestNonce === handledNonce) return;
		handledNonce = requestNonce;
		tab = requestTab;
	});
</script>

{#await assistantPanelImport()}
	<div class="grid flex-1 place-items-center text-ui-meta text-muted-foreground" aria-busy="true">
		Loading assistant…
	</div>
{:then AssistantPanelModule}
	<AssistantPanelModule.default
		repoId={ctx.repoId}
		root={ctx.root}
		repoName={ctx.name}
		bind:tab
		{diffPath}
		{highlightJobId}
	/>
{:catch}
	<div class="grid flex-1 place-items-center p-4 text-center text-ui-meta text-destructive" role="alert">
		The assistant could not be loaded.
	</div>
{/await}
