/**
 * Shared wall-clock ticker for elapsed/relative labels.
 *
 * Every activity surface (status bar AI rows, feature-button tooltips,
 * forge chips, approval countdowns) needs a `now` that advances while it
 * is visible. Hand-rolling one `setInterval` per component stacked up to
 * four independent 1 s state writes per second during an AI job — and
 * none of them paused in a hidden window, so a minimized app still paid
 * re-renders it immediately threw away.
 *
 * This module owns ONE interval per cadence bucket (1 s elapsed labels,
 * 3 s pill rotation, 5 s stall hints, 30 s minute-resolution badges):
 * subscribers in the same bucket share a tick, hidden windows skip the
 * tick entirely (subscribers catch up on the next visible tick, and get
 * a fresh `now` immediately on the hidden→visible edge), and the
 * interval stops when the last subscriber leaves.
 *
 * Usage (replaces the per-component `setInterval` + `now` state):
 *
 * ```ts
 * let now = $state(Date.now());
 * $effect(() => {
 *   if (!needsTick) return;
 *   return retainClock(1_000, (t) => {
 *     now = t;
 *   });
 * });
 * ```
 *
 * `retainClock` invokes the callback immediately with the current time
 * (unless hidden), so the subscribe-time `now = Date.now()` the old
 * effects did by hand is covered. Labels only — never data polling
 * (that stays with the PollScheduler lanes).
 */

/** Cadences in use across the ticking surfaces. */
export type ClockCadence = 1_000 | 3_000 | 5_000 | 30_000;

interface Bucket {
  cadenceMs: ClockCadence;
  refs: number;
  timer: ReturnType<typeof setInterval> | null;
  subscribers: Set<(now: number) => void>;
  onVisible: (() => void) | null;
}

const buckets = new Map<ClockCadence, Bucket>();

function bucketFor(cadenceMs: ClockCadence): Bucket {
  let bucket = buckets.get(cadenceMs);
  if (!bucket) {
    bucket = {
      cadenceMs,
      refs: 0,
      timer: null,
      subscribers: new Set(),
      onVisible: null,
    };
    buckets.set(cadenceMs, bucket);
  }
  return bucket;
}

function isHidden(): boolean {
  return typeof document !== "undefined" && document.hidden;
}

function notify(bucket: Bucket): void {
  const t = Date.now();
  // Snapshot: a callback may release its subscription re-entrantly.
  for (const cb of [...bucket.subscribers]) cb(t);
}

function startBucket(bucket: Bucket): void {
  if (bucket.timer !== null) return;
  bucket.timer = setInterval(() => {
    if (isHidden()) return;
    notify(bucket);
  }, bucket.cadenceMs);
  bucket.onVisible = () => {
    if (!isHidden()) notify(bucket);
  };
  document.addEventListener("visibilitychange", bucket.onVisible);
}

function stopBucket(bucket: Bucket): void {
  if (bucket.timer === null) return;
  clearInterval(bucket.timer);
  bucket.timer = null;
  if (bucket.onVisible !== null) {
    document.removeEventListener("visibilitychange", bucket.onVisible);
    bucket.onVisible = null;
  }
}

/**
 * Subscribe `onTick` to the shared clock at `cadenceMs`; it fires with
 * the current time immediately (when visible) and then once per cadence
 * while visible. Returns the release function for the caller's
 * `$effect` cleanup — call it exactly when the ticking surface goes
 * away, so an idle window keeps zero ticking intervals.
 */
export function retainClock(
  cadenceMs: ClockCadence,
  onTick: (now: number) => void,
): () => void {
  const bucket = bucketFor(cadenceMs);
  bucket.refs += 1;
  bucket.subscribers.add(onTick);
  startBucket(bucket);
  if (!isHidden()) onTick(Date.now());
  let released = false;
  return () => {
    if (released) return;
    released = true;
    bucket.subscribers.delete(onTick);
    bucket.refs -= 1;
    if (bucket.refs <= 0) {
      bucket.refs = 0;
      stopBucket(bucket);
    }
  };
}
