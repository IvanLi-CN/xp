import type { Page } from "../context";
import { api } from "../lib/api";
import { byId, setAttr, setText } from "../lib/dom";
import { classify, setFailure, setOutcome, setSuccess } from "../lib/errors";
import type { UpgradeReply, UpgradeReport } from "../lib/types";
import { askConfirm } from "./confirm";

let page: Page;

export function mountUpgrade(context: Page): void {
  page = context;
}

function shaValid(value: string): boolean {
  return /^[0-9a-f]{64}$/i.test(value.trim());
}

export function checkUpgradeForm(): void {
  const path = byId<HTMLInputElement>("upBinary").value.trim();
  const shaField = byId<HTMLInputElement>("upSha");
  const sha = shaField.value.trim();
  const shaOk = shaValid(sha);
  setAttr(shaField, "aria-invalid", sha && !shaOk ? "true" : "false");
  setText(byId("upShaErr"), sha && !shaOk ? "sha256 应为 64 位十六进制字符。" : "");
  byId<HTMLButtonElement>("upBtn").disabled = !path || !shaOk;
}

export async function runUpgrade(): Promise<void> {
  const binary = byId<HTMLInputElement>("upBinary").value.trim();
  const sha = byId<HTMLInputElement>("upSha").value.trim();
  const version = page.status()?.core?.version || "未知";
  const ok = await askConfirm(
    "升级会重启内核",
    [
      `当前内核 ${version}，将替换为候选文件。`,
      `候选路径：${binary}`,
      "升级期间隧道中断、计数清零；新内核未就绪时脚本会尝试回滚。",
    ],
    "开始升级",
  );
  if (!ok) return;
  const button = byId<HTMLButtonElement>("upBtn");
  button.disabled = true;
  setText(button, "升级中…");
  try {
    const body = await api<UpgradeReply>("/api/upgrade", {
      method: "POST",
      body: JSON.stringify({ binary, sha256: sha }),
    });
    const report = body.report || {};
    if (report.upgraded) {
      setSuccess("upResult", `升级完成，内核 ${report.version} 已就绪。`);
    } else {
      // The composed sentence already names the stage, so it must not go back through the
      // classifier: that would replace it with a generic failure.
      setOutcome("upResult", {
        tone: "error",
        kind: classify(report.error || "").kind,
        text: upgradeMessage(report),
        raw: report.error || "",
      });
    }
    await page.refresh();
  } catch (error) {
    const failure = classify((error as Error).message);
    const aborted =
      error instanceof Error && (error.name === "TimeoutError" || error.name === "AbortError");
    if (failure.kind === "transport" || aborted) {
      // The daemon does not abandon the transaction when the client disconnects, so a
      // dropped reply says nothing about the candidate: report the unknown, not a failure.
      // A retry is safe because the daemon rejects a second start while one is running.
      setOutcome("upResult", {
        tone: "error",
        kind: "transport",
        text: "请求中断：升级可能已经开始，内核可能正在安装或重启。刷新确认状态后再决定是否重试。",
        raw: (error as Error).message,
      });
    } else {
      // The original string is the evidence: passing the classified sentence as `raw` made
      // `setOutcome` suppress the details block and lose the concrete path or digest.
      setFailure("upResult", (error as Error).message);
    }
  } finally {
    setText(button, "校验并升级");
    checkUpgradeForm();
  }
}

/** The stage says what actually changed: a rejected candidate never stopped the core, so it must
 *  not read like the worst case. */
function upgradeMessage(report: UpgradeReport): string {
  const detail = classify(report.error || "").message;
  const version = report.version || "未知";
  if (report.stage === "preflight") return `${detail} 内核未受影响，仍运行 ${version}。`;
  if (report.stage === "install" && report.rolled_back) {
    return `${detail} 安装已中断，内核以 ${version} 重新启动。`;
  }
  if (report.rolled_back) return `新内核未就绪，已回滚到 ${version}。${detail}`;
  return `新内核未就绪且回滚失败，内核可能已停止。${detail}`;
}
