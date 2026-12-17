/** Typed accessors for the page's own markup.
 *
 * Every id here is written by `index.html` in this project, so a missing one is a build or
 * refactor mistake rather than user input: it throws instead of handing `null` to a caller that
 * would then fail somewhere unrelated.
 */

export function byId<T extends HTMLElement = HTMLElement>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`page markup is missing #${id}`);
  return node as T;
}

export function child(node: Element, selector: string): HTMLElement {
  const found = node.querySelector<HTMLElement>(selector);
  if (!found) throw new Error(`page markup is missing ${selector}`);
  return found;
}

export function el<K extends keyof HTMLElementTagNameMap>(tag: K): HTMLElementTagNameMap[K] {
  return document.createElement(tag);
}

/** Everything the page renders comes from a subscription or a feed, so values enter the DOM as
 *  text, never as markup. They are written only when they changed: an unchanged assignment in a
 *  live region is announced again on every poll. */
export function setText(node: HTMLElement, value: unknown): void {
  const next = String(value ?? "");
  if (node.textContent !== next) node.textContent = next;
}

export function setAttr(node: Element, name: string, value: string): void {
  if (node.getAttribute(name) !== value) node.setAttribute(name, value);
}
