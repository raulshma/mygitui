<script lang="ts">
  /**
   * Custom tweakcn themes section for AppearanceDialog.
   *
   * Lets users import themes from tweakcn.com by share/editor/registry URL or
   * shadcn CLI command, or by pasting `:root` / `.dark` CSS from tweakcn's
   * Code tab. Saved themes render swatch previews for the active color scheme
   * and apply live via `appearance.applyCustomTheme()`.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Textarea } from "$lib/components/ui/textarea/index.js";
  import { toast } from "$lib/toast";
  import type { ColorScheme } from "$lib/theme";
  import { appearance } from "$lib/theme/appearance.svelte";
  import { tweakcnThemes } from "$lib/theme/tweakcn/store.svelte";
  import { fetchTweakcnTheme } from "$lib/theme/tweakcn/registry";
  import { parseTweakcnCss } from "$lib/theme/tweakcn/parseCss";
  import type { CustomTheme } from "$lib/theme/tweakcn/types";

  let { scheme }: { scheme: ColorScheme } = $props();

  let urlInput = $state("");
  let importingUrl = $state(false);

  let showCssImport = $state(false);
  let cssName = $state("");
  let cssInput = $state("");

  let savedThemes = $derived(tweakcnThemes.themes);
  let activeId = $derived(appearance.activeCustomThemeId);
  let cssPreview = $derived(cssInput.trim() ? parseTweakcnCss(cssInput) : null);

  function openTweakcnEditor(): void {
    const url = "https://tweakcn.com/editor/theme";
    void import("@tauri-apps/plugin-opener")
      .then(({ openUrl }) => openUrl(url))
      .catch(() => {
        if (typeof window !== "undefined") window.open(url, "_blank", "noopener,noreferrer");
      });
  }

  async function importFromUrl(): Promise<void> {
    const raw = urlInput.trim();
    if (!raw || importingUrl) return;
    importingUrl = true;
    try {
      const theme = await fetchTweakcnTheme(raw);
      appearance.applyCustomTheme(theme);
      urlInput = "";
      toast(`Applied "${theme.name}"`, { kind: "success" });
    } catch (err) {
      const message = err instanceof Error ? err.message : "Could not import tweakcn theme";
      toast(message, { kind: "error" });
    } finally {
      importingUrl = false;
    }
  }

  function importFromCss(): void {
    const parsed = parseTweakcnCss(cssInput);
    if (!parsed) {
      toast("No valid :root or .dark CSS theme variables found", { kind: "error" });
      return;
    }
    const name = cssName.trim() || `Custom Theme ${savedThemes.length + 1}`;
    const slug =
      name
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, "-")
        .replace(/^-|-$/g, "") || "theme";
    const theme: CustomTheme = {
      id: `css:${slug}-${Date.now().toString(36)}`,
      name,
      source: "css",
      light: parsed.light,
      dark: parsed.dark,
      ...(parsed.radius ? { radius: parsed.radius } : {}),
      ...(parsed.fontSans ? { fontSans: parsed.fontSans } : {}),
      createdAt: Date.now(),
    };
    appearance.applyCustomTheme(theme);
    cssName = "";
    cssInput = "";
    showCssImport = false;
    toast(`Applied "${theme.name}"`, { kind: "success" });
  }

  function swatchesFor(theme: Pick<CustomTheme, "light" | "dark">): string[] {
    const vars = theme[scheme];
    return [vars.background, vars.card, vars.primary, vars.accent].filter(
      (v): v is string => typeof v === "string" && v.length > 0,
    );
  }
</script>

<section class="flex flex-col gap-2.5">
  <div class="flex items-center justify-between gap-2">
    <div>
      <h3 class="text-sm font-medium">tweakcn Themes</h3>
      <p class="text-xs text-muted-foreground">
        Import a theme URL, shadcn CLI command, or CSS from tweakcn.com.
      </p>
    </div>
    <Button variant="outline" size="sm" onclick={openTweakcnEditor}>
      Open tweakcn
    </Button>
  </div>

  <!-- URL / CLI import -->
  <div class="flex items-center gap-2">
    <Input
      bind:value={urlInput}
      placeholder="https://tweakcn.com/editor/theme?theme=catppuccin or npx shadcn@latest add ..."
      aria-label="tweakcn theme URL or shadcn command"
      disabled={importingUrl}
      onkeydown={(e) => {
        if (e.key === "Enter") {
          e.preventDefault();
          void importFromUrl();
        }
      }}
    />
    <Button
      size="sm"
      disabled={importingUrl || !urlInput.trim()}
      onclick={() => void importFromUrl()}
    >
      {importingUrl ? "Importing…" : "Import"}
    </Button>
    <Button
      variant="outline"
      size="sm"
      onclick={() => (showCssImport = !showCssImport)}
    >
      {showCssImport ? "Hide CSS" : "Paste CSS"}
    </Button>
  </div>

  <!-- Collapsible CSS paste import -->
  {#if showCssImport}
    <div class="flex flex-col gap-2 rounded-md border border-border bg-muted/30 p-3">
      <Input
        bind:value={cssName}
        placeholder="Theme name (optional)"
        aria-label="Custom theme name"
      />
      <Textarea
        bind:value={cssInput}
        rows={5}
        class="font-mono text-xs"
        placeholder=":root &#123; --background: oklch(1 0 0); --primary: ...; &#125; .dark &#123; ... &#125;"
        aria-label="tweakcn CSS variables"
      />
      <div class="flex items-center justify-between gap-2">
        <div class="flex items-center gap-1.5 text-xs text-muted-foreground">
          {#if cssPreview}
            <span class="flex items-center gap-1">
              {#each swatchesFor(cssPreview) as color}
                <span
                  class="size-3.5 rounded-full border border-border"
                  style:background={color}
                ></span>
              {/each}
            </span>
            <span>{Object.keys(cssPreview.light).length} tokens detected</span>
          {:else if cssInput.trim()}
            <span class="text-destructive">No valid theme tokens detected</span>
          {:else}
            <span>Paste from tweakcn's Code tab (Tailwind v3 or v4)</span>
          {/if}
        </div>
        <Button size="sm" disabled={!cssPreview} onclick={importFromCss}>
          Apply CSS
        </Button>
      </div>
    </div>
  {/if}

  <!-- Saved custom themes -->
  {#if savedThemes.length > 0}
    <div class="flex flex-wrap items-center gap-2">
      {#each savedThemes as theme (theme.id)}
        {@const isActive = activeId === theme.id}
        <div
          class="flex items-center gap-1.5 rounded-md border px-2.5 py-1.5 text-xs transition-colors {isActive
            ? 'border-primary bg-primary/10 text-foreground'
            : 'border-border bg-card text-foreground hover:bg-accent/50'}"
        >
          <button
            type="button"
            class="flex items-center gap-2 text-left"
            onclick={() => appearance.selectCustomTheme(theme.id)}
          >
            <span class="flex items-center -space-x-1">
              {#each swatchesFor(theme) as color}
                <span
                  class="size-3.5 rounded-full border border-border"
                  style:background={color}
                ></span>
              {/each}
            </span>
            <span class="font-medium">{theme.name}</span>
          </button>
          <button
            type="button"
            class="ml-1 rounded px-1 text-muted-foreground hover:bg-destructive/15 hover:text-destructive"
            aria-label="Remove {theme.name}"
            title="Remove theme"
            onclick={() => appearance.removeCustomTheme(theme.id)}
          >
            ×
          </button>
        </div>
      {/each}

      {#if activeId !== null}
        <Button variant="ghost" size="sm" onclick={() => appearance.clearCustomTheme()}>
          Use built-in colors
        </Button>
      {/if}
    </div>
  {/if}
</section>
