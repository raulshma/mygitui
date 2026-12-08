/**
 * Pure markdown diff model — parses old & new markdown documents into top-level
 * blocks, diffs them (LCS + similarity pairing), and builds sanitized HTML items
 * for both Unified (inline rich diff with word-level prose diff) and Split
 * (block-aligned side-by-side) modes, with collapsible unchanged sections.
 *
 * Only imported lazily inside the MarkdownDiffCompare chunk so markdown-it and
 * DOMPurify never enter the main diff bundle.
 */

import {
  escapeHtml,
  parseMarkdownTokens,
  renderMarkdownTokens,
  sanitizeMarkdownHtml,
  type MdFence,
  type MdToken,
} from "$lib/components/files/markdownModel";

export type MdBlockKind =
  | "heading"
  | "paragraph"
  | "list"
  | "blockquote"
  | "fence"
  | "code_block"
  | "table"
  | "hr"
  | "html_block"
  | "other";

export interface MdBlock {
  kind: MdBlockKind;
  /** Opening tag (e.g. "h2", "p", "ul", "ol"). */
  tag: string;
  /** Exact raw markdown source lines for this block. */
  raw: string;
  /** Normalized plain text for similarity matching. */
  plain: string;
  /** Token slice for this top-level block. */
  tokens: MdToken[];
}

export type UnifiedDiffItem =
  | {
      kind: "block";
      status: "equal" | "added" | "deleted" | "modified";
      html: string;
    }
  | {
      kind: "collapsed";
      id: number;
      count: number;
      html: string;
    };

export type SplitDiffItem =
  | {
      kind: "pair";
      status: "equal" | "added" | "deleted" | "modified";
      leftHtml: string | null;
      rightHtml: string | null;
    }
  | {
      kind: "collapsed";
      id: number;
      count: number;
      html: string;
    };

export interface MarkdownDiffResult {
  unified: UnifiedDiffItem[];
  split: SplitDiffItem[];
  fences: MdFence[];
  hasChanges: boolean;
  stats: {
    added: number;
    deleted: number;
    modified: number;
  };
}

const CONTEXT_BLOCKS = 2;
const MIN_COLLAPSE_RUN = 5;
const MAX_LCS_CELLS = 250_000;

// -- block extraction --------------------------------------------------------

function blockKindFromToken(token: MdToken): MdBlockKind {
  switch (token.type) {
    case "heading_open":
      return "heading";
    case "paragraph_open":
      return "paragraph";
    case "bullet_list_open":
    case "ordered_list_open":
      return "list";
    case "blockquote_open":
      return "blockquote";
    case "fence":
      return "fence";
    case "code_block":
      return "code_block";
    case "table_open":
      return "table";
    case "hr":
      return "hr";
    case "html_block":
      return "html_block";
    default:
      return "other";
  }
}

function extractPlainText(tokens: MdToken[]): string {
  const parts: string[] = [];
  for (const t of tokens) {
    if (t.type === "inline" && t.children) {
      for (const c of t.children) {
        if (c.type === "text" || c.type === "code_inline") {
          parts.push(c.content);
        } else if (c.type === "softbreak" || c.type === "hardbreak") {
          parts.push(" ");
        }
      }
    } else if (t.type === "fence" || t.type === "code_block") {
      parts.push(t.content);
    }
  }
  return parts.join(" ").replace(/\s+/g, " ").trim();
}

export function extractBlocks(source: string): MdBlock[] {
  if (!source) return [];
  const lines = source.split(/\r?\n/);
  const tokens = parseMarkdownTokens(source);
  const blocks: MdBlock[] = [];

  let i = 0;
  while (i < tokens.length) {
    const start = tokens[i];
    if (start.nesting === 1) {
      const startLevel = start.level;
      let j = i + 1;
      while (j < tokens.length) {
        if (tokens[j].nesting === -1 && tokens[j].level === startLevel) {
          j++;
          break;
        }
        j++;
      }
      const slice = tokens.slice(i, j);
      const map = start.map;
      const raw = map
        ? lines.slice(map[0], map[1]).join("\n")
        : slice.map((t) => t.content).join("\n");
      blocks.push({
        kind: blockKindFromToken(start),
        tag: start.tag,
        raw,
        plain: extractPlainText(slice),
        tokens: slice,
      });
      i = j;
    } else {
      const slice = [start];
      const map = start.map;
      const raw = map ? lines.slice(map[0], map[1]).join("\n") : start.content;
      blocks.push({
        kind: blockKindFromToken(start),
        tag: start.tag,
        raw,
        plain: extractPlainText(slice),
        tokens: slice,
      });
      i++;
    }
  }

  return blocks;
}

