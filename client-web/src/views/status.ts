import { byId, child, setText } from "../lib/dom";
import { classify } from "../lib/errors";
import type { CoreStatus } from "../lib/types";

const STATE_WORDS: Record<string, [string, string]> = {
  active: ["is-up", "运行中"],
  preparing: ["is-unknown", "切换中"],
  stopped: ["is-down", "已停止"],
  failed: ["is-down", "异常"],
};

export function renderState(core: CoreStatus | undefined): void {
  const state = byId("coreState");
  const label = child(state, "b");
  if (!core || core.ok === false) {
    const reason = core?.error ? classify(core.error).message : "内核没有响应。";
    state.className = "state is-down";
    label.textContent = core?.error ? "不可达" : "未运行";
    setText(byId("statusErr"), reason);
    return;
  }
  const [tone, word] = STATE_WORDS[core.state ?? ""] ?? ["is-unknown", core.state || "未知"];
  state.className = `state ${tone}`;
  label.textContent = word;
  setText(byId("statusErr"), "");
}
