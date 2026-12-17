import type { ApiStatus } from "./lib/types";

/** One page, one session: the poll state is module scope rather than a store object. */
export const ui = {
  lastStatus: null as ApiStatus | null,
  lastSample: 0,
  failedPolls: 0,
  inFlight: false,
};
