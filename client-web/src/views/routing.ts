import type { Page } from "../context";
import { api } from "../lib/api";
import { byId, setText } from "../lib/dom";
import { setFailure, setOutcome, setSuccess } from "../lib/errors";
import type { Routing, RoutingMode, RoutingReply } from "../lib/types";

const MODE_HINTS: Record<RoutingMode, string> = {
  global: "所有 TCP 流量都经当前选中端点转发。",
  rule: "按本地规则与订阅规则逐条匹配；未命中 MATCH 时直连。",
  direct: "所有 TCP 流量直接从 WAN 出站，不经过隧道。",
};

let page: Page;
let rulesDirty = false;
let modeDirty = false;

export function mountRouting(context: Page): void {
  page = context;
}

export function markRulesDirty(): void {
  rulesDirty = true;
  setOutcome("routingResult", { tone: "info", text: "" });
}

export function markModeDirty(): void {
  modeDirty = true;
  updateModeHint(selectedMode());
  setOutcome("routingResult", { tone: "info", text: "" });
}

function selectedMode(): RoutingMode {
  const checked = document.querySelector<HTMLInputElement>(
    'input[name="routingMode"]:checked',
  );
  const value = checked?.value;
  return value === "rule" || value === "direct" ? value : "global";
}

function updateModeHint(mode: RoutingMode): void {
  setText(byId("routingModeHint"), MODE_HINTS[mode]);
}

function renderDiagnostics(diagnostics: Routing["diagnostics"]): void {
  if (!diagnostics || diagnostics.length === 0) {
    setOutcome("routingDiagnostics", { tone: "info", text: "" });
    return;
  }
  const lines = diagnostics
    .map((item) => `${item.source} 第 ${item.line} 行：${item.reason}`)
    .join("\n");
  setOutcome("routingDiagnostics", {
    tone: "info",
    text: `订阅规则中有 ${diagnostics.length} 项被跳过或归并。`,
    raw: lines,
  });
}

export function renderRouting(routing: Routing | undefined): void {
  if (!routing) return;
  const rules = byId<HTMLTextAreaElement>("routingRules");
  if (!rulesDirty && document.activeElement !== rules) {
    rules.value = (routing.rules || []).join("\n");
  }
  if (!modeDirty) {
    const radio = document.querySelector<HTMLInputElement>(
      `input[name="routingMode"][value="${routing.mode}"]`,
    );
    if (radio && !radio.checked) radio.checked = true;
  }
  updateModeHint(selectedMode());
  const subscriptionCount = routing.subscription_rules_count ?? 0;
  setText(
    byId("routingSubscription"),
    subscriptionCount > 0
      ? `订阅规则：${subscriptionCount} 条（订阅刷新时更新，本地规则优先）。`
      : "当前没有订阅规则。",
  );
  renderDiagnostics(routing.diagnostics);
}

export async function saveRouting(): Promise<void> {
  const mode = selectedMode();
  const rules = byId<HTMLTextAreaElement>("routingRules")
    .value.split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  const button = byId<HTMLButtonElement>("routingBtn");
  button.disabled = true;
  try {
    const reply = await api<RoutingReply>("/api/routing", {
      method: "PUT",
      body: JSON.stringify({ mode, rules }),
    });
    rulesDirty = false;
    modeDirty = false;
    setSuccess(
      "routingResult",
      `已保存：${MODE_HINTS[reply.mode ?? mode]}`,
    );
    await page.refresh();
  } catch (error) {
    setFailure("routingResult", (error as Error).message, {
      kind: "input",
      message: "路由设置未保存，当前运行配置不变。",
    });
  } finally {
    button.disabled = false;
  }
}
