import { byId, child, setText } from "../lib/dom";
import { classify } from "../lib/errors";
import type { CoreStatus } from "../lib/types";

const STATE_WORDS: Record<string, [string, string]> = {
  // These are the states the core actually reports (`GenerationState`); a name that never
  // arrives leaves the page showing raw English instead of a word an operator can read.
  idle: ["is-unknown", "待机"],
  prepared: ["is-unknown", "已就绪"],
  active: ["is-up", "运行中"],
  draining: ["is-unknown", "已停接"],
  stopped: ["is-down", "已停止"],
  rejected: ["is-down", "已拒绝"],
  failed: ["is-down", "异常"],
};

export function renderState(core: CoreStatus | null | undefined): void {
  const state = byId("coreState");
  const label = child(state, "b");
  if (!core) {
    // A document without a usable endpoint starts no core at all; the absent document is
    // the legitimate idle state, not a monitoring alarm.
    state.className = "state is-unknown";
    label.textContent = "未运行";
    setText(byId("statusErr"), "");
    return;
  }
  if (core.ok === false) {
    const reason = core.error ? classify(core.error).message : "内核没有响应。";
    state.className = "state is-down";
    label.textContent = core.error ? "不可达" : "未运行";
    setText(byId("statusErr"), reason);
    return;
  }
  const [tone, word] = STATE_WORDS[core.state ?? ""] ?? ["is-unknown", core.state || "未知"];
  state.className = `state ${tone}`;
  label.textContent = word;
  setText(byId("statusErr"), "");
}