// -- LCS diffing -------------------------------------------------------------

type DiffOp<T> =
  | { kind: "equal"; oldItem: T; newItem: T }
  | { kind: "delete"; oldItem: T }
  | { kind: "insert"; newItem: T };

function lcsDiff<T>(
  oldItems: readonly T[],
  newItems: readonly T[],
  equals: (a: T, b: T) => boolean,
): DiffOp<T>[] {
  const n = oldItems.length;
  const m = newItems.length;
  if (n === 0) return newItems.map((newItem) => ({ kind: "insert", newItem }));
  if (m === 0) return oldItems.map((oldItem) => ({ kind: "delete", oldItem }));

  // Trim common prefix & suffix first to shrink the DP table.
  let prefix = 0;
  while (prefix < n && prefix < m && equals(oldItems[prefix], newItems[prefix])) {
    prefix++;
  }
  let suffix = 0;
  while (
    suffix < n - prefix &&
    suffix < m - prefix &&
    equals(oldItems[n - 1 - suffix], newItems[m - 1 - suffix])
  ) {
    suffix++;
  }

  const out: DiffOp<T>[] = [];
  for (let i = 0; i < prefix; i++) {
    out.push({ kind: "equal", oldItem: oldItems[i], newItem: newItems[i] });
  }

  const midN = n - prefix - suffix;
  const midM = m - prefix - suffix;

  if (midN === 0) {
    for (let j = 0; j < midM; j++) {
      out.push({ kind: "insert", newItem: newItems[prefix + j] });
    }
  } else if (midM === 0) {
    for (let i = 0; i < midN; i++) {
      out.push({ kind: "delete", oldItem: oldItems[prefix + i] });
    }
  } else if (midN * midM > MAX_LCS_CELLS) {
    // Safety fallback for huge documents: emit all deletes then inserts.
    for (let i = 0; i < midN; i++) {
      out.push({ kind: "delete", oldItem: oldItems[prefix + i] });
    }
    for (let j = 0; j < midM; j++) {
      out.push({ kind: "insert", newItem: newItems[prefix + j] });
    }
  } else {
    const dp = new Int32Array((midN + 1) * (midM + 1));
    const stride = midM + 1;
    for (let i = midN - 1; i >= 0; i--) {
      for (let j = midM - 1; j >= 0; j--) {
        if (equals(oldItems[prefix + i], newItems[prefix + j])) {
          dp[i * stride + j] = dp[(i + 1) * stride + (j + 1)] + 1;
        } else {
          const down = dp[(i + 1) * stride + j];
          const right = dp[i * stride + (j + 1)];
          dp[i * stride + j] = down >= right ? down : right;
        }
      }
    }

    let i = 0;
    let j = 0;
    while (i < midN && j < midM) {
      if (equals(oldItems[prefix + i], newItems[prefix + j])) {
        out.push({
          kind: "equal",
          oldItem: oldItems[prefix + i],
          newItem: newItems[prefix + j],
        });
        i++;
        j++;
      } else if (dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)]) {
        out.push({ kind: "delete", oldItem: oldItems[prefix + i] });
        i++;
      } else {
        out.push({ kind: "insert", newItem: newItems[prefix + j] });
        j++;
      }
    }
    while (i < midN) {
      out.push({ kind: "delete", oldItem: oldItems[prefix + i] });
      i++;
    }
    while (j < midM) {
      out.push({ kind: "insert", newItem: newItems[prefix + j] });
      j++;
    }
  }

  for (let k = 0; k < suffix; k++) {
    out.push({
      kind: "equal",
      oldItem: oldItems[n - suffix + k],
      newItem: newItems[m - suffix + k],
    });
  }

  return out;
}

// -- block pairing inside change hunks ---------------------------------------

