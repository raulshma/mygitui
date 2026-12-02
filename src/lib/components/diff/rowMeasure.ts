/**
 * Shared wrap-height measurement for diff rows.
 *
 * Every mounted row used to own a ResizeObserver observing its root and its
 * `.txt` spans (~3 observations per row). Scrolling a wrapped diff mounts and
 * destroys dozens of rows per frame, so the observer churn itself became
 * measurable. One module-level observer now serves all rows; callbacks are
 * deduped per row because a row's root and both text spans can land in the
 * same notification batch.
 */

type MeasureReport = (maxHeight: number) => void;

interface RowRegistration {
  txtEls: HTMLElement[];
  heights: Map<Element, number>;
  report: MeasureReport;
}

const registrations = new WeakMap<Element, RowRegistration>();
let observer: ResizeObserver | null = null;

function entryHeight(entry: ResizeObserverEntry): number {
  return entry.borderBoxSize?.[0]?.blockSize ?? entry.contentRect.height;
}

function sharedObserver(): ResizeObserver {
  observer ??= new ResizeObserver((entries) => {
    const dirty = new Set<RowRegistration>();
    for (const entry of entries) {
      const reg = registrations.get(entry.target);
      if (!reg) continue;
      if (reg.heights.has(entry.target)) {
        reg.heights.set(entry.target, entryHeight(entry));
      }
      dirty.add(reg);
    }
    for (const reg of dirty) {
      let max = 0;
      for (const h of reg.heights.values()) {
        if (h > max) max = h;
      }
      if (max === 0) {
        for (const el of reg.txtEls) {
          const h = el.offsetHeight;
          if (h > max) max = h;
        }
      }
      if (max > 0) reg.report(max);
    }
  });
  return observer;
}

/**
 * Observe a row root plus its text spans. Returns the teardown (unobserve and
 * drop the mappings) for the row's destroy callback.
 */
export function observeRowMeasure(
  node: HTMLElement,
  report: MeasureReport,
): () => void {
  // jsdom / non-DOM hosts: height correction is a browser-only refinement.
  if (typeof ResizeObserver === "undefined") return () => {};
  const ro = sharedObserver();
  const txtEls = Array.from(node.querySelectorAll<HTMLElement>(".txt"));
  const heights = new Map<Element, number>();
  for (const el of txtEls) heights.set(el, 0);
  const reg: RowRegistration = { txtEls, heights, report };
  const targets = [node, ...txtEls];
  for (const target of targets) {
    registrations.set(target, reg);
    ro.observe(target);
  }
  return () => {
    for (const target of targets) {
      if (registrations.get(target) === reg) {
        ro.unobserve(target);
        registrations.delete(target);
      }
    }
  };
}
