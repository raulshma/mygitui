/**
 * Phone shell navigation (`src/lib/layout/device.svelte.ts` decides when
 * it is active).
 *
 * Three bottom-bar destinations — Home, Machines, Settings — each a
 * root: switching between them never builds history, and Back on a root
 * leaves the app (the Android contract). A destination can push a
 * full-screen detail over itself (a Host's or an SSH machine's detail,
 * the folder picker); those form the only back stack, and switching
 * destinations clears it, as switching bottom-bar tabs does everywhere.
 *
 * The open repository is not a destination: it is a detail screen over
 * whichever destination it was opened from. Whether it is showing is
 * read from the tab and Overview stores rather than stored here
 * (`tabStore.showRecentRepos()` leaves it, opening a tab enters it), so
 * the desktop paths that move between them — deep links, Follow-device,
 * session restore — move the phone shell too.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles here.
 */

export type PhoneTab = "home" | "machines" | "settings";

/**
 * A full-screen detail pushed over a destination; Back pops it. A
 * Settings section is one too (two-level settings: the list, then a
 * section), so system Back returns to the list like every other detail.
 */
export type PhoneScreen =
  | { kind: "host-detail"; hostId: string }
  | { kind: "device-detail"; deviceId: string }
  | { kind: "open-folder"; hostId?: string }
  | { kind: "settings-section"; section: string };

/** The bottom bar, in display order. */
export const PHONE_TABS: readonly { id: PhoneTab; label: string; icon: string }[] = [
  { id: "home", label: "Home", icon: "home-rounded" },
  { id: "machines", label: "Machines", icon: "devices" },
  { id: "settings", label: "Settings", icon: "tune" },
];

const state = $state<{ tab: PhoneTab; stack: PhoneScreen[] }>({
  tab: "home",
  stack: [],
});

/** True when two screens are the same destination (a re-push is a no-op). */
export function sameScreen(a: PhoneScreen, b: PhoneScreen): boolean {
  return a.kind === b.kind && JSON.stringify(a) === JSON.stringify(b);
}

export const phoneNav = {
  /** The selected bottom-bar destination. */
  get tab(): PhoneTab {
    return state.tab;
  },
  /** The detail screens over the destination, bottom first. */
  get stack(): readonly PhoneScreen[] {
    return state.stack;
  },
  /** The showing detail, or `null` when the destination's root shows. */
  get top(): PhoneScreen | null {
    return state.stack[state.stack.length - 1] ?? null;
  },
  /** True when a pushed detail (not the root) is showing. */
  get inDetail(): boolean {
    return state.stack.length > 0;
  },

  /** Selects a bottom-bar destination and discards its detail stack. */
  setTab(tab: PhoneTab): void {
    state.tab = tab;
    state.stack = [];
  },

  /** Pushes a detail over the current destination (idempotent for the top). */
  push(screen: PhoneScreen): void {
    const top = state.stack[state.stack.length - 1];
    if (top !== undefined && sameScreen(top, screen)) return;
    state.stack = [...state.stack, screen];
  },

  /** Pops the showing detail; false when the root was already showing. */
  pop(): boolean {
    if (state.stack.length === 0) return false;
    state.stack = state.stack.slice(0, -1);
    return true;
  },

  /** Discards every pushed detail (leaving the destination, mainly). */
  clear(): void {
    state.stack = [];
  },
};
