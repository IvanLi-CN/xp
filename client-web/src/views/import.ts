import type { Page } from "../context";
import { api } from "../lib/api";
import { byId, setText } from "../lib/dom";
import { setFailure, setOutcome, setSuccess } from "../lib/errors";
import type { ImportReply } from "../lib/types";
import { askConfirm } from "./confirm";
import { nameOf } from "./endpoints";
import { markUrlClean } from "./subscription";

let page: Page;

export function mountImport(context: Page): void {
  page = context;
}

export function importKind(): string {
  const checked = document.querySelector<HTMLInputElement>('input[name="importKind"]:checked');
  return checked ? checked.value : "mihomo";
}

export function detectKind(text: string): string {
  const trimmed = text.trim();
  const lines = trimmed
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && !line.startsWith("#"));
  if (
    lines.length > 0 &&
    lines.every((line) => /^(vless|ss|hysteria2|vmess|trojan):\/\//i.test(line))
  ) {
    return "uri";
  }
  if (/proxies\s*:/.test(trimmed)) return "mihomo";
  return "";
}

export async function importPaste(): Promise<void> {
  const field = byId<HTMLTextAreaElement>("importText");
  const text = field.value.trim();
  if (!text) {
    setOutcome("importResult", { tone: "error", kind: "input", text: "先粘贴内容。" });
    return;
  }
  const count = (page.status()?.config?.endpoints || []).length;
  const ok = await askConfirm(
    "导入会替换现有端点",
    [
      `将以粘贴内容里的端点替换当前的 ${count} 个。`,
      "替换后无法撤销，建议先用「导出当前端点」留档。",
    ],
    "替换",
  );
  if (!ok) return;
  const button = byId<HTMLButtonElement>("importBtn");
  button.disabled = true;
  setText(button, "导入中…");
  try {
    const body = await api<ImportReply>("/api/import", {
      method: "POST",
      body: JSON.stringify({ kind: importKind(), text }),
    });
    const skipped = body.skipped || [];
    const note = skipped.length
      ? `；跳过 ${skipped.length} 个：${skipped.slice(0, 3).join("；")}`
      : "";
    field.value = "";
    markUrlClean();
    const fresh = await page.refresh();
    const name = nameOf((fresh ?? page.status())?.config?.endpoints, body.selected);
    const current = name && name !== body.selected ? `，当前 ${name}` : "";
    setSuccess("importResult", `已导入 ${body.imported} 个端点${current}${note}`);
  } catch (error) {
    setFailure("importResult", (error as Error).message, {
      kind: "input",
      message: "导入失败：内容无法解析，现有端点未改动。",
    });
  } finally {
    button.disabled = false;
    setText(button, "导入并替换端点");
  }
}

export function exportEndpoints(): void {
  const endpoints = (page.status()?.config?.endpoints || [])
    .map((endpoint) => `${endpoint.id}\t${endpoint.kind}\t${endpoint.name}\t${endpoint.address}`)
    .join("\n");
  byId("exportBox").hidden = false;
  const field = byId<HTMLTextAreaElement>("exportText");
  field.value = endpoints || "（还没有端点）";
  field.focus();
  field.select();
}