type PairedEntry =
  | { kind: "equal"; block: MdBlock }
  | { kind: "delete"; block: MdBlock }
  | { kind: "insert"; block: MdBlock }
  | { kind: "modify"; oldBlock: MdBlock; newBlock: MdBlock };

function wordSet(text: string): Set<string> {
  const words = text.toLowerCase().match(/[\p{L}\p{N}_]+/gu);
  return new Set(words ?? []);
}

function similarity(a: MdBlock, b: MdBlock): number {
  if (a.kind !== b.kind) return 0;
  if (a.kind === "heading" && a.tag !== b.tag) return 0.1;
  const setA = wordSet(a.plain);
  const setB = wordSet(b.plain);
  if (setA.size === 0 && setB.size === 0) return 1;
  if (setA.size === 0 || setB.size === 0) return 0;
  let overlap = 0;
  for (const w of setA) {
    if (setB.has(w)) overlap++;
  }
  return (2 * overlap) / (setA.size + setB.size);
}

function pairChangeHunk(
  deleted: MdBlock[],
  added: MdBlock[],
): PairedEntry[] {
  if (deleted.length === 0) return added.map((block) => ({ kind: "insert", block }));
  if (added.length === 0) return deleted.map((block) => ({ kind: "delete", block }));

  // Match each deleted block to the best compatible added block in order.
  const matchedNew = new Map<number, number>(); // oldIdx -> newIdx
  let minNewIdx = 0;

  for (let oi = 0; oi < deleted.length; oi++) {
    let bestIdx = -1;
    let bestScore = 0.25;
    for (let ni = minNewIdx; ni < added.length; ni++) {
      const score = similarity(deleted[oi], added[ni]);
      if (score >= bestScore) {
        bestScore = score;
        bestIdx = ni;
      }
    }
    if (bestIdx !== -1) {
      matchedNew.set(oi, bestIdx);
      minNewIdx = bestIdx + 1;
    }
  }

  const out: PairedEntry[] = [];
  let ni = 0;
  for (let oi = 0; oi < deleted.length; oi++) {
    const match = matchedNew.get(oi);
    if (match === undefined) {
      out.push({ kind: "delete", block: deleted[oi] });
      continue;
    }
    while (ni < match) {
      out.push({ kind: "insert", block: added[ni] });
      ni++;
    }
    out.push({ kind: "modify", oldBlock: deleted[oi], newBlock: added[match] });
    ni = match + 1;
  }
  while (ni < added.length) {
    out.push({ kind: "insert", block: added[ni] });
    ni++;
  }
  return out;
}

// -- inline word-level diff --------------------------------------------------

interface InlineAtom {
  /** Word or whitespace chunk. */
  key: string;
  /** Rendered HTML fragment (with inline formatting like <strong>, <code>, <a>). */
  html: string;
}

function inlineTokensToAtoms(children: readonly MdToken[]): InlineAtom[] {
  const atoms: InlineAtom[] = [];
  const openTags: string[] = [];
  const closeTags: string[] = [];

  const wrapWithActive = (innerHtml: string): string => {
    if (openTags.length === 0) return innerHtml;
    return openTags.join("") + innerHtml + closeTags.slice().reverse().join("");
  };

  for (const tok of children) {
    if (tok.nesting === 1) {
      if (tok.type === "link_open") {
        const href = String(tok.attrGet("href") ?? "");
        openTags.push(`<a href="${escapeHtml(href)}">`);
        closeTags.push("</a>");
      } else if (tok.tag) {
        openTags.push(`<${tok.tag}>`);
        closeTags.push(`</${tok.tag}>`);
      }
    } else if (tok.nesting === -1) {
      openTags.pop();
      closeTags.pop();
    } else if (tok.type === "text") {
      // Split into alternating non-whitespace and whitespace tokens.
      const parts = tok.content.match(/\S+|\s+/g);
      if (parts) {
        for (const p of parts) {
          atoms.push({
            key: p,
            html: /^\s+$/.test(p) ? " " : wrapWithActive(escapeHtml(p)),
          });
        }
      }
    } else if (tok.type === "code_inline") {
      atoms.push({
        key: "`" + tok.content + "`",
        html: wrapWithActive(`<code>${escapeHtml(tok.content)}</code>`),
      });
    } else if (tok.type === "softbreak") {
      atoms.push({ key: " ", html: " " });
    } else if (tok.type === "hardbreak") {
      atoms.push({ key: "\n", html: "<br>" });
    } else if (tok.type === "image") {
      const src = String(tok.attrGet("src") ?? "");
      const alt = tok.content ?? "";
      atoms.push({
        key: `![${alt}](${src})`,
        html: `<img src="${escapeHtml(src)}" alt="${escapeHtml(alt)}">`,
      });
    } else if (tok.type === "html_inline") {
      atoms.push({ key: tok.content, html: tok.content });
    }
  }

  return atoms;
}

