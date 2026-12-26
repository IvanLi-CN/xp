/** Inline Tabler icons for the embedded client page.
 *
 * The console uses `@iconify-json/tabler` through `@iconify/react`; this page ships as a single
 * self-contained HTML document, so it keeps only the paths it renders. Path data matches the
 * `tabler` icon set (24x24, 2px stroke, round caps and joins).
 */
const TABLER_PATHS = {
  "chevron-down": "m6 9l6 6l6-6",
  "chevron-right": "m9 6l6 6l-6 6",
  check: "m5 12l5 5L20 7",
} as const;

export type TablerIconName = keyof typeof TABLER_PATHS;

export function tablerIcon(name: TablerIconName, className = "icon"): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "2");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("class", className);
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", TABLER_PATHS[name]);
  svg.append(path);
  return svg;
}
