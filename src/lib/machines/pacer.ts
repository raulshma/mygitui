/**
 * Client-side bandwidth pacer for the browser host→host streaming
 * lane (Milestone 7) — the TS mirror of the Rust engine's
 * `TransferFlags` throttle (`throttle_delay` in file_transfer.rs):
 * after each chunk, park just long enough that bytes sent since the
 * window started do not exceed the configured bytes/sec budget.
 * The window resets on rate changes (implicitly, via the live rate
 * read) and after a pause park (see `reset`), so neither banks
 * burst credit. Unlimited (0) never sleeps.
 */

/** Pure pacing core: ms to wait so `bytesSent` over `elapsedMs` fits `rateBps`. */
export function paceDelayMs(elapsedMs: number, bytesSent: number, rateBps: number): number {
  if (!rateBps || bytesSent <= 0) return 0;
  return Math.max(0, (bytesSent / rateBps) * 1000 - elapsedMs);
}

export interface TransferPacerDeps {
  /** Epoch-ms clock (tests). */
  now?: () => number;
  /** Sleep implementation (tests record slices instead of waiting). */
  sleep?: (ms: number) => Promise<void>;
}

/** Per-transfer pacing window for one streaming copy. */
export class TransferPacer {
  readonly #now: () => number;
  readonly #sleep: (ms: number) => Promise<void>;
  #start: number | null = null;
  #bytes = 0;

  constructor(deps: TransferPacerDeps = {}) {
    this.#now = deps.now ?? Date.now;
    this.#sleep =
      deps.sleep ?? ((ms) => new Promise((resolve) => setTimeout(resolve, ms)));
  }

  /** Restarts the window (called after a pause park ends). */
  reset(): void {
    this.#start = this.#now();
    this.#bytes = 0;
  }

  /**
   * Accounts one landed chunk and parks until the budget allows the
   * next. `shouldContinue` is polled between 50 ms slices so
   * cancel/pause take effect promptly (the caller re-checks pause
   * at the top of its chunk loop regardless).
   */
  async throttle(
    chunkBytes: number,
    rateBps: number,
    shouldContinue: () => boolean,
  ): Promise<void> {
    if (!rateBps || chunkBytes <= 0) return;
    if (this.#start === null) this.reset();
    this.#bytes += chunkBytes;
    let remaining = paceDelayMs(this.#now() - this.#start!, this.#bytes, rateBps);
    while (remaining > 0 && shouldContinue()) {
      const slice = Math.min(50, remaining);
      await this.#sleep(slice);
      remaining -= slice;
    }
  }
}
