import { byId, el } from "./dom";

export type FailureKind = "input" | "transport" | "auth" | "core" | "state";

export const OUTCOME_LABELS: Record<FailureKind, string> = {
  input: "输入",
  transport: "网络",
  auth: "认证",
  core: "内核",
  state: "状态",
};

export interface Verdict {
  kind: FailureKind;
  message: string;
  matched: boolean;
}

/** A raw backend string is evidence, not an answer: the operator gets a Chinese sentence naming
 *  the cause and what to do, and the original string stays one click away. */
export function classify(raw: unknown): Verdict {
  const text = String(raw || "");
  const table: [RegExp, FailureKind, string][] = [
    [/unauthori[sz]ed|invalid token/i, "auth", "会话令牌无效，请重新输入。"],
    [/stat |not a regular file/i, "input", "找不到可用的候选文件，未做任何改动。"],
    [/checksum mismatch/i, "input", "候选文件的 sha256 与填写值不一致，未做任何改动。"],
    [/is over the \d+ byte cap/i, "input", "候选文件超过体积上限，未做任何改动。"],
    [
      /parse (share )?uri|invalid international domain name/i,
      "input",
      "分享链接无法解析，请检查链接是否完整、是否被换行截断。",
    ],
    [/no usable endpoints|no usable endpoint/i, "input", "内容里没有可用的端点。"],
    [
      /not in the imported set|is missing from the current set/i,
      "state",
      "导入内容不含当前选择的端点，先切换到新集合中的端点再导入。",
    ],
    [/no subscription is configured/i, "input", "尚未保存订阅 URL。"],
    [/imported none|no endpoints found/i, "input", "没有导入任何端点。"],
    [/unknown endpoint/i, "state", "端点已不存在，页面状态可能已过期，刷新后再试。"],
    [
      /prepare rejected|protocol error|PSK must/i,
      "core",
      "内核拒绝了新配置，当前内核仍按旧配置运行。",
    ],
    [
      /core did not become active|status timed out/i,
      "core",
      "内核没有应答，请稍后重试或查看内核状态。",
    ],
    [
      /fetch|error sending request|tcp connect|connection refused|dns error|timed out/i,
      "transport",
      "拉取失败：路由器连不上这个地址。",
    ],
    [/load failed|aborted/i, "transport", "请求中断：路由器没有完成应答。"],
  ];
  for (const [pattern, kind, message] of table) {
    if (pattern.test(text)) return { kind, message, matched: true };
  }
  return { kind: "core", message: "操作失败。", matched: false };
}

export type Tone = "info" | "error" | "ok";

export interface OutcomeOptions {
  tone?: Tone;
  kind?: FailureKind;
  text?: string;
  raw?: string;
}

export function setOutcome(id: string, options: OutcomeOptions = {}): void {
  const box = byId(id);
  const { tone = "info", kind, text = "", raw = "" } = options;
  // A live region is announced on every mutation, and the poll runs every two seconds: an
  // unchanged result has to be left alone or the operator hears the same sentence twice.
  const signature = `${tone}\u0000${kind ?? ""}\u0000${text}\u0000${raw.trim()}`;
  if (box.dataset.rendered === signature) return;
  box.dataset.rendered = signature;
  box.className = `outcome ${tone}`;
  box.replaceChildren();
  if (!text) return;
  if (kind && OUTCOME_LABELS[kind]) {
    const tag = el("span");
    tag.className = "tag";
    // The trailing space keeps the badge from running into the sentence when the box is read
    // as one string instead of two elements.
    tag.textContent = `${OUTCOME_LABELS[kind]} `;
    box.append(tag);
  }
  const line = el("span");
  line.textContent = text;
  box.append(line);
  if (raw && raw.trim() && raw.trim() !== text.trim()) {
    const details = el("details");
    const summary = el("summary");
    summary.textContent = "技术细节";
    const pre = el("pre");
    pre.textContent = raw;
    details.append(summary, pre);
    box.append(details);
  }
}

/** A validator string the table does not know is still the caller's kind of failure, so each
 *  action names its own fallback instead of the raw text being guessed as an internal error. */
export function setFailure(
  id: string,
  raw: unknown,
  fallback?: { kind?: FailureKind; message?: string },
): void {
  const verdict = classify(raw);
  const kind = verdict.matched ? verdict.kind : (fallback?.kind ?? "core");
  const message = verdict.matched ? verdict.message : (fallback?.message ?? verdict.message);
  setOutcome(id, { tone: "error", kind, text: message, raw: String(raw ?? "") });
}

export function setSuccess(id: string, text: string): void {
  setOutcome(id, { tone: "ok", text });
}
