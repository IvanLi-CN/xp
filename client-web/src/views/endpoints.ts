import type { Page } from "../context";
import { api } from "../lib/api";
import { byId, child, el, setAttr, setText } from "../lib/dom";
import { setFailure, setOutcome } from "../lib/errors";
import type { ClientConfig, Endpoint } from "../lib/types";

interface Row {
  tr: HTMLTableRowElement;
  nameText: HTMLElement;
  code: HTMLElement;
  kind: HTMLElement;
  switchBtn: HTMLButtonElement;
}

// Rows are reused instead of rebuilt: the poll runs every two seconds, and a fresh node would
// take the keyboard focus the operator just landed on with it.
const ROWS = new Map<string, Row>();
let emptyRow: HTMLTableRowElement | null = null;
let currentId = "";
let previousId = "";
let undoUntil = 0;
let page: Page;

export function mountEndpoints(context: Page): void {
  page = context;
}

export function nameOf(list: Endpoint[] | undefined, id: string | undefined): string {
  const found = (list || []).find((endpoint) => endpoint.id === id);
  return found ? found.name : (id ?? "");
}

function endpointRow(id: string): Row {
  const cached = ROWS.get(id);
  if (cached) return cached;
  const tr = el("tr");
  const name = el("td");
  const mark = el("span");
  mark.className = "mark";
  mark.setAttribute("aria-hidden", "true");
  const nameText = el("span");
  name.append(mark, nameText);
  const address = el("td");
  const addr = el("div");
  addr.className = "addr";
  const code = el("code");
  const copy = el("button");
  copy.className = "small";
  copy.textContent = "复制";
  copy.onclick = () => copyAddress(code.textContent, copy);
  addr.append(code, copy);
  address.append(addr);
  const kind = el("td");
  kind.className = "mono";
  const action = el("td");
  const switchBtn = el("button");
  switchBtn.className = "small";
  switchBtn.onclick = () => {
    if (switchBtn.getAttribute("aria-disabled") === "true") return;
    selectEndpoint(id);
  };
  action.append(switchBtn);
  tr.append(name, address, kind, action);
  byId<HTMLTableSectionElement>("endpoints").append(tr);
  const row: Row = { tr, nameText, code, kind, switchBtn };
  ROWS.set(id, row);
  return row;
}

async function copyAddress(text: string | null, button: HTMLElement): Promise<void> {
  const value = text ?? "";
  try {
    await navigator.clipboard.writeText(value);
    // The switch note owns the undo affordance, and rewriting it here used to destroy that
    // node: every poll afterwards then failed looking for the text it had removed.
    setOutcome("copyNote", { tone: "ok", text: `已复制 ${value}` });
    return;
  } catch {
    // A router is reached over plain HTTP, where the clipboard API is unavailable: select the
    // text instead of pretending it was copied.
  }
  const code = button.previousElementSibling;
  if (!code) return;
  const selection = window.getSelection();
  const range = document.createRange();
  range.selectNodeContents(code);
  selection?.removeAllRanges();
  selection?.addRange(range);
  setOutcome("copyNote", { tone: "info", text: `已选中 ${value}，按 Ctrl+C 复制` });
}

export function renderEndpoints(config: ClientConfig): void {
  const list = config.endpoints || [];
  if (list.length && emptyRow) {
    emptyRow.remove();
    emptyRow = null;
  }
  if (!list.length && !emptyRow) {
    emptyRow = el("tr");
    const cell = el("td");
    cell.colSpan = 4;
    cell.className = "muted";
    cell.textContent = "还没有端点，先导入订阅或粘贴分享链接。";
    emptyRow.append(cell);
    byId<HTMLTableSectionElement>("endpoints").append(emptyRow);
  }
  const live = new Set<string>();
  for (const endpoint of list) {
    live.add(endpoint.id);
    const row = endpointRow(endpoint.id);
    setText(row.nameText, endpoint.name);
    setText(row.code, endpoint.address);
    setText(row.kind, endpoint.kind);
    const current = endpoint.id === config.selected;
    row.tr.className = current ? "is-current" : "";
    if (current) row.tr.setAttribute("aria-current", "true");
    else row.tr.removeAttribute("aria-current");
    // The active row's button stays focusable: disabling it moved keyboard focus to <body>.
    row.switchBtn.setAttribute("aria-disabled", current ? "true" : "false");
    row.switchBtn.textContent = current ? "当前" : "切换";
    setAttr(
      row.switchBtn,
      "aria-label",
      current ? `当前使用 ${endpoint.name}` : `切换到 ${endpoint.name}`,
    );
  }
  for (const [id, row] of ROWS) {
    if (live.has(id)) continue;
    row.tr.remove();
    ROWS.delete(id);
  }
  currentId = config.selected ?? "";
  renderUndo(list);
}

export function renderUndo(list: Endpoint[]): void {
  const box = byId("switchNote");
  const previousExists = list.some((endpoint) => endpoint.id === previousId);
  const currentExists = list.some((endpoint) => endpoint.id === currentId);
  if (
    !previousId ||
    previousId === currentId ||
    !previousExists ||
    !currentExists ||
    Date.now() > undoUntil
  ) {
    previousId = "";
    undoUntil = 0;
    if (box.dataset.mode === "undo") {
      box.replaceChildren();
      box.className = "outcome info";
      delete box.dataset.mode;
    }
    return;
  }
  if (box.dataset.mode !== "undo") {
    box.className = "outcome info";
    box.dataset.mode = "undo";
    box.replaceChildren();
    const text = el("span");
    text.id = "switchText";
    const undo = el("button");
    undo.className = "small";
    undo.textContent = "撤销";
    undo.onclick = () => selectEndpoint(previousId, true);
    box.append(text, undo);
  }
  setText(child(box, "#switchText"), `已切换到 ${nameOf(list, currentId)}`);
}

async function selectEndpoint(id: string, undo = false): Promise<void> {
  const before = currentId;
  try {
    await api("/api/select", { method: "POST", body: JSON.stringify({ id }) });
    // `setOutcome` owns the dedupe signature; a bare text write kept the old signature and
    // made a repeated failure render nothing.
    setOutcome("endpointErr", {});
    if (!undo) {
      previousId = before;
      undoUntil = Date.now() + 10000;
      armUndoExpiry();
    } else {
      previousId = "";
      undoUntil = 0;
    }
    await page.refresh();
  } catch (error) {
    setFailure("endpointErr", (error as Error).message, {
      kind: "core",
      message: "切换未生效，当前端点保持不变。",
    });
  }
}

function armUndoExpiry(): void {
  setTimeout(() => {
    const box = byId("switchNote");
    if (box.dataset.mode === "undo" && Date.now() > undoUntil) {
      box.replaceChildren();
      box.className = "outcome info";
      delete box.dataset.mode;
    }
  }, 10200);
}
