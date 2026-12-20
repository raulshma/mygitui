<script lang="ts">
  /**
   * Renders the toast stack (bottom-right). State and auto-dismiss live in
   * `$lib/toast`; this component is purely presentational.
   *
   * Accessibility (M7 I2): each toast is its own live region — polite
   * `role="status"` for info/success, assertive `role="alert"` for errors —
   * so new toasts are announced without nesting live regions (a live-region
   * ancestor here would double-announce or suppress the children). Hovering
   * a toast pauses its auto-dismiss timer; leaving resumes the remainder.
   */
  import { fly } from "svelte/transition";
  import { dismissToast, getToasts, pauseToast, resumeToast, type ToastKind } from "$lib/toast";
  import { floatingAssistant } from "$lib/components/ai/floatingAssistantStore.svelte";
  import { t } from "$lib/i18n";
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import iconSuccess from "@ktibow/iconset-material-symbols/check-circle";
  import iconError from "@ktibow/iconset-material-symbols/error";
  import iconInfo from "@ktibow/iconset-material-symbols/info";
  import iconClose from "@ktibow/iconset-material-symbols/close";

  const GLYPHS = { success: iconSuccess, error: iconError, info: iconInfo } as const;

  function glyph(kind: ToastKind) {
    return GLYPHS[kind];
  }

  const reduceMotion =
    typeof window !== "undefined" &&
    (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false);
  // Motion grammar (app.css): enter ≤150ms ease-out, exit ≤100ms. Svelte's
  // JS-driven `fly` can't reach the CSS reduced-motion rule, so the query is
  // handled here (0 = instant).
  const inDuration = reduceMotion ? 0 : 150;
  const outDuration = reduceMotion ? 0 : 100;

  // Floating-assistant stacking (ADR 0012): lift above the status pill;
  // relocate top-right (below the titlebar) while the panel is open.
  // Popout windows never mount the host, so the mode stays "hidden" and
  // toasts keep their classic bottom-right home there.
  // Screen-edge offsets add the safe-area insets so toasts clear the
  // gesture bar / cutout on edge-to-edge Android (0 on desktop), and the
  // bottom ones clear the bottom dock (phone navigation bar, stacked tab
  // bar, commit composer — `above-dock-*` in app.css).
  const placement = $derived(
    floatingAssistant.toastMode === "open"
      ? "right-[calc(1rem_+_env(safe-area-inset-right,0px))] top-[calc(3.5rem_+_env(safe-area-inset-top,0px))]"
      : floatingAssistant.toastMode === "pill"
        ? "above-dock-pill right-[calc(1rem_+_env(safe-area-inset-right,0px))]"
        : "above-dock-toast right-[calc(1rem_+_env(safe-area-inset-right,0px))]",
  );
</script>

<div
  data-floating-layer="true"
  class="toaster fixed z-1000 flex max-w-[min(24rem,calc(100vw-2rem))] flex-col gap-2 {placement}"
>
  {#each getToasts() as item (item.id)}
    <div
      class="toast group pointer-events-auto flex items-center gap-2 rounded-lg border border-border border-l-[3px] border-l-primary bg-popover px-3 py-2.5 text-popover-foreground shadow-lg outline-none data-[kind=success]:border-l-[var(--app-added)] data-[kind=error]:border-l-destructive"
      role={item.kind === "error" ? "alert" : "status"}
      aria-live={item.kind === "error" ? "assertive" : "polite"}
      data-kind={item.kind}
      onpointerenter={() => pauseToast(item.id)}
      onpointerleave={() => resumeToast(item.id)}
      in:fly={{ y: 8, duration: inDuration }}
      out:fly={{ y: 4, duration: outDuration }}
    >
      <!-- Semantic accents: shape + glyph carry the meaning, color reinforces it. -->
      <span
        class="badge grid size-5 flex-none place-items-center rounded-full bg-primary text-primary-foreground group-data-[kind=success]:bg-[var(--app-added)] group-data-[kind=error]:bg-destructive"
        aria-hidden="true"
      >
        <Icon icon={glyph(item.kind)} size={13} />
      </span>
      <span class="message min-w-0 flex-1 text-ui-base [overflow-wrap:anywhere]">{item.message}</span>
      {#each item.actions.length > 0 ? item.actions : item.action ? [item.action] : [] as toastAction (toastAction.label)}
        <Button
          class="action flex-none font-medium text-primary-ink hover:text-primary-ink focus-visible:text-primary-ink"
          variant="ghost"
          size="sm"
          type="button"
          onclick={() => {
            toastAction.run();
            dismissToast(item.id);
          }}
        >
          {toastAction.label}
        </Button>
      {/each}
      {#if item.count > 1}
        <span
          class="repeat flex-none rounded-full bg-muted px-1.5 py-0.5 text-ui-micro font-semibold leading-none text-muted-foreground tabular-nums"
          aria-label={t("toaster.repeated", { count: item.count })}
        >×{item.count}</span>
      {/if}
      <Button
        class="close flex-none text-muted-foreground/70 hover:text-foreground focus-visible:text-foreground"
        variant="ghost"
        size="icon-xs"
        type="button"
        aria-label={t("toaster.dismiss")}
        onclick={() => dismissToast(item.id)}
      >
        <Icon icon={iconClose} size={13} />
      </Button>
    </div>
  {/each}
</div>