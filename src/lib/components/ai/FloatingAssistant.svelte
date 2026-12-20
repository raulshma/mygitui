<script lang="ts">
	/**
	 * FloatingAssistant (ADR 0012) — the app-level AI assistant host:
	 * a FAB bottom-right above the footer that expands into the floating
	 * panel, and collapses into a status pill while a chat run is in
	 * flight. One host for the workspace and the Overview; per-repo
	 * panel instances (FloatingAssistantInstance) stay mounted-but-hidden
	 * per root after first open.
	 *
	 * Collapse rules: outside pointerdown (unless the press belongs to a
	 * higher layer — dialogs/menus/portaled popovers/toasts), Escape
	 * (panel-scoped handler plus a guarded document backstop for when
	 * focus never entered the panel; higher layers and outside
	 * editables claim their own Escape first), the header ✕, or
	 * `assistant.toggle`. Outside clicks never move focus;
	 * Escape/shortcut closes refocus the FAB.
	 */
	import { tick, untrack } from "svelte";
	import Icon from "$lib/components/icons/Icon.svelte";
	import { appIcon } from "$lib/components/icons/library.svelte";
	import { ai } from "$lib/ai/ai.svelte";
	import { retainClock } from "$lib/stores/clock.svelte";
	import { tabStore } from "$lib/stores/tabs.svelte";
	import { onUiEvent } from "$lib/palette/events";
	import { overlayStack, OverlayLayer } from "$lib/state/overlays.svelte";
	import { aiResultSeconds } from "$lib/ai/usage";
	import { aiFeatureLabel } from "$lib/ai/registry";
	import FloatingAssistantInstance from "./FloatingAssistantInstance.svelte";
	import {
		floatingAssistant as floating,
		type AssistantRepoContext,
	} from "./floatingAssistantStore.svelte";
	import {
		approvalCountdown,
		pillMainSegments,
		pillSuffixSegments,
		selectAssistantPill,
		type AssistantPillSelection,
	} from "./assistantPill";

	let {
		showOverview = false,
		showMachineFiles = false,
	}: {
		showOverview?: boolean;
		showMachineFiles?: boolean;
	} = $props();

	const iconClose = $derived(appIcon("close")!);
	const reducedMotion =
		typeof window !== "undefined" &&
		(window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false);

	// --- context resolution -----------------------------------------------------

	function sameCtx(a: AssistantRepoContext | null, b: AssistantRepoContext | null): boolean {
		return a?.root === b?.root && a?.repoId === b?.repoId && a?.name === b?.name;
	}

	const activeCtx = $derived.by<AssistantRepoContext | null>(() => {
		const tab = tabStore.active;
		if (!tab || tab.id.length === 0 || tab.root.length === 0) return null;
		return { repoId: tab.id, root: tab.root, name: tab.name };
	});

	const contextCtx = $derived<AssistantRepoContext | null>(
		showMachineFiles
			? null
			: showOverview
				? (floating.overviewTarget ?? floating.lastWorkspace)
				: activeCtx,
	);

	const boundCtx = $derived<AssistantRepoContext | null>(floating.override ?? contextCtx);

	function resolveCtx(
		root: string,
		repoId: string,
		nameHint?: string | null,
	): AssistantRepoContext {
		const tab = tabStore.tabs.find((t) => t.root === root || t.id === repoId);
		if (tab) return { repoId: tab.id, root: tab.root, name: tab.name };
		const mounted = floating.mounted[root];
		if (mounted) return { ...mounted };
		if (floating.overviewTarget?.root === root) return { ...floating.overviewTarget };
		if (floating.lastWorkspace?.root === root) return { ...floating.lastWorkspace };
		return { repoId, root, name: nameHint ?? "Repository" };
	}

	function ctxForSelection(sel: AssistantPillSelection): AssistantRepoContext {
		return resolveCtx(sel.root, sel.repoId, sel.repoName);
	}

	// Publish the resolved context for targets that read the store directly.
	$effect(() => {
		const ctx = activeCtx;
		if (ctx) floating.setLastWorkspace(ctx);
	});
	$effect(() => {
		if (!sameCtx(floating.contextTarget, contextCtx)) {
			floating.contextTarget = contextCtx === null ? null : { ...contextCtx };
		}
	});

	// --- seen-ness + pill deadlines ----------------------------------------------

	let baselined = false;
	$effect(() => {
		if (baselined) return;
		baselined = true;
		floating.baselineSeen();
	});

	$effect(() => {
		void ai.jobs.history.length;
		// Auto-seen only while the bounded panel actually shows Chat —
		// an Activity open (e.g. a diagnose approval) must not mark a
		// chat result seen unseen.
		if (floating.open && boundCtx && boundTabIsChat()) floating.markSeen(boundCtx.root);
		floating.armPillDeadlines(Date.now());
	});

	// --- pill selection + ticker ---------------------------------------------------

	let nowMs = $state(Date.now());
	const pillResult = $derived(
		selectAssistantPill({
			jobs: Object.values(ai.jobs.active),
			history: ai.jobs.history,
			currentRoot: contextCtx?.root ?? null,
			seenJobIds: floating.seenJobIds,
			pillDeadlines: floating.pillDeadlines,
			now: nowMs,
		}),
	);
	const pill = $derived(pillResult.pill);
	const unseenDotRoot = $derived(pillResult.unseenDotRoot);

	const needsTicker = $derived(
		pill !== null || floating.open || Object.keys(ai.jobs.active).length > 0,
	);
	$effect(() => {
		if (!needsTicker) return;
		return retainClock(1_000, (t) => {
			nowMs = t;
		});
	});

	const pillCtx = $derived(pill ? ctxForSelection(pill) : null);
	const dotCtx = $derived.by<AssistantRepoContext | null>(() => {
		if (unseenDotRoot === null) return null;
		const record = ai.jobs.history.find(
			(r) => r.feature === "chat" && r.root === unseenDotRoot,
		);
		return record ? resolveCtx(record.root!, record.repoId, record.repoName) : null;
	});

	const enabled = $derived(ai.isEnabled());
	const canShow = $derived(
		enabled &&
			!showMachineFiles &&
			(contextCtx !== null || floating.override !== null || pillCtx !== null || dotCtx !== null),
	);
	let everVisible = $state(false);
	$effect(() => {
		if (canShow) everVisible = true;
	});

	const fabCtx = $derived(contextCtx ?? pillCtx ?? dotCtx);

	// Mirror the visual mode for the toaster's stacking (lift / relocate).
	$effect(() => {
		const mode = !canShow ? "hidden" : floating.open ? "open" : pill ? "pill" : "icon";
		if (floating.toastMode !== mode) floating.toastMode = mode;
	});

	// Mount the bound repo's instance once it becomes the target.
	$effect(() => {
		if (floating.open && boundCtx) floating.ensureMounted(boundCtx);
	});

	// --- pill text + rotation -------------------------------------------------------

	const pillConfig = $derived(ai.assistantPillConfig());
	const runningSegments = $derived(
		pill?.kind === "running" && pill.job !== null
			? pillMainSegments(pill.job, pillConfig, nowMs)
			: [],
	);
	let rotationIndex = $state(0);
	let rotationPaused = $state(false);
	let rotationJobId: string | null = null;
	$effect(() => {
		const id = pill?.job?.id ?? null;
		if (id !== rotationJobId) {
			rotationJobId = id;
			rotationIndex = 0;
		}
	});
	$effect(() => {
		if (rotationPaused || reducedMotion) return;
		if (pill?.kind !== "running" || runningSegments.length < 2) return;
		// `retainClock` invokes the callback synchronously on subscribe,
		// inside this effect's tracking scope: the read-modify-write of
		// `rotationIndex` there re-triggered the effect forever
		// (`effect_update_depth_exceeded`, QA2-#19). Skip the immediate
		// subscribe tick and untrack the advance so no dep is registered.
		let first = true;
		return retainClock(3_000, () => {
			if (first) {
				first = false;
				return;
			}
			untrack(() => {
				rotationIndex = (rotationIndex + 1) % Math.max(1, runningSegments.length);
			});
		});
	});

	const pillText = $derived.by(() => {
		if (!pill) return null;
		const prefixName =
			pill.root !== contextCtx?.root && pill.repoName ? pill.repoName : "";
		const prefix = prefixName ? `${prefixName} · ` : "";
		if (pill.kind === "approval") {
			const featurePrefix =
				pill.feature !== "chat" ? `${aiFeatureLabel(pill.feature)} · ` : "";
			return `${prefix}${featurePrefix}⚠ ${pill.approvalCount} approval${pill.approvalCount === 1 ? "" : "s"} needed · expires ${approvalCountdown(pill.approvalExpiresAt ?? nowMs, nowMs)}`;
		}
		if (pill.kind === "error") return `${prefix}Error — tap to open`;
		if (pill.kind === "done") {
			const record = pill.record;
			const label =
				record?.status === "cancelled"
					? "Cancelled"
					: `Done in ${aiResultSeconds(record?.elapsedMs ?? 0)}`;
			return `${prefix}${label} — tap to open`;
		}
		const main = runningSegments[rotationIndex % Math.max(1, runningSegments.length)] ?? "Generating";
		const suffix = pill.job ? pillSuffixSegments(pill.job, pillConfig, nowMs) : [];
		return [prefixName, main, ...suffix].filter((p) => p.length > 0).join(" · ");
	});
	const pillAriaLabel = $derived.by(() => {
		if (!pill || !pillText) return "Open AI assistant";
		if (pill.kind === "approval") return `AI assistant: ${pillText}`;
		if (pill.kind === "running") return `AI assistant running: ${pillText}`;
		return `AI assistant: ${pillText}`;
	});

	// --- open / close / focus ---------------------------------------------------------

	let rootEl = $state<HTMLElement | null>(null);
	let fabBtnEl = $state<HTMLButtonElement | null>(null);
	let focusToken = 0;

	/** True when the bound panel instance currently shows its Chat tab. */
	function boundTabIsChat(): boolean {
		const wrap = boundWrapper();
		const selected = wrap?.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]');
		return selected?.textContent?.trim() === "Chat";
	}

	function boundWrapper(): HTMLElement | null {
		const wrappers = rootEl?.querySelectorAll<HTMLElement>("[data-assistant-bound]");
		for (const el of wrappers ?? []) {
			if (el.dataset.assistantBound === "true") return el;
		}
		return null;
	}

	/** Post-open focus per entry point; retries while the lazy chunk lands. */
	async function scheduleFocus(kind: "composer" | "activity" | "approval"): Promise<void> {
		const token = ++focusToken;
		for (let attempt = 0; attempt < 40; attempt += 1) {
			await tick();
			await new Promise((r) => setTimeout(r, 40));
			if (token !== focusToken || !floating.open) return;
			const wrap = boundWrapper();
			if (!wrap) continue;
			// Per-repo AI disabled: there is no composer to focus (and
			// the FAB unmounts on open, dropping focus to <body>).
			// Land on the selected Chat tab instead so the panel has a
			// predictable focus home — and panel-scoped Escape works.
			// Checked before the visibility guard: the marker only
			// exists once the bound instance has actually rendered.
			if (wrap.querySelector("[data-assistant-unavailable]")) {
				focusSelectedTab(wrap);
				return;
			}
			if (wrap.getClientRects().length === 0) continue;
			if (kind === "approval") {
				const card = wrap.querySelector<HTMLElement>("[data-first-pending-approval='true']");
				if (card) {
					card.scrollIntoView({ block: "center" });
					const target =
						card.querySelector<HTMLElement>("input") ??
						card.querySelector<HTMLElement>("[data-approval-primary='true']");
					target?.focus();
					return;
				}
				continue;
			}
			if (kind === "activity") {
				const tab = wrap.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]');
				if (tab) {
					tab.focus();
					return;
				}
				continue;
			}
			const composer = wrap.querySelector<HTMLTextAreaElement>(
				'textarea[aria-label="Ask the assistant"]',
			);
			if (composer) {
				composer.focus();
				return;
			}
		}
		// Retries exhausted (slow chunk, missing target): still leave
		// focus inside the panel rather than wherever it happened to be.
		// No visibility guard here: the bound wrapper is by definition
		// the visible instance while open, and `getClientRects` is
		// empty in environments without layout.
		if (token === focusToken && floating.open) {
			const wrap = boundWrapper();
			if (wrap) focusSelectedTab(wrap);
		}
	}

	function focusSelectedTab(wrap: HTMLElement): void {
		const tab = wrap.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]');
		tab?.focus();
	}

	function openWith(
		ctx: AssistantRepoContext,
		opts: {
			tab?: "chat" | "activity";
			jobId?: string | null;
			focusApproval?: boolean;
			markSeen?: boolean;
		},
		focus: "composer" | "activity" | "approval",
	): void {
		floating.openFor(ctx, opts);
		void scheduleFocus(focus);
	}

	/**
	 * Opens an approval selection at its actionable surface: chat
	 * approvals in Chat (the live bubble's cards), any other feature's
	 * approvals in Activity (the live-approvals section), both landing
	 * focus on the first pending card.
	 */
	function openApproval(sel: AssistantPillSelection): void {
		const ctx = ctxForSelection(sel);
		if (sel.feature !== "chat") {
			openWith(
				ctx,
				{ tab: "activity", jobId: sel.job?.id ?? null, focusApproval: true, markSeen: false },
				"approval",
			);
		} else {
			openWith(ctx, { tab: "chat", focusApproval: true }, "approval");
		}
	}

	function collapse(refocusFab = false): void {
		floating.close();
		if (refocusFab) {
			void tick().then(() => fabBtnEl?.focus());
		}
	}

	function toggleAssistant(): void {
		if (floating.open) {
			collapse(true);
			return;
		}
		const ctx = fabCtx;
		if (ctx) openWith(ctx, { tab: "chat" }, "composer");
	}

	// Bus entries: the palette/shortcut toggle and the status-bar deep link.
	// `open-ai-settings` also collapses the panel: the settings hub lives
	// in the z-40 band (below this panel's z-45), so it must take over
	// the screen rather than open underneath the panel.
	$effect(() => {
		const offs = [
			onUiEvent("assistant-toggle", () => toggleAssistant()),
			onUiEvent("open-ai-settings", () => {
				if (floating.open) collapse(false);
			}),
			onUiEvent("ai-open-activity", (payload) => {
				const jobId = payload?.jobId ?? null;
				const activeSource = jobId !== null ? ai.jobs.active[jobId] : undefined;
				const source = activeSource ?? ai.jobs.history.find((r) => r.id === jobId);
				const root = source?.root ?? (payload?.repoId ? tabStore.rootFor(payload.repoId) : undefined);
				const repoId = payload?.repoId ?? source?.repoId;
				const ctx =
					root && repoId
						? resolveCtx(root, repoId, source?.repoName)
						: (boundCtx ?? contextCtx);
				// A row whose job pends approvals lands on its cards; a
				// non-chat job's open must not mark a chat run seen.
				const pending = (activeSource?.agentic?.controller.pending.length ?? 0) > 0;
				if (ctx) {
					openWith(
						ctx,
						{
							tab: "activity",
							jobId,
							focusApproval: pending,
							markSeen: source ? source.feature === "chat" : true,
						},
						pending ? "approval" : "activity",
					);
				}
			}),
		];
		return () => offs.forEach((off) => off());
	});

	// --- outside-click collapse ---------------------------------------------------------

	function isLayerTarget(target: EventTarget | null): boolean {
		if (!(target instanceof Element)) return false;
		return (
			target.closest('[data-floating-layer="true"]') !== null ||
			target.closest('[data-slot$="-overlay"]') !== null ||
			target.closest('[role="dialog"]') !== null ||
			target.closest('[role="menu"]') !== null ||
			target.closest('[role="listbox"]') !== null
		);
	}

	$effect(() => {
		if (!floating.open || showMachineFiles) return;
		const onPointerDown = (event: PointerEvent): void => {
			const target = event.target;
			if (target instanceof Node && rootEl?.contains(target)) return;
			if (isLayerTarget(target)) return;
			collapse(false);
		};
		document.addEventListener("pointerdown", onPointerDown, true);
		return () => document.removeEventListener("pointerdown", onPointerDown, true);
	});

	// Register as a panel-tier overlay while open so lower surfaces
	// (Overview's Escape-to-exit) defer to the panel, and the Escape
	// backstop below can defer to anything registered above it
	// (palette, context menu, …).
	// `untrack`: open()/close() read the stack's own reactive map, which
	// would otherwise make this effect re-run on every registration.
	$effect(() => {
		if (!floating.open) return;
		untrack(() => overlayStack.open("floating-assistant", OverlayLayer.panel));
		return () => untrack(() => overlayStack.close("floating-assistant"));
	});

	// Escape backstop for when focus never entered the panel (opened
	// via shortcut/FAB while the diff editor or page body kept focus).
	// Bubble phase: the target's own handlers run first — a claimed
	// Escape arrives `defaultPrevented` (modal dialogs, the palette)
	// or stops propagating entirely. Collapse only when no higher
	// layer owns the press: another overlay on top of the stack, a
	// layer target (dialog/menu/listbox/popover not registered in the
	// stack), or an outside editable (inputs and the CodeMirror diff
	// own their Escape — e.g. DiffViewer clears its selection on any
	// document Escape, which must not also collapse this panel).
	// In-panel Escape is the section handler's job, not this one's.
	$effect(() => {
		if (!floating.open || showMachineFiles) return;
		const onKeydown = (event: KeyboardEvent): void => {
			if (event.key !== "Escape" || event.defaultPrevented) return;
			const top = overlayStack.top;
			if (top !== null && top !== "floating-assistant") return;
			const target = event.target;
			if (target instanceof Node && rootEl?.contains(target)) return;
			if (isLayerTarget(target) || isEditableTarget(target)) return;
			collapse(true);
		};
		document.addEventListener("keydown", onKeydown);
		return () => document.removeEventListener("keydown", onKeydown);
	});

	function isEditableTarget(target: EventTarget | null): boolean {
		if (!(target instanceof Element)) return false;
		return (
			target.closest(".cm-editor") !== null ||
			target.closest('input, textarea, select, [contenteditable="true"], [contenteditable=""]') !==
				null
		);
	}

	function onPanelKeydown(event: KeyboardEvent): void {
		if (event.key !== "Escape") return;
		// A child inside the panel already claimed this Escape (e.g.
		// the model picker's custom-entry cancel) — collapsing too
		// would swallow the panel along with the child's own cancel.
		if (event.defaultPrevented) return;
		event.preventDefault();
		event.stopPropagation();
		collapse(true);
	}

	// --- background alert strip (open on another repo) ----------------------------------

	let dismissedAlertKey = $state<string | null>(null);
	const backgroundAlert = $derived.by(() => {
		if (!floating.open || !boundCtx || !pill) return null;
		if (pill.kind !== "approval" && pill.kind !== "error") return null;
		// Foreign-repo alerts always strip. A same-repo NON-chat approval
		// strips too: the Chat tab can't show its cards (they live in
		// Activity), so without the strip it would be invisible here.
		const isForeign = pill.root !== boundCtx.root;
		const isLocalNonChatApproval = pill.kind === "approval" && pill.feature !== "chat";
		if (!isForeign && !isLocalNonChatApproval) return null;
		const key = `${pill.root}:${pill.job?.id ?? pill.record?.id ?? ""}:${pill.kind}`;
		if (key === dismissedAlertKey) return null;
		return { sel: pill, key };
	});

	const showHeaderDot = $derived(
		floating.open &&
			boundCtx !== null &&
			unseenDotRoot !== null &&
			unseenDotRoot !== boundCtx.root &&
			dotCtx !== null,
	);

	const mountedList = $derived(Object.values(floating.mounted));
