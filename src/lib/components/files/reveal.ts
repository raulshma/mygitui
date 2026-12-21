/** A 1-based line with a 0-based UTF-16 column/length within that line. */
export interface RevealLocation {
  line: number;
  column?: number;
  length?: number;
}

/** A pending editor reveal request, identified across updates by `nonce`. */
export interface RevealRequest {
  path: string;
  line: number;
  column: number;
  length: number;
  nonce: number;
}