function renderInlineWordDiffHtml(
  oldInline: MdToken,
  newInline: MdToken,
): string {
  const oldAtoms = inlineTokensToAtoms(oldInline.children ?? []);
  const newAtoms = inlineTokensToAtoms(newInline.children ?? []);
  const ops = lcsDiff(oldAtoms, newAtoms, (a, b) => a.key === b.key);

  const chunks: string[] = [];
  let i = 0;
  while (i < ops.length) {
    const op = ops[i];
    if (op.kind === "equal") {
      chunks.push(op.newItem.html);
      i++;
      continue;
    }
    // Group adjacent deletes and inserts so <del>...</del><ins>...</ins> stay clean.
    const dels: string[] = [];
    const ins: string[] = [];
    while (i < ops.length && ops[i].kind !== "equal") {
      const cur = ops[i];
      if (cur.kind === "delete") dels.push(cur.oldItem.html);
      else if (cur.kind === "insert") ins.push(cur.newItem.html);
      i++;
    }
    if (dels.length > 0) {
      chunks.push(`<del class="md-diff-del">${dels.join("")}</del>`);
    }
    if (ins.length > 0) {
      chunks.push(`<ins class="md-diff-ins">${ins.join("")}</ins>`);
    }
  }

  return chunks.join("");
}

function findSingleInline(tokens: readonly MdToken[]): MdToken | null {
  let found: MdToken | null = null;
  for (const t of tokens) {
    if (t.type === "inline") {
      if (found) return null;
      found = t;
    }
  }
  return found;
}

// -- list item diffing -------------------------------------------------------

interface ListItemSlice {
  plain: string;
  tokens: MdToken[];
  inline: MdToken | null;
}

function extractListItems(listTokens: readonly MdToken[]): ListItemSlice[] | null {
  // Only inline-diff simple flat lists (one inline per list_item).
  const items: ListItemSlice[] = [];
  let i = 1; // skip outer ul/ol open
  while (i < listTokens.length - 1) {
    const tok = listTokens[i];
    if (tok.type !== "list_item_open") return null;
    const level = tok.level;
    let j = i + 1;
    while (j < listTokens.length - 1) {
      if (listTokens[j].type === "list_item_close" && listTokens[j].level === level) {
        j++;
        break;
      }
      j++;
    }
    const slice = listTokens.slice(i, j);
    // Bail to stacked diff if item contains nested lists/fences/blockquotes.
    const hasNestedBlock = slice.some(
      (t, idx) =>
        idx > 0 &&
        idx < slice.length - 1 &&
        (t.type === "bullet_list_open" ||
          t.type === "ordered_list_open" ||
          t.type === "fence" ||
          t.type === "blockquote_open" ||
          t.type === "table_open"),
    );
    if (hasNestedBlock) return null;
    items.push({
      plain: extractPlainText(slice),
      tokens: slice,
      inline: findSingleInline(slice),
    });
    i = j;
  }
  return items;
}

