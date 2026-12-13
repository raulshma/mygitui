# T3 Code stock theme → mygitui default theme

Deep analysis of T3 Code's default (stock, no custom palette selected)
light/dark theme, cloned from `pingdotgg/t3code` @ `74a760e0`
(2026-12-13), and the mapping applied to mygitui's default theme so it
matches T3's 1:1 at the token level, with the accessibility floors this
app already documents kept intact.

Primary sources (in the clone):

- `apps/web/src/index.css` — the stock token sets (`:root` light block at
  line ~1218, `@variant dark` overrides at ~1295, the
  `[data-app-sidebar]` scope at ~1344), the font stacks (~186), scrollbar
  geometry/tokens (~99–166, 2005–2020), and the `--contrast-*` recomputation
  layer (~1700).
- `apps/web/index.html` — the pre-paint boot script (stored preference +
  `prefers-color-scheme` resolved before first paint; splash colors
  `#000000`/`#f5f5f5` dark, `#ffffff` light).
- `apps/web/src/hooks/useTheme.ts` — default preference is `"system"`
  (follow the OS), as is mygitui's existing `ThemePreference` default.
- `apps/web/src/appearanceFonts.ts` — `DEFAULT_SANS_FONT_STACK`,
  `DEFAULT_CODE_FONT_STACK`.
- `apps/web/src/components/ui/button.tsx`, `input.tsx`, `skeleton.tsx` —
  how T3 *consumes* the tokens (relevant where mygitui's shadcn-svelte
  components consume the same token names differently).

## T3 stock tokens (what "default" means there)

No `data-theme-id` palette is selected by default; the CSS in
`index.css` :root/.dark IS the default theme. Tailwind v4 palette values
resolved to the decimal oklch form mygitui uses:

| Token | Light (stock) | Dark (stock) |
|---|---|---|
| background | zinc-25 `oklch(0.992 0 0)` | `#000` |
| foreground | zinc-900 `oklch(0.21 0.006 285.885)` | neutral-100 `oklch(0.97 0 0)` |
| card / popover | white | `color-mix(neutral-950 97%, white)` = `#111111` |
| primary | `oklch(0.488 0.217 264)` | `oklch(0.571 0.21 264)` |
| primary-foreground | white | white |
| secondary / muted | zinc-50 | white 3% |
| secondary-fg / accent-fg | zinc-800 / zinc-900 | neutral-100 |
| muted-foreground | zinc-500 `oklch(0.552 0.016 285.938)` | neutral-400 `oklch(0.708 0 0)` |
| accent | zinc-100 | white 4% |
| error (= destructive) | red-500 | red-500 at 90% + 10% white |
| error-foreground (= destructive-fg) | red-700 | red-400 |
| border | zinc-200 | white 8% |
| input | zinc-300 | white 11% |
| ring | = primary | = primary |
| sidebar | zinc-50 | = card (#111) at :root; `#000` in the sidebar scope |
| radius | `0.5rem` | (inherited) |
| font-sans | `-apple-system, BlinkMacSystemFont, "Inter Variable", "Segoe UI", system-ui, sans-serif` | same |
| font-mono | `ui-monospace, "SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace` | same |
| scrollbar | 6px, thumb `rgb(217 217 217)`, hover `rgb(191 191 191)`, radius 3px | thumb white 36%, hover 45% |

Rendered (browser-verified via canvas rasterization in Chromium):
dark primary = `#346bf1`, light primary = `#1b4ed8`, dark error mix =
`#fb414a`, card mix = `#111111` exactly.

## Mapping applied to mygitui

Both token homes were updated together — the static sets in
`src/app.css` (which ARE the default theme when no appearance
customization is active) and the `neutral` entries in
`src/lib/theme/preset/themes.ts` (BASE_THEMES + THEMES copies, so the
composer emits identical values the moment any other appearance setting
changes). Verified byte-identical by composing the default config and
diffing against `app.css`, modulo the two composer-derived tokens.

Also changed, as part of "the default theme":

- **Fonts** — `--font-sans` and `--font-mono-static`/`--app-font-mono`
  now carry T3's stacks verbatim; the terminal panel font and the diff
  width probe (`textWidth.ts`, which must match DiffRow's font) aligned.
- **Radius** — the neutral preset radius was `0.625rem` while `app.css`
  shipped `0.5rem` (a latent jump when any appearance setting was
  touched); both are now T3's `0.5rem`.
- **Boot** — `index.html` gained T3-style pre-paint scheme resolution:
  the persisted `mygitui.theme` + `prefers-color-scheme` stamp
  `.dark`/`data-theme`/`color-scheme` before first paint, and the splash
  is scheme-aware (previously always dark `#0a0a0a`, so a light-mode
  launch flashed a black splash over a light app, and the OS-dark case
  painted light tokens until `initTheme()` ran at mount).
  `currentScheme()` now seeds from that stamp.
- **Native window** — `tauri.conf.json` `backgroundColor` and the popout
  `SPLASH_BACKGROUND` are now `#000000`. (The popout constant was
  `#141218`, disagreeing with the main window's `#0a0a0a` despite its
  "keep in sync" comment — a pre-existing mismatch, now fixed.)
  `main.ts` error-fallback colors follow.
- **Scrollbars** — 6px width, 3px radius, T3 thumb/hover values.
- **Skeleton** — all eight vendored style sheets now use
  `bg-muted-foreground/15` (T3's skeleton recipe) instead of `bg-muted`.
  With T3's 3%-white dark muted, `bg-muted` skeletons were nearly
  invisible (the pulse animates opacity on top of that).
- **Terminal frozen palettes** (`terminalThemes.svelte.ts`) re-derived
  from the new tokens (card `#111111` bg, `#f5f5f5` fg, primary cursor
  `#346bf1`/`#1b4ed8`, recomputed selection mixes, new destructive reds).
- **Graph lanes** need no change: they derive from `--primary` by hue
  rotation and now correctly seed from blue instead of near-black/white.

Not adopted (component treatments, not theme tokens): T3's glass
surfaces (`surface-glass`, backdrop blur), fractal-noise body grain,
inset-shadow button highlights, and its Base UI menu/popover shapes.
mygitui's vendored shadcn-svelte "nova" sheets and solid popover
surfaces stay; only the token system was matched.

## Deliberate deviations (where 1:1 would break this app)

1. **Dark `--input` stays `oklch(1 0 0 / 38%)`** (T3: 11%). The nova
   sheets use `--input` at full strength as the border of
   inputs/selects/checkboxes and as the unchecked switch track. At 11%
   white that edge measures 1.3:1 against card — below the WCAG 1.4.11
   3:1 interactive-edge floor this codebase already documents in
   `app.css` (§4.1). 38% measures 3.4:1 on `#000` and 3.6:1 on `#111`.
   T3 gets away with 11% because its Input layers a filled background,
   inset highlights, and a strong focus ring under the border.
2. **Destructive pair, both schemes.** T3's `--destructive-foreground`
   is its *error-foreground* — a text-on-background red (red-700/red-400)
   that reads 1.2–1.8:1 against its own fill. T3 never paints that pair
   (its destructive button hardcodes `text-white`). shadcn semantics —
   which every mygitui sheet and hand-rolled danger button follows —
   paint text *into* the fill and the fill *as* text on card. So:
   light fill is one step darker than T3's red-500
   (`oklch(0.55 0.24 27.325)`, white fg 5.2:1, fill-as-text 5.1:1 on
   zinc-25) and dark fill is T3's error mix with a near-black
   foreground (`oklch(0.145 0 0)`, 5.6:1; fill-as-text 5.4:1 on card).
   (This also fixes a latent bug: the old dark destructive paired a
   salmon fill with a near-white foreground at 2.65:1.)
3. **Dark `--primary-ink` is `oklch(0.5961 0.21 264)`**, not the raw
   primary. Raw blue as text measures 4.07:1 on card; the repo's
   contrast guardrail lightens it to 4.52:1. The static default mirrors
   the composer's repaired value exactly so ink does not shift when an
   unrelated appearance setting changes. (Light ink needs no repair:
   6.55:1 on zinc-25.)
4. **Dark card/popover are the single token `oklch(0.1776 0 0)`** rather
   than T3's `color-mix(...)` expression. It renders identically
   (`#111111`), and the single oklch form stays parseable by the
   runtime color readers that cannot handle `color-mix()` — the commit
   graph palette (`resolveColor` in `palette.ts`, which would otherwise
   fall back to the raw background) and the contrast guardrail parser.
5. **Kept as-is:** `--chart-*` gray ramp (T3 defines no chart defaults),
   `--app-added/deleted/modified/…` git-status colors (documented
   VSCode-style static semantics; T3's diff hues are Pierre-diffs
   plumbing, and its blue-gray "modified" icon would hurt folder-tree
   scannability), and `--syntax-*` (no T3 token counterpart; still
   passes ≥4.5:1 on the new surfaces).

One pre-existing pattern worth knowing: the nova sheets paint focus
rings at `ring-ring/50`. At 50% alpha the blue ring measures ~1.7:1 —
but every focusable also gets the app-global full-strength
`:focus-visible` outline in `--ring` (4.07:1 on card, 4.52:1 on black;
6.55:1+ in light), so focus visibility does not depend on the
50% ring. This predates the theme change (the old neutral ring was
weaker still).

Known marginal case: light `muted-foreground` (zinc-500) on `accent`
(zinc-100) measures 4.39:1. No mygitui surface paints muted text on an
accent fill (accent pairs with accent-foreground everywhere; the
guardrail's surface set for muted-foreground — background/card/popover/
muted — passes at ≥4.62:1), and zinc-500 is T3's verbatim value, so it
ships as-is.

## Contrast audit (repo's own `contrast.ts` math, default config)

Light: fg/bg 17.33 · primary-fg/primary 6.70 · primary-ink/card 6.70 ·
secondary pair 14.26 · accent pair 16.11 · destructive pair 5.22 ·
destructive-as-text/card 5.22 · muted-fg on bg/card/muted 4.72/4.83/4.62
(on accent 4.39, see above) · ring/bg non-text 6.55.

Dark: fg/bg 19.25 · primary-fg/primary 4.64 · primary-ink/card 4.52 ·
secondary pair 12.03 · accent pair 10.70 · destructive pair 5.61 ·
destructive-as-text/card 5.36 · muted-fg bg/card/muted/accent
8.10/7.28/5.06/4.50 · ring/card non-text 4.07 · input border 3.4:1 on
black, 3.6:1 on card (alpha-composited) · scrollbar thumb 3.13:1 on
black. (Alpha surfaces are scored by the guardrail's
luminance×alpha approximation; painted over black/card they composite
darker, so the real ratios for secondary/accent/muted pairs are higher.)

## Verification

- `npx vitest run src/lib/theme` — 106 passed (incl. a new composer
  test pinning the T3 neutral tokens and the derived ink/hover values).
- `npm test` — 3643 passed, 3 skipped.
- `npm run check` (svelte-check) — 0 errors/warnings.
- `npm run build` — succeeds.
- `npx playwright test e2e/theme.spec.ts` — pinned dark now resolves
  `oklch(0 0 0)` on a light OS; pinned light `oklch(0.992 0 0)` on a
  dark OS.
- Screenshots of the default overview in both schemes (Tauri-mocked
  dev server): dark is true-black with `#111` cards, hairline borders,
  and the blue primary; light is zinc-25 with white cards.

![Default dark theme](assets/t3-theme-default-dark.png)

![Default light theme](assets/t3-theme-default-light.png)

Command palette in the new dark default (popover surface, blue focus
ring, primary-ink group labels, selected-row wash):

![Dark command palette](assets/t3-theme-dark-palette.png)