</script>

{#snippet sparkle()}
	<svg
		aria-hidden="true"
		width="17"
		height="17"
		viewBox="0 0 24 24"
		fill="currentColor"
		class="flex-none"
	>
		<path
			d="M12 2l2.09 6.26L20 10.35l-5.91 2.09L12 18.7l-2.09-6.26L4 10.35l5.91-2.09L12 2z"
		/>
		<path d="M19 15l1.18 3.32L23.5 19.5l-3.32 1.18L19 24l-1.18-3.32L14.5 19.5l3.32-1.18L19 15z" />
	</svg>
{/snippet}

{#if everVisible}
	<div
		bind:this={rootEl}
		data-floating-assistant="true"
		class="above-dock-fab fixed right-[calc(1rem_+_env(safe-area-inset-right,0px))] z-[45] flex flex-col items-end {canShow ? '' : 'hidden'}"
		inert={!canShow}
	>
		{#if floating.open && boundCtx}
			<!-- The panel hangs from the trigger's corner above the bottom
			     dock (`above-dock-fab` sets `--fab-bottom`); its height
			     leaves that out too, so it ends below the app bar on a
			     phone. -->
			<!-- svelte-ignore a11y_no_noninteractive_element_to_interactive_role -->
			<section
				role="dialog"
				aria-modal="false"
				aria-label="AI assistant"
				class="flex h-[min(600px,calc(100dvh-4.5rem))] w-[min(400px,calc(100vw-1.5rem))] max-w-full flex-col overflow-hidden rounded-xl border border-border bg-background shadow-2xl max-sm:h-[70dvh] max-sm:w-[calc(100vw-1.5rem)] max-h-[calc(100dvh-4.5rem-_var(--fab-bottom,2.25rem))] max-sm:max-h-[calc(100dvh-7rem-_var(--fab-bottom,2.25rem))]"
			onkeydown={onPanelKeydown}
			>
				<div
					class="flex flex-none items-center gap-1.5 border-b border-border bg-popover px-2.5 py-1.5"
				>
					<span class="flex-none text-primary-ink" aria-hidden="true">
						{@render sparkle()}
					</span>
					<span class="text-ui-meta font-medium text-foreground">AI assistant</span>
					<span class="min-w-0 flex-1 truncate text-ui-meta text-muted-foreground">
						{boundCtx.name}
					</span>
					{#if showHeaderDot && dotCtx}
						<button
							class="relative flex-none rounded-sm p-1 hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
							type="button"
							aria-label="Unseen result in {dotCtx.name} — open"
							title="Unseen result in {dotCtx.name}"
							onclick={() => dotCtx && openWith(dotCtx, { tab: "chat" }, "composer")}
						>
							<span class="block size-2 rounded-full bg-primary" aria-hidden="true"></span>
						</button>
					{/if}
					<button
						class="flex-none rounded-sm p-1 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
						type="button"
						aria-label="Collapse AI assistant"
						onclick={() => collapse(true)}
					>
						<Icon icon={iconClose} size={13} />
					</button>
				</div>

				{#if backgroundAlert}
					<div
						class="flex flex-none items-center gap-2 border-b border-border bg-amber-500/10 px-2.5 py-1.5 text-ui-meta text-foreground"
						role="status"
					>
						<span class="min-w-0 flex-1 truncate">
							{backgroundAlert.sel.kind === "approval"
								? `⚠ ${backgroundAlert.sel.feature !== "chat" ? `${aiFeatureLabel(backgroundAlert.sel.feature)} approval` : "Approval"} needed in ${backgroundAlert.sel.repoName ?? "another repo"}`
								: `Error in ${backgroundAlert.sel.repoName ?? "another repo"}`}
						</span>
						<button
							class="flex-none rounded-sm px-1.5 py-px font-medium hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
							type="button"
							onclick={() => {
								if (backgroundAlert.sel.kind === "approval") {
									openApproval(backgroundAlert.sel);
								} else {
									openWith(ctxForSelection(backgroundAlert.sel), { tab: "chat" }, "composer");
								}
							}}>View</button
						>
						<button
							class="flex-none rounded-sm p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
							type="button"
							aria-label="Dismiss"
							onclick={() => (dismissedAlertKey = backgroundAlert.key)}
						>
							<Icon icon={iconClose} size={12} />
						</button>
					</div>
				{/if}

				<div class="flex min-h-0 flex-1 flex-col">
					{#each mountedList as ctx (ctx.root)}
						{@const isBound = boundCtx.root === ctx.root}
						<div
							data-assistant-bound={isBound ? "true" : "false"}
							class="flex min-h-0 flex-1 flex-col {isBound ? '' : 'hidden'}"
							aria-hidden={!isBound}
							inert={!isBound}
						>
							<FloatingAssistantInstance
								{ctx}
								diffPath={floating.diffPaths[ctx.root] ?? null}
								highlightJobId={floating.highlights[ctx.root] ?? null}
								requestTab={floating.request?.root === ctx.root
									? floating.request.tab
									: "chat"}
								requestNonce={floating.request?.root === ctx.root
									? floating.request.nonce
									: 0}
							/>
						</div>
					{/each}
				</div>
			</section>
		{:else if pill}
			<button
				bind:this={fabBtnEl}
				class="flex max-w-[min(360px,calc(100vw-2rem))] items-center gap-2 rounded-full border border-border bg-popover px-3 py-2 text-ui-meta text-foreground shadow-lg transition-[width] duration-200 hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary motion-reduce:transition-none {pill.kind ===
				'approval'
					? 'border-amber-500/70 motion-safe:animate-pulse'
					: pill.kind === 'error'
						? 'border-destructive/60'
						: ''}"
				type="button"
				aria-label={pillAriaLabel}
				onclick={() => {
					if (pill.kind === "approval") {
						openApproval(pill);
						return;
					}
					const ctx = pillCtx;
					if (!ctx) return;
					openWith(ctx, { tab: "chat" }, "composer");
				}}
				onpointerenter={() => (rotationPaused = true)}
				onpointerleave={() => (rotationPaused = false)}
				onfocus={() => (rotationPaused = true)}
				onblur={() => (rotationPaused = false)}
			>
				<span
					class="relative flex-none text-primary-ink {pill.kind === 'running'
						? 'motion-safe:animate-pulse'
						: ''}"
					aria-hidden="true"
				>
					{@render sparkle()}
				</span>
				<span class="min-w-0 flex-1 truncate text-left">{pillText}</span>
			</button>
		{:else}
			<button
				bind:this={fabBtnEl}
				class="relative grid size-11 flex-none place-items-center rounded-full border border-border bg-popover text-primary-ink shadow-lg transition-transform duration-200 hover:scale-105 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary motion-reduce:transition-none motion-reduce:hover:scale-100"
				type="button"
				aria-label={unseenDotRoot
					? "AI assistant — unseen result, open"
					: "Open AI assistant"}
				aria-expanded={floating.open}
				onclick={toggleAssistant}
			>
				{@render sparkle()}
				{#if unseenDotRoot}
					<span
						class="absolute top-1.5 right-1.5 size-2 rounded-full bg-primary ring-2 ring-popover"
						aria-hidden="true"
					></span>
				{/if}
			</button>
		{/if}
	</div>
{/if}
