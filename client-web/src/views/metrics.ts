import { byId, el, setText } from "../lib/dom";
import { humanBytes } from "../lib/format";
import type { Metrics } from "../lib/types";

type FigureKey = "active" | "total" | "down" | "up" | "packets" | "dns";

const METRIC_GROUPS: { title: string; rows: [FigureKey, string][] }[] = [
  { title: "连接", rows: [["active", "活动"], ["total", "累计"]] },
  { title: "流量", rows: [["down", "下行"], ["up", "上行"]] },
  { title: "入站", rows: [["packets", "包"], ["dns", "DNS"]] },
];

const FIGURES = new Map<FigureKey, HTMLElement>();

export function buildMetrics(): void {
  const grid = byId("stats");
  for (const group of METRIC_GROUPS) {
    const cell = el("div");
    cell.className = "metric";
    const title = el("span");
    title.className = "metric-k";
    title.textContent = group.title;
    cell.append(title);
    for (const [key, label] of group.rows) {
      const row = el("div");
      row.className = "metric-row";
      const name = el("span");
      name.textContent = label;
      const figure = el("b");
      figure.textContent = "—";
      row.append(name, figure);
      cell.append(row);
      FIGURES.set(key, figure);
    }
    grid.append(cell);
  }
}

export function renderMetrics(metrics: Metrics): void {
  const dns = metrics.dns_dropped
    ? `${metrics.dns_queries ?? 0}（丢弃 ${metrics.dns_dropped}）`
    : String(metrics.dns_queries ?? 0);
  const figures: Record<FigureKey, string> = {
    active: String(metrics.connections_active ?? 0),
    total: String(metrics.connections_total ?? 0),
    down: humanBytes(metrics.bytes_to_lan),
    up: humanBytes(metrics.bytes_from_lan),
    packets: String(metrics.packets_from_lan ?? 0),
    dns,
  };
  for (const [key, node] of FIGURES) setText(node, figures[key]);
}
