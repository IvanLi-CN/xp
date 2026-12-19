import { byId, child } from "../lib/dom";
import { classify } from "../lib/errors";
import type { CoreStatus } from "../lib/types";

/** The poll runs every two seconds; a live region must only change when its text does. */
function writeText(target: HTMLElement, value: string): void {
  if (target.textContent !== value) target.textContent = value;
}

function writeClass(target: HTMLElement, value: string): void {
  if (target.className !== value) target.className = value;
}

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
  const error = byId("statusErr");
  if (!core) {
    // A document without a usable endpoint starts no core at all; the absent document is
    // the legitimate idle state, not a monitoring alarm.
    writeClass(state, "state is-unknown");
    writeText(label, "未运行");
    writeText(error, "");
    return;
  }
  if (core.ok === false) {
    const reason = core.error ? classify(core.error).message : "内核没有响应。";
    writeClass(state, "state is-down");
    writeText(label, core.error ? "不可达" : "未运行");
    writeText(error, reason);
    return;
  }
  const [tone, word] = STATE_WORDS[core.state ?? ""] ?? ["is-unknown", core.state || "未知"];
  writeClass(state, `state ${tone}`);
  writeText(label, word);
  writeText(error, "");
}
