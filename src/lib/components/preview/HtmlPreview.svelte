<!--
  HtmlPreview — one HTML document rendered in a sandboxed iframe, the
  rendered half of the HTML source/preview affordance (File workspace
  editor and the diff viewer's HtmlDiffCompare).

  Isolation, not sanitisation (ADR 0020 kept intact): repo content is
  untrusted, so the document loads with `sandbox=""` — no scripts, no
  same-origin access (the app origin holds Tauri IPC and localStorage),
  no top navigation, no popups. Because srcdoc documents inherit the
  app CSP, authored inline `<style>` applies and `https:` images load;
  relative asset URLs (`./app.css`) cannot resolve in a srcdoc
  document — they stay broken by design (no app-origin fetches).
-->
<script lang="ts">
  let {
    html,
    label = "HTML preview",
    class: klass = "",
  }: {
    /** The full HTML text to render (already loaded/decoded upstream). */
    html: string;
    /** Accessible name of the frame (usually the file path or side). */
    label?: string;
    /** Extra classes for the frame element itself (background, sizing). */
    class?: string;
  } = $props();
</script>

<iframe
  sandbox=""
  srcdoc={html}
  title={label}
  class="w-full h-full border-0 bg-white {klass}"
  data-testid="html-preview-frame"
></iframe>
