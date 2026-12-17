import type { ApiStatus } from "./lib/types";
import { api } from "./lib/api";
import { byId, setText } from "./lib/dom";
import { classify } from "./lib/errors";
import { ago, clock } from "./lib/format";
import { renderStatus } from "./render";
import { ui } from "./state";

let polling = 0;

export function startPolling(): void {
  if (!polling) polling = window.setInterval(() => void refresh(), 2000);
}

export function stopPolling(): void {
  if (polling) {
    clearInterval(polling);
    polling = 0;
  }
}

export async function refresh(): Promise<ApiStatus | null> {
  // One request at a time: on a slow router the next tick must not stack behind the last one,
  // and a late answer must not overwrite a newer snapshot.
  if (ui.inFlight) return null;
  ui.inFlight = true;
  try {
    const status = await api<ApiStatus>("/api/status");
    ui.failedPolls = 0;
    ui.lastSample = Date.now();
    renderStatus(status);
    return status;
  } catch (error) {
    ui.failedPolls += 1;
    if (ui.failedPolls >= 3) {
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
