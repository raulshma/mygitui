<script lang="ts">
  /**
   * Floating vertical overlay scrollbar bound to an external scroll viewport.
   *
   * Lets the viewport hide its native scrollbar (`no-scrollbar`) and omit
   * `scrollbar-gutter: stable` so content always spans 100% of the container
   * width with zero layout shift as items grow or shrink across the overflow
   * threshold. Appears on viewport hover, scroll activity, or thumb drag.
   */
  const TRACK_INSET = 2;
  const MIN_THUMB_PX = 24;
  const IDLE_HIDE_MS = 900;

  interface Props {
    viewport: HTMLElement | null | undefined;
  }

  let { viewport }: Props = $props();

  let scrollTop = $state(0);
  let scrollHeight = $state(0);
  let clientHeight = $state(0);

  let hoveringViewport = $state(false);
  let hoveringThumb = $state(false);
  let scrolling = $state(false);
  let dragging = $state(false);
  let stopActiveDrag: (() => void) | null = null;

  const canScroll = $derived(clientHeight > 0 && scrollHeight > clientHeight + 1);
  const trackHeight = $derived(Math.max(0, clientHeight - TRACK_INSET * 2));
  const thumbHeight = $derived(
    canScroll
      ? Math.min(
          trackHeight,
          Math.max(MIN_THUMB_PX, Math.round((clientHeight / scrollHeight) * trackHeight)),
        )
      : 0,
  );
  const maxScroll = $derived(Math.max(1, scrollHeight - clientHeight));
  const maxThumbTop = $derived(Math.max(0, trackHeight - thumbHeight));
  const thumbTop = $derived(
    canScroll
      ? Math.min(maxThumbTop, Math.max(0, (scrollTop / maxScroll) * maxThumbTop))
      : 0,
  );
  const visible = $derived(
    canScroll && (hoveringViewport || hoveringThumb || scrolling || dragging),
  );
  const active = $derived(hoveringThumb || dragging);

  function readMetrics(el: HTMLElement) {
    scrollTop = el.scrollTop;
    scrollHeight = el.scrollHeight;
    clientHeight = el.clientHeight;
  }

  $effect(() => {
    const el = viewport;
    if (!el) {
      scrollTop = 0;
      scrollHeight = 0;
      clientHeight = 0;
      hoveringViewport = false;
      scrolling = false;
      return;
    }

    let rafId = 0;
    let hideTimer: ReturnType<typeof setTimeout> | null = null;

    const scheduleSync = () => {
      if (rafId !== 0) return;
      rafId = requestAnimationFrame(() => {
        rafId = 0;
        readMetrics(el);
      });
    };

    const onScroll = () => {
      readMetrics(el);
      scrolling = true;
      if (hideTimer !== null) clearTimeout(hideTimer);
      hideTimer = setTimeout(() => {
        hideTimer = null;
        scrolling = false;
      }, IDLE_HIDE_MS);
    };

    const onPointerEnter = () => {
      readMetrics(el);
      hoveringViewport = true;
    };

    const onPointerLeave = () => {
      hoveringViewport = false;
    };

    readMetrics(el);
    el.addEventListener("scroll", onScroll, { passive: true });
    el.addEventListener("pointerenter", onPointerEnter);
    el.addEventListener("pointerleave", onPointerLeave);

    let resizeObserver: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      resizeObserver = new ResizeObserver(() => readMetrics(el));
      resizeObserver.observe(el);
    }

    let mutationObserver: MutationObserver | null = null;
    if (typeof MutationObserver !== "undefined") {
      mutationObserver = new MutationObserver(scheduleSync);
      mutationObserver.observe(el, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["style", "class", "hidden"],
      });
    }

    return () => {
      stopActiveDrag?.();
      if (rafId !== 0) cancelAnimationFrame(rafId);
      if (hideTimer !== null) clearTimeout(hideTimer);
      el.removeEventListener("scroll", onScroll);
      el.removeEventListener("pointerenter", onPointerEnter);
      el.removeEventListener("pointerleave", onPointerLeave);
      resizeObserver?.disconnect();
      mutationObserver?.disconnect();
    };
  });

  function onThumbPointerDown(event: PointerEvent) {
    const el = viewport;
    if (!el || event.button !== 0 || !canScroll) return;

    event.preventDefault();
    event.stopPropagation();

    const thumbEl = event.currentTarget as HTMLElement | null;
    try {
      thumbEl?.setPointerCapture(event.pointerId);
    } catch {
      // Synthetic pointer events in tests may not register an active pointerId.
    }

    dragging = true;
    const startY = event.clientY;
    const startScrollTop = el.scrollTop;

    const onMove = (moveEvent: PointerEvent) => {
      const currentMaxThumb = Math.max(0, el.clientHeight - TRACK_INSET * 2 - thumbHeight);
      const currentMaxScroll = Math.max(0, el.scrollHeight - el.clientHeight);
      if (currentMaxThumb <= 0 || currentMaxScroll <= 0) return;
      const deltaY = moveEvent.clientY - startY;
      const next = startScrollTop + (deltaY / currentMaxThumb) * currentMaxScroll;
      el.scrollTop = Math.min(currentMaxScroll, Math.max(0, next));
      readMetrics(el);
    };

    const cleanup = () => {
      dragging = false;
      stopActiveDrag = null;
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", cleanup);
      window.removeEventListener("pointercancel", cleanup);
    };

    stopActiveDrag?.();
    stopActiveDrag = cleanup;
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", cleanup);
    window.addEventListener("pointercancel", cleanup);
  }
</script>

{#if canScroll}
  <div
    class="overlay-scrollbar pointer-events-none absolute top-0 right-0 bottom-0 z-10 w-2.5 select-none transition-opacity duration-150 {visible
      ? 'opacity-100'
      : 'opacity-0'}"
    aria-hidden="true"
  >
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="overlay-scrollbar-thumb absolute right-0 top-[2px] flex w-2.5 justify-end pr-[2px] touch-none {visible
        ? 'pointer-events-auto cursor-default'
        : 'pointer-events-none'}"
      style:height={`${thumbHeight}px`}
      style:transform={`translateY(${thumbTop}px)`}
      onpointerenter={() => {
        hoveringThumb = true;
      }}
      onpointerleave={() => {
        hoveringThumb = false;
      }}
      onpointerdown={onThumbPointerDown}
    >
      <div
        class="h-full rounded-full transition-[width,background-color] duration-150 {active
          ? 'w-[6px] bg-[var(--scrollbar-thumb-hover)]'
          : 'w-[5px] bg-[var(--scrollbar-thumb)]'}"
      ></div>
    </div>
  </div>
{/if}
