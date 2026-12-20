/**
 * Bottom dock — the chrome laid along the window's bottom edge: the
 * phone's navigation bar, the stacked tab bar, the commit composer above
 * it. A floating layer anchored to that edge (the assistant trigger, the
 * toaster) has to float above that chrome instead of covering it, so each
 * docked element reports its height here and the total is published as
 * `--dock-bottom` on `<html>` (a consumer adds its own margin).
 *
 * An element joins through the `dockBottom` action. Its parameter says
 * whether the element is at the window's bottom edge *now*: the commit
 * composer is only while it is the stacked Status view — kept alive in a
 * hidden view, or docked at the bottom of a sidebar, it is not in the way
 * of anything. Heights come from a ResizeObserver; nothing polls.
 *
 * Geometry is read, never written: a docked element keeps its own layout.
 * Lives in a `.svelte.ts` module because `$state` only compiles here.
 */

interface DockEntry {
  /** At the window's bottom edge right now (the action's parameter). */
  enabled: boolean;
  /** Last measured height, CSS px. */
  height: number;
}

const entries = new Map<HTMLElement, DockEntry>();
let observer: ResizeObserver | null = null;

const state = $state<{ height: number }>({ height: 0 });

/** The dock's height, as a custom property on `<html>` for CSS `bottom` values. */
export const DOCK_BOTTOM_VAR = "--dock-bottom";

/** The combined height (CSS px) of what is docked at the bottom edge. */
export const bottomDock = {
  get height(): number {
    return state.height;
  },
};

/**
 * A view kept alive is hidden with `visibility`, which leaves its layout
 * (and so its measured height) in place; `checkVisibility` only reports
 * that with `visibilityProperty` set, and sees through it where it exists.
 */
function shown(node: HTMLElement): boolean {
  return (
    typeof node.checkVisibility !== "function" ||
    node.checkVisibility({ visibilityProperty: true })
  );
}

function reflect(height: number): void {
  try {
    document.documentElement.style.setProperty(DOCK_BOTTOM_VAR, `${height}px`);
  } catch {
    // No document to reflect onto.
  }
}

function recompute(): void {
  let total = 0;
  for (const [node, entry] of entries) {
    if (entry.enabled && node.isConnected && shown(node)) total += entry.height;
  }
  const height = Math.ceil(total);
  if (height === state.height) return;
  state.height = height;
  reflect(height);
}

/**
 * Marks an element as part of the bottom dock. `enabled` is reactive like
 * any action parameter: true while the element sits at the window's
 * bottom edge (see the module note).
 */
export function dockBottom(node: HTMLElement, enabled: boolean): {
  update(next: boolean): void;
  destroy(): void;
} {
  entries.set(node, { enabled, height: node.getBoundingClientRect().height });
  if (typeof ResizeObserver === "function") {
    observer ??= new ResizeObserver((records) => {
      for (const record of records) {
        const entry = entries.get(record.target as HTMLElement);
        if (entry) entry.height = record.borderBoxSize?.[0]?.blockSize ?? record.contentRect.height;
      }
      recompute();
    });
    observer.observe(node);
  }
  recompute();
  return {
    update(next) {
      const entry = entries.get(node);
      if (!entry || entry.enabled === next) return;
      entry.enabled = next;
      // The flag flips in the flush that shows or hides the views it
      // describes: visibility can only be read once that flush has ended.
      queueMicrotask(recompute);
    },
    destroy() {
      observer?.unobserve(node);
      entries.delete(node);
      recompute();
    },
  };
}
