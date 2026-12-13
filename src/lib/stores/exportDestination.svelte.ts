/**
 * Promise-based Host export-destination requests (ADR 0009 Phase 3
 * follow-up): archive/bundle exports from a paired-Host tab must land
 * on the Host, so the destination is picked in-app over `host.listDir`
 * instead of via the Client-local native save dialog. The single
 * mounted `ExportDestinationDialog` (App-level, like the context menu)
 * settles the pending request; one request at a time (a second caller
 * gets `null` immediately — export surfaces are user-gesture driven
 * and never overlap in practice).
 */
export interface HostExportRequest {
  hostId: string;
  label: string;
  /** Full suggested destination on the Host (parent listed first). */
  suggestedPath: string;
  title: string;
}

export class ExportDestinationStore {
  /** The pending request, or `null` when no picker is showing. */
  request: HostExportRequest | null = $state(null);

  #resolve: ((path: string | null) => void) | null = null;

  /** Asks the user to pick a destination file path on a Host. */
  pick(request: HostExportRequest): Promise<string | null> {
    if (this.#resolve !== null) return Promise.resolve(null);
    return new Promise((resolve) => {
      this.#resolve = resolve;
      this.request = request;
    });
  }

  /** Settles the pending request (dialog confirm/cancel). */
  settle(path: string | null): void {
    const resolve = this.#resolve;
    this.#resolve = null;
    this.request = null;
    resolve?.(path);
  }
}

/** The application-wide export-destination picker state. */
export const exportDestination = new ExportDestinationStore();
