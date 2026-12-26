import type { ApiStatus } from "./lib/types";
import { api } from "./lib/api";
import { byId, setText } from "./lib/dom";
import { classify } from "./lib/errors";
import { ago, clock } from "./lib/format";
import { getToken } from "./lib/session";
import { renderStatus } from "./render";
import { ui } from "./state";

let polling = 0;
/** The status request in flight, if any. */
let active: Promise<ApiStatus | null> | null = null;

export function startPolling(): void {
  if (!polling) polling = window.setInterval(() => void refreshIfIdle(), 2000);
}

export function stopPolling(): void {
  if (polling) {
    clearInterval(polling);
    polling = 0;
  }
}

/** A poll tick: skipped while a request is in flight, so a slow router never stacks requests. */
export async function refreshIfIdle(): Promise<ApiStatus | null> {
  if (active) return null;
  return runRefresh();
}

/** A fresh snapshot for a caller that just mutated state: waits out any request in flight and
 *  then reads again, so the result is newer than the change instead of being dropped. */
export async function refresh(): Promise<ApiStatus | null> {
  if (active) await active.catch(() => null);
  return runRefresh();
}

async function runRefresh(): Promise<ApiStatus | null> {
  const pending = performRefresh();
  active = pending;
  try {
    return await pending;
  } finally {
    if (active === pending) active = null;
  }
}

async function performRefresh(): Promise<ApiStatus | null> {
  const token = getToken();
  if (!token) return null;
  ui.inFlight = true;
  try {
    const status = await api<ApiStatus>("/api/status");
    if (getToken() !== token) return null;
    ui.failedPolls = 0;
    ui.lastSample = Date.now();
    renderStatus(status);
    return status;
  } catch (error) {
    if (getToken() !== token) return null;
    ui.failedPolls += 1;
    // #statusErr is a live region: rewriting the counter every tick would re-announce a
    // sustained outage every two seconds. Announce the transition once; the stale marker on
    // #sampled carries the ongoing state until a poll succeeds.
    if (ui.failedPolls === 3) {
      setText(
        byId("statusErr"),
        `已连续 ${ui.failedPolls} 次无法读取守护进程：${classify((error as Error).message).message}`,
      );
    }
    return null;
  } finally {
    ui.inFlight = false;
    renderSampled();
  }
}

export function renderSampled(): void {
  const node = byId("sampled");
  if (!ui.lastSample) {
    setText(node, "");
    return;
  }
  const stale = ui.failedPolls >= 3;
  node.className = stale ? "notice" : "muted";
  setText(
    node,
    stale
      ? `上次更新 ${clock(ui.lastSample)}（数据可能已过期）`
      : `上次更新 ${clock(ui.lastSample)}（${ago(Date.now() - ui.lastSample)}）`,
  );
}
