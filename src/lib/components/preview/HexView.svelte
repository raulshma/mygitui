<!--
  HexView — a bounded byte range as offset / hex / ASCII rows, 16 bytes a
  row. Pure rendering of what it is given: the Fallback preview owns paging
  and "Load more". `marks` (parallel to `bytes`) highlights the bytes that
  differ from the other side in a hex compare.
-->
<script lang="ts">
  interface HexCell {
    hex: string;
    mark: boolean;
  }
  interface HexRow {
    offset: string;
    cells: HexCell[];
    ascii: string;
  }

  let {
    bytes,
    offset = 0,
    marks = null,
    label = "Hex view",
  }: {
    bytes: Uint8Array;
    /** Byte offset of `bytes[0]` in the whole content. */
    offset?: number;
    /** Byte-difference markers, parallel to `bytes` (1 = differs). */
    marks?: Uint8Array | null;
    label?: string;
  } = $props();

  const HEX = Array.from({ length: 256 }, (_, i) => i.toString(16).padStart(2, "0"));

  const rows = $derived.by(() => {
    const out: HexRow[] = [];
    for (let i = 0; i < bytes.length; i += 16) {
      const end = Math.min(i + 16, bytes.length);
      const cells: HexCell[] = [];
      let ascii = "";
      for (let j = i; j < end; j++) {
        const byte = bytes[j]!;
        cells.push({ hex: HEX[byte]!, mark: marks?.[j] === 1 });
        ascii += byte >= 0x20 && byte < 0x7f ? String.fromCharCode(byte) : "·";
      }
      out.push({ offset: (offset + i).toString(16).padStart(8, "0"), cells, ascii });
    }
    return out;
  });

  /** Hex columns as one string per row when nothing is marked (fewer nodes). */
  const plainRows = $derived.by(() => {
    if (marks !== null) return null;
    return rows.map((row) => row.cells.map((cell) => cell.hex).join(" "));
  });
</script>

<div class="hex grid grid-cols-[auto_1fr_auto] gap-x-4 overflow-x-auto font-mono text-ui-micro leading-[1.5] tabular-nums" role="table" aria-label={label}>
  {#each rows as row, i (row.offset)}
    <div class="contents" role="row">
      <span class="off select-all text-muted-foreground" role="cell">{row.offset}</span>
      <span class="whitespace-pre" role="cell">
        {#if plainRows !== null}
          {plainRows[i]}
        {:else}
          {#each row.cells as cell, j (j)}<span class={cell.mark ? "rounded-[2px] bg-[var(--diff-hl-bg)]" : ""}>{cell.hex}</span>{#if j < 15}&nbsp;{/if}{/each}
        {/if}
      </span>
      <span class="whitespace-pre text-muted-foreground" role="cell">{row.ascii}</span>
    </div>
  {/each}
</div>

<style>
  .hex,
  .hex * {
    user-select: text;
  }
</style>
