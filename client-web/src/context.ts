import type { ApiStatus } from "./lib/types";

/** What a view may ask of the page: the poll owns the request, so views never fetch a snapshot
 *  themselves. */
export interface Page {
  /** Re-read `/api/status` and re-render; resolves with the snapshot, or null when it failed. */
  refresh(): Promise<ApiStatus | null>;
  /** The last snapshot the page rendered. */
  status(): ApiStatus | null;
}
