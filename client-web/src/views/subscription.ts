import type { Page } from "../context";
import { api } from "../lib/api";
import { byId, setAttr, setText } from "../lib/dom";
import { classify, setFailure, setOutcome, setSuccess } from "../lib/errors";
import { everyWords, stamp } from "../lib/format";
import type { Subscription, SubscriptionReply } from "../lib/types";
import { askConfirm } from "./confirm";

// The poll runs every two seconds, so a field the operator is editing must not be rewritten
// under their cursor.
let urlDirty = false;
let everyDirty = false;
let page: Page;

export function mountSubscription(context: Page): void {
  page = context;
}

export function markUrlDirty(): void {
  urlDirty = true;
}

/** A replacement changed the saved URL, so the next poll may refill the field. */
export function markUrlClean(): void {
  urlDirty = false;
}

export function markEveryDirty(): void {
  everyDirty = true;
  setAttr(byId("subEvery"), "aria-invalid", "false");
  setText(byId("subEveryErr"), "");
}

export function renderSubscription(subscription: Subscription | null | undefined): void {
  const hasFeed = Boolean(subscription);
  byId("subEmpty").hidden = hasFeed;
  const interval = byId<HTMLInputElement>("subEvery");
  const save = byId<HTMLButtonElement>("subEveryBtn");
  interval.disabled = !hasFeed;
  save.disabled = !hasFeed;
  if (!subscription) {
    // Clearing this used to run on every poll, outside the dirty guard: typing an interval
    // without a saved feed was silently erased before it could be saved.
    if (!everyDirty && document.activeElement !== interval) interval.value = "";
    setText(byId("subUpdated"), "");
    setText(byId("subNext"), "");
    setOutcome("subAuto", { tone: "info", text: "" });
    return;
  }
  // The poll runs every two seconds: overwriting the field would destroy whatever the
  // operator is typing, so it is only filled while it is still empty.
  const url = byId<HTMLInputElement>("subUrl");
  if (!urlDirty && !url.value) url.value = subscription.url;
  setText(
    byId("subUpdated"),
    subscription.updated_at ? `上次成功更新：${stamp(subscription.updated_at)}` : "",
  );
  if (!everyDirty && document.activeElement !== interval) {
    interval.value = String(Math.round(subscription.interval_secs / 60));
  }
  setText(
    byId("subNext"),
    subscription.next_due_at ? `下次自动刷新：${stamp(subscription.next_due_at)}` : "",
  );
  // A failed pull keeps the installed set, so the page has to say that instead of letting
  // the timestamp imply the tunnel follows a feed it never received.
  if (subscription.last_error) {
    setOutcome("subAuto", {
      tone: "error",
      kind: classify(subscription.last_error).kind,
      text:
        `自动刷新失败（${stamp(subscription.last_attempt_at) || "—"}）：` +
        `${classify(subscription.last_error).message} 仍在使用上一次成功的端点。`,
      raw: subscription.last_error,
    });
    return;
  }
  setOutcome("subAuto", {
    tone: "info",
    text: `每 ${everyWords(subscription.interval_secs)}自动刷新一次`,
  });
}

export async function pullSubscription(): Promise<void> {
  const url = byId<HTMLInputElement>("subUrl").value.trim();
  if (!url) {
    setOutcome("subResult", { tone: "error", kind: "input", text: "先填写订阅 URL。" });
    return;
  }
  const count = (page.status()?.config?.endpoints || []).length;
  const ok = await askConfirm(
    "拉取订阅会替换现有端点",
    [
      `将以订阅里的端点替换当前的 ${count} 个。`,
      "替换后无法撤销，建议先用「导出当前端点」留档。",
    ],
    "拉取并替换",
  );
  if (!ok) return;
  const button = byId<HTMLButtonElement>("subBtn");
  button.disabled = true;
  setText(button, "拉取中…");
  try {
    const body = await api<SubscriptionReply>("/api/subscription", {
      method: "POST",
      body: JSON.stringify({ url }),
    });
    const skipped = body.skipped || [];
    const note = skipped.length ? `；跳过 ${skipped.length} 个` : "";
    setSuccess("subResult", `已应用 ${body.imported} 个端点${note}`);
    urlDirty = false;
    await page.refresh();
  } catch (error) {
    setFailure("subResult", (error as Error).message, {
      kind: "transport",
      message: "拉取失败，仍在使用上一次成功的端点。",
    });
  } finally {
    button.disabled = false;
    setText(button, "拉取并应用");
  }
}

export async function saveInterval(): Promise<void> {
  const field = byId<HTMLInputElement>("subEvery");
  const minutes = Number(field.value);
  const error = byId("subEveryErr");
  if (!Number.isFinite(minutes) || minutes < 1 || minutes > 43200) {
    setAttr(field, "aria-invalid", "true");
    setText(error, "间隔需在 1 到 43200 分钟之间。");
    field.focus();
    return;
  }
  setAttr(field, "aria-invalid", "false");
  setText(error, "");
  const button = byId<HTMLButtonElement>("subEveryBtn");
  button.disabled = true;
  try {
    await api("/api/subscription", {
      method: "PUT",
      body: JSON.stringify({ interval_secs: Math.round(minutes * 60) }),
    });
    setSuccess("subResult", `自动刷新间隔已保存：每 ${everyWords(minutes * 60)}。`);
    everyDirty = false;
    await page.refresh();
  } catch (failure) {
    setFailure("subResult", (failure as Error).message);
  } finally {
    button.disabled = !page.status()?.config?.subscription;
  }
}
