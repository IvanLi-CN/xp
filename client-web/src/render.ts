import type { ApiStatus } from "./lib/types";
import { byId, setText } from "./lib/dom";
import { duration, stamp } from "./lib/format";
import { ui } from "./state";
import { renderEndpoints } from "./views/endpoints";
import { renderMetrics } from "./views/metrics";
import { renderRouting } from "./views/routing";
import { renderState } from "./views/status";
import { renderSubscription } from "./views/subscription";

export function renderStatus(status: ApiStatus): void {
  ui.lastStatus = status;
  setText(byId("ver"), `客户端 ${status.version}`);
  const core = status.core;
  renderState(core);
  if (!core) {
    // No core document at all is not a core that has been up for zero seconds: reporting
    // "已运行 0 秒" would claim a measurement that never happened.
    setText(byId("upCurrent"), "—");
    setText(byId("coreMeta"), "内核未启动");
    renderMetrics({});
  } else {
    setText(byId("upCurrent"), core.version || "—");
    const metrics = core.metrics || {};
    const kernel = core.version ? `内核 ${core.version}` : "内核版本未知";
    const uptime = core.ok === false ? "" : ` · 已运行 ${duration(metrics.uptime_seconds)}`;
    setText(byId("coreMeta"), core.ok === false ? "" : `${kernel}${uptime}`);
    renderMetrics(metrics);
  }
  // The counters live in the core process, so a core replacement starts them at zero. Saying
  // when they began is what keeps that from reading as data the page invented.
  const counters = status.counters || {};
  setText(
    byId("counterNote"),
    counters.since
      ? `用量计数自 ${stamp(counters.since)} 起累计` +
          (counters.reset_at ? `；${stamp(counters.reset_at)} 内核重启后已清零` : "")
      : "",
  );
  renderEndpoints(status.config);
  renderRouting(status.routing);
  renderSubscription(status.config.subscription);
}
