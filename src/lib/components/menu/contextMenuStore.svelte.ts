/**
 * Global context-menu store (M9 F1) — one shared menu instance, opened by
 * any surface (commit rows, status files, branches, reflog entries) with a
 * position and an item list. `ContextMenu.svelte` renders it; this module
 * owns the state (runes, like the other stores).
 *
 * Items are plain data so callers build menus inline; `run` receives no
 * arguments (closures capture context). Separators are `{ separator: true }`.
 */

import type { IconifyIcon } from "@iconify/types";
import { OverlayLayer, overlayStack } from "$lib/state/overlays.svelte";

/** Secondary affordance rendered as a small button on the entry's right. */
export interface MenuEntryAction {
  label: string;
  /** Optional leading icon (Iconify icon data, drawn at 16px). */
  icon?: IconifyIcon;
  run: () => void;
}

export interface MenuItem {
  id: string;
  label: string;
  /** Non-interactive section label above this item. */
  heading?: string;
  headingIcon?: IconifyIcon;
  badge?: string;
  current?: boolean;
  title?: string;
  detail?: string;
  ariaLabel?: string;
  /** Optional leading icon (Iconify icon data, drawn at 16px). */
  icon?: IconifyIcon;
  /** Renders in the danger color (destructive actions). */
  danger?: boolean;
  disabled?: boolean;
  /** Optional trailing action (e.g. "Pin to rail" on a panel entry). */
  action?: MenuEntryAction;
  run: () => void;
}

export interface MenuSeparator {
  separator: true;
}

export type MenuEntry = MenuItem | MenuSeparator;

/** Which edge of the anchor the menu hangs from. */
export type MenuAlign = "start" | "end";

interface ContextMenuState {
  open: boolean;
  x: number;
  y: number;
  /**
   * With `end`, the menu's end edge sits at `x` instead of its start edge:
   * a menu under a toolbar's last button would otherwise hang past the
   * viewport and be pushed back flush against its edge.
   */
  align: MenuAlign;
  entries: MenuEntry[];
}

let state = $state<ContextMenuState>({
  open: false,
  x: 0,
  y: 0,
  align: "start",
  entries: [],
});

/** Flips an entry to a separator check in templates. */
export function isSeparator(entry: MenuEntry): entry is MenuSeparator {
  return "separator" in entry;
}

export const contextMenu = {
  get open(): boolean {
    return state.open;
  },
  get x(): number {
    return state.x;
  },
  get y(): number {
    return state.y;
  },
  get entries(): MenuEntry[] {
    return state.entries;
  },
  get align(): MenuAlign {
    return state.align;
  },

  /**
   * Opens the menu at (x, y) with `entries` (closing any open instance).
   * `align` decides which horizontal edge of the menu meets `x`.
   */
  show(x: number, y: number, entries: MenuEntry[], align: MenuAlign = "start"): void {
    if (entries.length === 0) return;
    state.x = x;
    state.y = y;
    state.align = align;
    state.entries = entries;
    state.open = true;
    overlayStack.open("context-menu", OverlayLayer.contextMenu);
  },

  /** Closes without running anything. */
  hide(): void {
    state.open = false;
    overlayStack.close("context-menu");
    state.entries = [];
  },

  /** Repositions the open menu (viewport clamping). */
  move(x: number, y: number): void {
    if (!state.open) return;
    state.x = x;
    state.y = y;
  },
};

/** Convenience for `oncontextmenu` handlers: opens and prevents default. */
export function showMenuAt(
  event: MouseEvent,
  entries: MenuEntry[],
): void {
  event.preventDefault();
  event.stopPropagation();
  contextMenu.show(event.clientX, event.clientY, entries);
}

/**
 * Convenience for anchor buttons (kebabs, split-button chevrons): opens the
 * menu below the element, aligned to its start (or end) edge; `above`
 * anchors to the top edge instead (bottom-of-screen toolbars).
 */
export function showMenuAtElement(
  anchor: Element,
  entries: MenuEntry[],
  opts: { align?: "start" | "end"; above?: boolean } = {},
): void {
  const align = opts.align ?? "start";
  const rect = anchor.getBoundingClientRect();
  contextMenu.show(align === "end" ? rect.right : rect.left, opts.above ? rect.top : rect.bottom, entries, align);
}