function renderListDiffHtml(
  oldBlock: MdBlock,
  newBlock: MdBlock,
  fences: MdFence[],
): string | null {
  if (oldBlock.tag !== newBlock.tag) return null;
  const oldItems = extractListItems(oldBlock.tokens);
  const newItems = extractListItems(newBlock.tokens);
  if (!oldItems || !newItems) return null;

  const ops = lcsDiff(oldItems, newItems, (a, b) => a.plain === b.plain);
  const liHtmls: string[] = [];

  let i = 0;
  while (i < ops.length) {
    const op = ops[i];
    if (op.kind === "equal") {
      const rendered = renderMarkdownTokens(op.newItem.tokens, fences.length);
      fences.push(...rendered.fences);
      liHtmls.push(rendered.html);
      i++;
      continue;
    }
    // Pair adjacent delete + insert list items for inline word diff.
    const dels: ListItemSlice[] = [];
    const ins: ListItemSlice[] = [];
    while (i < ops.length && ops[i].kind !== "equal") {
      const cur = ops[i];
      if (cur.kind === "delete") dels.push(cur.oldItem);
      else if (cur.kind === "insert") ins.push(cur.newItem);
      i++;
    }
    const pairCount = Math.min(dels.length, ins.length);
    for (let k = 0; k < pairCount; k++) {
      const o = dels[k];
      const n = ins[k];
      if (o.inline && n.inline) {
        const inner = renderInlineWordDiffHtml(o.inline, n.inline);
        liHtmls.push(`<li class="md-diff-li-mod">${inner}</li>`);
      } else {
        const ro = renderMarkdownTokens(o.tokens, fences.length);
        fences.push(...ro.fences);
        const rn = renderMarkdownTokens(n.tokens, fences.length);
        fences.push(...rn.fences);
        liHtmls.push(
          ro.html.replace("<li>", '<li class="md-diff-li-del">'),
          rn.html.replace("<li>", '<li class="md-diff-li-ins">'),
        );
      }
    }
    for (let k = pairCount; k < dels.length; k++) {
      const ro = renderMarkdownTokens(dels[k].tokens, fences.length);
      fences.push(...ro.fences);
      liHtmls.push(ro.html.replace("<li>", '<li class="md-diff-li-del">'));
    }
    for (let k = pairCount; k < ins.length; k++) {
      const rn = renderMarkdownTokens(ins[k].tokens, fences.length);
      fences.push(...rn.fences);
      liHtmls.push(rn.html.replace("<li>", '<li class="md-diff-li-ins">'));
    }
  }

  const tag = newBlock.tag === "ol" ? "ol" : "ul";
  return sanitizeMarkdownHtml(`<${tag}>${liHtmls.join("")}</${tag}>`);
}

// -- main entry point --------------------------------------------------------

function renderSanitizedBlock(block: MdBlock, fences: MdFence[]): string {
  const { html, fences: blockFences } = renderMarkdownTokens(
    block.tokens,
    fences.length,
  );
  fences.push(...blockFences);
  return sanitizeMarkdownHtml(html);
}

