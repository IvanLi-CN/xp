import { byId, el, setText } from "../lib/dom";

/** Chrome suppresses `window.confirm` in some contexts, which used to turn a destructive
 *  replacement into a silent one; every consequential action goes through this dialog. */
export function askConfirm(title: string, lines: string[], okLabel?: string): Promise<boolean> {
  const dialog = byId<HTMLDialogElement>("confirmDialog");
  setText(byId("confirmTitle"), title);
  setText(byId("confirmOk"), okLabel || "继续");
  const body = byId("confirmBody");
  body.replaceChildren();
  const list = el("ul");
  for (const line of lines) {
    const item = el("li");
    item.textContent = line;
    list.append(item);
  }
  body.append(list);
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "ok"), { once: true });
  });
}
