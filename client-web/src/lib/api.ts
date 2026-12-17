import { getToken } from "./session";

/** Set by the page bootstrap: a rotated token has to tear the session down, and the API layer
 *  must not import the UI that does it. */
let onUnauthorized: () => void = () => {};

export function setUnauthorizedHandler(handler: () => void): void {
  onUnauthorized = handler;
}

export async function api<T>(path: string, options: RequestInit = {}): Promise<T> {
  const response = await fetch(path, {
    ...options,
    // No reply must not latch the poll forever: `ui.inFlight` is only cleared in the
    // caller's `finally`, and a stalled socket never reaches it.
    signal: options.signal ?? AbortSignal.timeout(60_000),
    headers: {
      Authorization: `Bearer ${getToken()}`,
      "Content-Type": "application/json",
      ...((options.headers as Record<string, string> | undefined) ?? {}),
    },
  });
  const body = (await response.json().catch(() => ({
    ok: false,
    error: `HTTP ${response.status}`,
  }))) as { ok?: boolean; error?: string };
  if (response.status === 401) {
    onUnauthorized();
    throw new Error("unauthorized");
  }
  if (!body.ok && body.error) throw new Error(body.error);
  return body as T;
}