export function buildMarkdownDiff(
  oldSource: string,
  newSource: string,
): MarkdownDiffResult {
  const oldBlocks = extractBlocks(oldSource);
  const newBlocks = extractBlocks(newSource);
  const rawOps = lcsDiff(oldBlocks, newBlocks, (a, b) => a.raw === b.raw);

  // Pair deleted & added blocks inside each change hunk.
  const entries: PairedEntry[] = [];
  let idx = 0;
  while (idx < rawOps.length) {
    const op = rawOps[idx];
    if (op.kind === "equal") {
      entries.push({ kind: "equal", block: op.newItem });
      idx++;
      continue;
    }
    const deleted: MdBlock[] = [];
    const added: MdBlock[] = [];
    while (idx < rawOps.length && rawOps[idx].kind !== "equal") {
      const cur = rawOps[idx];
      if (cur.kind === "delete") deleted.push(cur.oldItem);
      else if (cur.kind === "insert") added.push(cur.newItem);
      idx++;
    }
    entries.push(...pairChangeHunk(deleted, added));
  }

  const stats = { added: 0, deleted: 0, modified: 0 };
  for (const e of entries) {
    if (e.kind === "insert") stats.added++;
    else if (e.kind === "delete") stats.deleted++;
    else if (e.kind === "modify") stats.modified++;
  }
  const hasChanges = stats.added > 0 || stats.deleted > 0 || stats.modified > 0;

  const fences: MdFence[] = [];
  const unified: UnifiedDiffItem[] = [];
  const split: SplitDiffItem[] = [];
  let collapseId = 0;

  let ei = 0;
  while (ei < entries.length) {
    const entry = entries[ei];
    if (entry.kind === "equal") {
      const runStart = ei;
      while (ei < entries.length && entries[ei].kind === "equal") {
        ei++;
      }
      const run = entries.slice(runStart, ei) as Array<{
        kind: "equal";
        block: MdBlock;
      }>;
      const hasBefore = runStart > 0;
      const hasAfter = ei < entries.length;
      const shouldCollapse =
        hasChanges &&
        run.length >= MIN_COLLAPSE_RUN + (hasBefore ? CONTEXT_BLOCKS : 0) + (hasAfter ? CONTEXT_BLOCKS : 0);

      if (!shouldCollapse) {
        for (const r of run) {
          const html = renderSanitizedBlock(r.block, fences);
          unified.push({ kind: "block", status: "equal", html });
          split.push({
            kind: "pair",
            status: "equal",
            leftHtml: html,
            rightHtml: html,
          });
        }
      } else {
        const lead = hasBefore ? CONTEXT_BLOCKS : 0;
        const trail = hasAfter ? CONTEXT_BLOCKS : 0;
        for (let k = 0; k < lead; k++) {
          const html = renderSanitizedBlock(run[k].block, fences);
          unified.push({ kind: "block", status: "equal", html });
          split.push({
            kind: "pair",
            status: "equal",
            leftHtml: html,
            rightHtml: html,
          });
        }
        const mid = run.slice(lead, run.length - trail);
        const midHtmls: string[] = [];
        for (const m of mid) {
          midHtmls.push(renderSanitizedBlock(m.block, fences));
        }
        const collapsedHtml = midHtmls.join("");
        const id = collapseId++;
        unified.push({
          kind: "collapsed",
          id,
          count: mid.length,
          html: collapsedHtml,
        });
        split.push({
          kind: "collapsed",
          id,
          count: mid.length,
          html: collapsedHtml,
        });
        for (let k = run.length - trail; k < run.length; k++) {
          const html = renderSanitizedBlock(run[k].block, fences);
          unified.push({ kind: "block", status: "equal", html });
          split.push({
            kind: "pair",
            status: "equal",
            leftHtml: html,
            rightHtml: html,
          });
        }
      }
      continue;
    }

    if (entry.kind === "delete") {
      const html = renderSanitizedBlock(entry.block, fences);
      unified.push({ kind: "block", status: "deleted", html });
      split.push({
        kind: "pair",
        status: "deleted",
        leftHtml: html,
        rightHtml: null,
      });
    } else if (entry.kind === "insert") {
      const html = renderSanitizedBlock(entry.block, fences);
      unified.push({ kind: "block", status: "added", html });
      split.push({
        kind: "pair",
        status: "added",
        leftHtml: null,
        rightHtml: html,
      });
    } else {
      // Modified pair: Split gets left/right aligned; Unified gets inline word diff when applicable.
      const leftHtml = renderSanitizedBlock(entry.oldBlock, fences);
      const rightHtml = renderSanitizedBlock(entry.newBlock, fences);
      split.push({
        kind: "pair",
        status: "modified",
        leftHtml,
        rightHtml,
      });

      const { oldBlock, newBlock } = entry;
      if (
        (oldBlock.kind === "paragraph" || oldBlock.kind === "heading") &&
        oldBlock.kind === newBlock.kind &&
        oldBlock.tag === newBlock.tag
      ) {
        const oldInline = findSingleInline(oldBlock.tokens);
        const newInline = findSingleInline(newBlock.tokens);
        if (oldInline && newInline) {
          const inner = renderInlineWordDiffHtml(oldInline, newInline);
          const tag = newBlock.tag || "p";
          unified.push({
            kind: "block",
            status: "modified",
            html: sanitizeMarkdownHtml(`<${tag}>${inner}</${tag}>`),
          });
          ei++;
          continue;
        }
      } else if (oldBlock.kind === "list" && newBlock.kind === "list") {
        const listHtml = renderListDiffHtml(oldBlock, newBlock, fences);
        if (listHtml) {
          unified.push({
            kind: "block",
            status: "modified",
            html: listHtml,
          });
          ei++;
          continue;
        }
      }

      // Fallback for fences, tables, blockquotes, mismatched headings, complex lists:
      unified.push({ kind: "block", status: "deleted", html: leftHtml });
      unified.push({ kind: "block", status: "added", html: rightHtml });
    }
    ei++;
  }

  return { unified, split, fences, hasChanges, stats };
}
