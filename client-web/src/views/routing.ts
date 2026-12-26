import type { Page } from "../context";
import { api } from "../lib/api";
import { byId, el, setText } from "../lib/dom";
import { setFailure, setOutcome, setSuccess } from "../lib/errors";
import { tablerIcon } from "../lib/icons";
import type {
  GroupType,
  ProxyGroup,
  RoutingDetail,
  RoutingMode,
  RoutingReply,
  RoutingSummary,
} from "../lib/types";

const MODE_LABELS: Record<RoutingMode, string> = {
  global: "全局代理",
  rule: "规则分流",
  direct: "全部直连",
};

const MODE_HINTS: Record<RoutingMode, string> = {
  global: "所有 TCP 流量交给 GLOBAL 策略组选中的成员。",
  rule: "按本地规则与订阅规则逐条匹配；规则目标可以是策略组、DIRECT 或 REJECT。",
  direct: "所有 TCP 流量直接从 WAN 出站，不经过隧道。",
};

const GROUP_TYPE_LABELS: Record<GroupType, string> = {
  select: "Select",
  "url-test": "URLTest",
  fallback: "Fallback",
  "load-balance": "LoadBalance",
};

type RoutingTab = "policies" | "rules";

let page: Page;
let savedMode: RoutingMode = "global";
let modeSaving = false;
let rulesLoaded = false;
let rulesLoading = false;
let loading: Promise<boolean> | null = null;
let groups: ProxyGroup[] = [];
let selections: Record<string, string> = {};
let localRules: string[] = [];
let rulesEditing = false;
let rulesDirty = false;
let selectionSaving = false;
let routingMutating = false;
let lastRoutingKey = "";
let globalProxy = false;
let sessionGeneration = 0;
let groupQuery = "";
const collapsed = new Set<string>();
let lastFocusedKey = "";
let focusPending = false;
let loadEpoch = 0;

export function mountRouting(context: Page): void {
  page = context;
  byId("routingEditRules").onclick = () => void startRulesEditing();
  byId("routingSaveRules").onclick = () => void saveRules();
  byId("routingCancelRules").onclick = cancelRulesEditing;
  byId("routingTabPolicies").onclick = () => showTab("policies");
  byId("routingTabRules").onclick = () => showTab("rules");
  const tablist = byId("routingTabPolicies").parentElement;
  tablist?.addEventListener("keydown", (event) => {
    const tabs = [
      byId<HTMLButtonElement>("routingTabPolicies"),
      byId<HTMLButtonElement>("routingTabRules"),
    ];
    const focused = tabs.indexOf(document.activeElement as HTMLButtonElement);
    const current = focused < 0 ? 0 : focused;
    let next: number;
    switch (event.key) {
      case "ArrowRight":
        next = (current + 1) % tabs.length;
        break;
      case "ArrowLeft":
        next = (current + tabs.length - 1) % tabs.length;
        break;
      case "Home":
        next = 0;
        break;
      case "End":
        next = tabs.length - 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    tabs[next].focus();
    showTab(next === 0 ? "policies" : "rules");
  });
  byId<HTMLInputElement>("routingGroupSearch").addEventListener("input", () => {
    groupQuery = byId<HTMLInputElement>("routingGroupSearch").value.trim().toLowerCase();
    renderGroups();
  });
  byId("routingGroups").addEventListener("focusin", (event) => {
    const target = event.target as HTMLElement | null;
    if (target?.dataset.focusKey) lastFocusedKey = target.dataset.focusKey;
  });
  byId("routingToggleAll").onclick = toggleAllGroups;
  showTab("policies");
}

function showTab(tab: RoutingTab): void {
  const policies = byId("routingPoliciesPanel");
  const rules = byId("routingRulesPanel");
  policies.hidden = tab !== "policies";
  rules.hidden = tab !== "rules";
  const policiesTab = byId("routingTabPolicies");
  const rulesTab = byId("routingTabRules");
  policiesTab.classList.toggle("active", tab === "policies");
  rulesTab.classList.toggle("active", tab === "rules");
  policiesTab.setAttribute("aria-selected", String(tab === "policies"));
  rulesTab.setAttribute("aria-selected", String(tab === "rules"));
  policiesTab.tabIndex = tab === "policies" ? 0 : -1;
  rulesTab.tabIndex = tab === "rules" ? 0 : -1;
}

/** A new session must not inherit the previous operator's routing draft. */
export function resetRouting(): void {
  sessionGeneration += 1;
  loadEpoch += 1;
  savedMode = "global";
  modeSaving = false;
  rulesLoaded = false;
  rulesLoading = false;
  loading = null;
  groups = [];
  selections = {};
  localRules = [];
  rulesEditing = false;
  rulesDirty = false;
  selectionSaving = false;
  routingMutating = false;
  lastRoutingKey = "";
  globalProxy = false;
  groupQuery = "";
  lastFocusedKey = "";
  focusPending = false;
  collapsed.clear();
  const search = document.getElementById("routingGroupSearch") as HTMLInputElement | null;
  if (search) search.value = "";
  const rules = document.getElementById("routingRules") as HTMLTextAreaElement | null;
  if (rules) rules.value = "";
  const saveButton = document.getElementById("routingSaveRules") as HTMLButtonElement | null;
  if (saveButton) saveButton.disabled = false;
  const cancelButton = document.getElementById("routingCancelRules") as HTMLButtonElement | null;
  if (cancelButton) cancelButton.disabled = false;
  const editor = document.getElementById("routingRules") as HTMLTextAreaElement | null;
  if (editor) editor.disabled = false;
  const list = document.getElementById("routingGroups");
  if (list) list.replaceChildren();
  showTab("policies");
  setModeRadiosDisabled(false);
  restoreModeRadio();
  updateModeHint(savedMode);
  setText(byId("routingSubscription"), "");
  setText(byId("routingToggleAll"), "全部收起");
  renderRules();
  setOutcome("routingResult", { tone: "info", text: "" });
  setOutcome("routingDiagnostics", { tone: "info", text: "" });
}

export function markRulesDirty(): void {
  rulesDirty = true;
  setOutcome("routingResult", { tone: "info", text: "" });
}

/** Mode options apply immediately, like the proxy-mode switch in Zashboard. */
export function selectRoutingMode(): void {
  if (modeSaving || routingMutating) {
    restoreModeRadio();
    updateModeHint(savedMode);
    return;
  }
  const mode = selectedMode();
  if (mode === savedMode) {
    updateModeHint(mode);
    return;
  }
  void saveMode(mode);
}

async function saveMode(mode: RoutingMode): Promise<void> {
  const generation = sessionGeneration;
  modeSaving = true;
  routingMutating = true;
  setModeRadiosDisabled(true);
  updateModeHint(mode);
  setOutcome("routingResult", { tone: "info", text: "" });
  try {
    let reply: RoutingReply;
    try {
      reply = await api<RoutingReply>("/api/routing", {
        method: "PUT",
        body: JSON.stringify({ mode }),
      });
    } catch (error) {
      if (generation === sessionGeneration) {
        setFailure("routingResult", (error as Error).message, {
          kind: "state",
          message: "路由模式未切换，当前运行配置不变。",
        });
        restoreModeRadio();
      }
      return;
    }
    if (generation !== sessionGeneration) return;
    savedMode = reply.mode ?? mode;
    setSuccess("routingResult", `已切换：${MODE_LABELS[savedMode]}`);
    const failure = await reloadAfterMutation();
    if (generation !== sessionGeneration) return;
    if (failure) {
      setFailure("routingResult", failure, {
        kind: "state",
        message: "路由模式已切换，但刷新页面状态失败，请重试。",
      });
    }
  } finally {
    if (generation === sessionGeneration) {
      modeSaving = false;
      routingMutating = false;
      setModeRadiosDisabled(false);
      restoreModeRadio();
      updateModeHint(savedMode);
      renderGroups();
    }
  }
}

async function reloadAfterMutation(): Promise<string | null> {
  try {
    const status = await page.refresh();
    if (!status) return "无法刷新页面状态";
    if (!(await loadRouting(true, true))) return "无法读取路由规则";
    return null;
  } catch (error) {
    return (error as Error).message;
  }
}

function setModeRadiosDisabled(disabled: boolean): void {
  document.querySelectorAll<HTMLInputElement>('input[name="routingMode"]').forEach((radio) => {
    radio.disabled = disabled;
  });
}

function restoreModeRadio(): void {
  const radio = document.querySelector<HTMLInputElement>(
    `input[name="routingMode"][value="${savedMode}"]`,
  );
  if (radio && !radio.checked) radio.checked = true;
}

function selectedMode(): RoutingMode {
  const checked = document.querySelector<HTMLInputElement>(
    'input[name="routingMode"]:checked',
  );
  const value = checked?.value;
  return value === "rule" || value === "direct" ? value : "global";
}

function updateModeHint(mode: RoutingMode): void {
  setText(
    byId("routingModeHint"),
    `当前方案：${MODE_LABELS[mode]}。${MODE_HINTS[mode]}切换后立即生效。`,
  );
}

function endpointIds(): string[] {
  const endpoints = page.status()?.config.endpoints ?? [];
  return endpoints
    .map((endpoint) => endpoint.id)
    .filter((id, index, all) => id.length > 0 && all.indexOf(id) === index);
}

function endpointSignature(status = page.status()): string {
  return (status?.config.endpoints ?? [])
    .map((endpoint) => `${endpoint.id}:${endpoint.name}:${endpoint.kind}:${endpoint.address}`)
    .join("|");
}

function endpointDisplayName(value: string): string {
  const endpoint = page.status()?.config.endpoints?.find(
    (item) => item.id === value || item.name === value,
  );
  return endpoint?.name || value;
}

function endpointIdFor(value: string): string {
  if (!value) return "";
  const endpoint = page.status()?.config.endpoints?.find(
    (item) => item.id === value || item.name === value,
  );
  return endpoint?.id ?? "";
}

function normalizeEndpointId(value: string): string {
  return endpointIdFor(value) || value;
}

function globalMembers(): string[] {
  const members = [
    ...endpointIds(),
    ...groups.map((group) => group.name),
    "DIRECT",
    "REJECT",
  ];
  if (globalProxy && !members.includes("PROXY")) members.push("PROXY");
  return members;
}

function globalDefaultMember(): string {
  const selected = normalizeEndpointId(page.status()?.config.selected ?? "");
  if (selected) return selected;
  return globalProxy ? "PROXY" : "";
}

function routingKey(routing: RoutingSummary, status = page.status()): string {
  const diagnostics = (routing.diagnostics ?? [])
    .map((item) => `${item.source}:${item.line}:${item.reason}`)
    .join("|");
  return JSON.stringify([
    routing.mode,
    routing.revision ?? 0,
    routing.rules_count ?? 0,
    routing.subscription_rules_count ?? 0,
    routing.groups_count ?? 0,
    diagnostics,
    status?.config.selected ?? "",
    status?.config.subscription?.updated_at ?? "",
    endpointSignature(status),
  ]);
}

function memberKind(member: string): string {
  if (member === "DIRECT") return "直连";
  if (member === "REJECT") return "拒绝";
  if (member === "PROXY") return "当前端点";
  const endpoint = page.status()?.config.endpoints?.find(
    (item) => item.id === member || item.name === member,
  );
  if (endpoint) {
    return endpoint.kind ? `${endpoint.kind} · ${endpoint.address}` : endpoint.address;
  }
  if (groups.some((group) => group.name === member)) return "策略组";
  return "";
}

function renderDiagnostics(diagnostics: RoutingSummary["diagnostics"]): void {
  if (!diagnostics || diagnostics.length === 0) {
    setOutcome("routingDiagnostics", { tone: "info", text: "" });
    return;
  }
  const lines = diagnostics
    .map((item) => `${item.source} 第 ${item.line} 行：${item.reason}`)
    .join("\n");
  setOutcome("routingDiagnostics", {
    tone: "info",
    text: `订阅规则中有 ${diagnostics.length} 项被跳过或归并。`,
    raw: lines,
  });
}

function renderSummary(routing: RoutingSummary): void {
  if (!modeSaving) {
    savedMode = routing.mode;
    restoreModeRadio();
  }
  updateModeHint(selectedMode());
  const subscriptionCount = routing.subscription_rules_count ?? 0;
  setText(
    byId("routingSubscription"),
    subscriptionCount > 0
      ? `订阅规则：${subscriptionCount} 条（订阅刷新时更新，本地规则优先）。`
      : "当前没有订阅规则。",
  );
  renderDiagnostics(routing.diagnostics);
}

function currentMember(group: ProxyGroup): string {
  if (group.type !== "select") return "";
  if (group.name === "GLOBAL") {
    return selections.GLOBAL || globalDefaultMember() || group.proxies[0] || "";
  }
  return (
    selections[group.name] ||
    normalizeEndpointId(group.default_selected ?? "") ||
    group.proxies[0] ||
    ""
  );
}

function allGroups(): ProxyGroup[] {
  const globalGroup: ProxyGroup = {
    name: "GLOBAL",
    type: "select",
    proxies: globalMembers(),
    default_selected: globalDefaultMember() || undefined,
  };
  return [globalGroup, ...groups];
}

function groupMeta(group: ProxyGroup): string {
  if (group.type === "select") return `成员 ${group.proxies.length} 个`;
  if (group.type === "load-balance") {
    return `负载均衡 · ${group.strategy ?? "round-robin"}`;
  }
  const label = group.type === "url-test" ? "自动测速" : "自动回退";
  const parts = [label];
  if (group.url) parts.push(group.url);
  if (group.interval) parts.push(`间隔 ${group.interval}s`);
  return parts.join(" · ");
}

function filteredMembers(group: ProxyGroup): string[] {
  if (!groupQuery || group.name.toLowerCase().includes(groupQuery)) return group.proxies;
  return group.proxies.filter(
    (member) =>
      endpointDisplayName(member).toLowerCase().includes(groupQuery) ||
      member.toLowerCase().includes(groupQuery) ||
      memberKind(member).toLowerCase().includes(groupQuery),
  );
}

function toggleGroup(name: string): void {
  if (collapsed.has(name)) collapsed.delete(name);
  else collapsed.add(name);
  renderGroups();
}

function toggleAllGroups(): void {
  const names = allGroups().map((group) => group.name);
  const everyCollapsed = names.length > 0 && names.every((name) => collapsed.has(name));
  if (everyCollapsed) collapsed.clear();
  else for (const name of names) collapsed.add(name);
  renderGroups();
}

function groupCard(group: ProxyGroup): HTMLElement {
  const isCollapsed = collapsed.has(group.name);
  const selected = currentMember(group);
  const card = el("article");
  card.className = isCollapsed ? "proxy-group collapsed" : "proxy-group";

  const head = el("div");
  head.className = "proxy-group-head";
  const toggle = el("button");
  toggle.type = "button";
  toggle.className = "group-collapse";
  toggle.dataset.focusKey = `group:${group.name}:toggle`;
  toggle.replaceChildren(tablerIcon(isCollapsed ? "chevron-right" : "chevron-down"));
  toggle.setAttribute("aria-expanded", String(!isCollapsed));
  toggle.setAttribute("aria-label", `${isCollapsed ? "展开" : "收起"} ${group.name}`);
  toggle.onclick = () => toggleGroup(group.name);

  const title = el("h3");
  title.className = "proxy-group-title";
  title.textContent = group.name;
  const kind = el("span");
  kind.className = "tag";
  kind.textContent = GROUP_TYPE_LABELS[group.type] ?? group.type;
  head.append(toggle, title, kind);
  card.append(head);

  const currentRow = el("div");
  currentRow.className = "proxy-group-current-row";
  const current = el("span");
  current.className = "proxy-group-current";
  if (group.type === "load-balance") {
    const strategy = group.strategy && group.strategy !== "round-robin" ? group.strategy : "轮询选择";
    current.textContent = `当前：${strategy}`;
  } else if (group.type === "url-test") {
    current.textContent = "当前：自动测速选择";
  } else if (group.type === "fallback") {
    current.textContent = "当前：自动回退选择";
  } else {
    current.textContent = `当前：${selected ? endpointDisplayName(selected) : "（未选择）"}`;
  }
  currentRow.append(current);
  if (selected) {
    const meta = el("span");
    meta.className = "proxy-group-current-meta";
    meta.textContent = memberKind(selected);
    currentRow.append(meta);
  }
  card.append(currentRow);

  const meta = el("p");
  meta.className = "proxy-group-meta";
  meta.textContent = groupMeta(group);
  card.append(meta);

  if (isCollapsed) return card;

  const members = filteredMembers(group);
  const grid = el("div");
  grid.className = "proxy-grid";
  if (members.length === 0) {
    const empty = el("span");
    empty.className = "hint";
    empty.textContent = groupQuery ? "没有匹配的成员" : "无可用成员";
    grid.append(empty);
  }
  for (const member of members) {
    const isSelected = member === selected;
    const metaText = memberKind(member);
    const tile = group.type === "select" ? el("button") : el("span");
    if (group.type === "select") {
      const button = tile as HTMLButtonElement;
      button.type = "button";
      button.disabled = selectionSaving || routingMutating;
      button.dataset.focusKey = `member:${group.name}:${member}`;
      button.setAttribute("aria-pressed", String(isSelected));
      button.onclick = () => void chooseMember(group.name, member);
    }
    tile.className = [
      "proxy-tile",
      group.type === "select" ? "" : "readonly",
      isSelected ? "selected" : "",
      metaText === "策略组" ? "is-group" : "",
    ]
      .filter(Boolean)
      .join(" ");

    const top = el("span");
    top.className = "proxy-tile-top";
    const name = el("span");
    name.className = "proxy-tile-name";
    name.textContent = endpointDisplayName(member);
    const check = el("span");
    check.className = "proxy-tile-check";
    if (isSelected) check.append(tablerIcon("check"));
    top.append(name, check);
    const detail = el("span");
    detail.className = "proxy-tile-meta";
    detail.textContent = metaText;
    tile.append(top, detail);
    grid.append(tile);
  }
  card.append(grid);
  return card;
}

function renderGroups(): void {
  const list = byId("routingGroups");
  const active = document.activeElement as HTMLElement | null;
  if (active && list.contains(active) && active.dataset.focusKey) {
    lastFocusedKey = active.dataset.focusKey;
    focusPending = true;
  } else if (active && active !== document.body && active !== document.documentElement) {
    focusPending = false;
  }
  list.replaceChildren();
  const visible = allGroups().filter((group) => {
    if (!groupQuery) return true;
    if (group.name.toLowerCase().includes(groupQuery)) return true;
    return filteredMembers(group).length > 0;
  });
  if (visible.length === 0) {
    const empty = el("p");
    empty.className = "muted";
    empty.textContent = "没有匹配的策略组或节点。";
    list.append(empty);
  } else {
    for (const group of visible) list.append(groupCard(group));
  }
  const names = allGroups().map((group) => group.name);
  const everyCollapsed = names.length > 0 && names.every((name) => collapsed.has(name));
  setText(byId("routingToggleAll"), everyCollapsed ? "全部展开" : "全部收起");
  if (focusPending && lastFocusedKey) {
    const target = Array.from(list.querySelectorAll<HTMLElement>("[data-focus-key]")).find(
      (element) => element.dataset.focusKey === lastFocusedKey,
    );
    if (target && !(target instanceof HTMLButtonElement && target.disabled)) {
      target.focus();
      focusPending = false;
    } else if (!routingMutating) {
      lastFocusedKey = "";
      focusPending = false;
    }
  }
}

async function chooseMember(groupName: string, member: string): Promise<void> {
  if (selectionSaving || routingMutating) return;
  const generation = sessionGeneration;
  const next = { ...selections, [groupName]: member };
  selectionSaving = true;
  routingMutating = true;
  renderGroups();
  setOutcome("routingResult", { tone: "info", text: "" });
  try {
    try {
      const payload: Record<string, unknown> = {
        group_selections: { [groupName]: member },
      };
      if (groupName === "GLOBAL") {
        const endpointId = endpointIdFor(member);
        if (endpointId) payload.selected = endpointId;
      }
      await api<RoutingReply>("/api/routing", {
        method: "PUT",
        body: JSON.stringify(payload),
      });
    } catch (error) {
      if (generation === sessionGeneration) {
        setFailure("routingResult", (error as Error).message, {
          kind: "state",
          message: "策略组选择未保存，当前运行配置不变。",
        });
      }
      return;
    }
    if (generation !== sessionGeneration) return;
    selections = next;
    setSuccess("routingResult", `已切换 ${groupName} → ${endpointDisplayName(member)}`);
    const failure = await reloadAfterMutation();
    if (generation !== sessionGeneration) return;
    if (failure) {
      setFailure("routingResult", failure, {
        kind: "state",
        message: "策略组选择已保存，但刷新页面状态失败，请重试。",
      });
    }
  } finally {
    if (generation === sessionGeneration) {
      selectionSaving = false;
      routingMutating = false;
      renderGroups();
    }
  }
}

function renderRules(): void {
  const view = byId("routingRulesView");
  const editor = byId("routingRulesEditor");
  const editButton = byId<HTMLButtonElement>("routingEditRules");
  view.hidden = rulesEditing;
  editor.hidden = !rulesEditing;
  editButton.hidden = rulesEditing;
  setText(
    view,
    localRules.length > 0 ? localRules.join("\n") : "（没有本地规则，未命中规则时直连。）",
  );
}

async function startRulesEditing(): Promise<void> {
  if (routingMutating) return;
  const generation = sessionGeneration;
  if (!rulesLoaded) {
    await loadRouting(true);
    if (generation !== sessionGeneration || !rulesLoaded || routingMutating) return;
  }
  rulesEditing = true;
  rulesDirty = false;
  byId<HTMLTextAreaElement>("routingRules").value = localRules.join("\n");
  renderRules();
  byId<HTMLTextAreaElement>("routingRules").focus();
}

function cancelRulesEditing(): void {
  if (routingMutating) return;
  rulesEditing = false;
  rulesDirty = false;
  renderRules();
  byId<HTMLButtonElement>("routingEditRules").focus();
  void loadRouting(true, true);
}

async function saveRules(): Promise<void> {
  if (routingMutating) return;
  const generation = sessionGeneration;
  if (!rulesLoaded) {
    await loadRouting(true);
    if (generation !== sessionGeneration || !rulesLoaded || routingMutating) return;
  }
  const rules = byId<HTMLTextAreaElement>("routingRules")
    .value.split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  const button = byId<HTMLButtonElement>("routingSaveRules");
  const editor = byId<HTMLTextAreaElement>("routingRules");
  const cancel = byId<HTMLButtonElement>("routingCancelRules");
  button.disabled = true;
  editor.disabled = true;
  cancel.disabled = true;
  routingMutating = true;
  setOutcome("routingResult", { tone: "info", text: "" });
  let saved = false;
  try {
    try {
      await api<RoutingReply>("/api/routing", {
        method: "PUT",
        body: JSON.stringify({ rules }),
      });
    } catch (error) {
      if (generation === sessionGeneration) {
        setFailure("routingResult", (error as Error).message, {
          kind: "input",
          message: "本地规则未保存，当前运行配置不变。",
        });
      }
      return;
    }
    if (generation !== sessionGeneration) return;
    localRules = rules;
    rulesEditing = false;
    rulesDirty = false;
    saved = true;
    setSuccess("routingResult", `已保存本地规则：${rules.length} 条`);
    const failure = await reloadAfterMutation();
    if (generation !== sessionGeneration) return;
    if (failure) {
      setFailure("routingResult", failure, {
        kind: "state",
        message: "本地规则已保存，但刷新页面状态失败，请重试。",
      });
    }
  } finally {
    if (generation === sessionGeneration) {
      routingMutating = false;
      button.disabled = false;
      editor.disabled = false;
      cancel.disabled = false;
      renderRules();
      renderGroups();
      if (saved) byId<HTMLButtonElement>("routingEditRules").focus();
    }
  }
}

async function loadRouting(force = false, preserveResult = false): Promise<boolean> {
  if (loading && !force) return loading;
  if (rulesLoaded && !force) return true;
  const generation = sessionGeneration;
  const epoch = ++loadEpoch;
  const statusSnapshot = page.status();
  rulesLoading = true;
  let promise!: Promise<boolean>;
  promise = (async () => {
    try {
      const detail = await api<RoutingDetail>("/api/routing");
      if (generation !== sessionGeneration || epoch !== loadEpoch) return false;
      rulesLoaded = true;
      if (!rulesDirty) {
        localRules = detail.rules || [];
        if (rulesEditing) {
          byId<HTMLTextAreaElement>("routingRules").value = localRules.join("\n");
        }
      }
      groups = (detail.proxy_groups || []).map((group) => ({
        ...group,
        proxies: group.proxies.map(normalizeEndpointId),
        default_selected: group.default_selected
          ? normalizeEndpointId(group.default_selected)
          : undefined,
      }));
      selections = Object.fromEntries(
        Object.entries(detail.group_selections || {}).map(([name, value]) => [
          name,
          normalizeEndpointId(value),
        ]),
      );
      globalProxy = detail.global_proxy === true;
      lastRoutingKey = routingKey(detail, statusSnapshot);
      renderRules();
      renderGroups();
      renderSummary(detail);
      return true;
    } catch (error) {
      if (generation !== sessionGeneration || epoch !== loadEpoch) return false;
      rulesLoaded = false;
      if (!preserveResult) {
        setFailure("routingResult", (error as Error).message, {
          kind: "transport",
          message: "无法读取本地路由规则，保存前请重试。",
        });
      }
      return false;
    } finally {
      if (loading === promise) {
        rulesLoading = false;
        loading = null;
      }
    }
  })();
  loading = promise;
  return promise;
}

export function renderRouting(routing: RoutingSummary | undefined): void {
  if (!routing) return;
  const key = routingKey(routing);
  if (
    rulesLoaded &&
    !selectionSaving &&
    !routingMutating &&
    !rulesLoading &&
    key !== lastRoutingKey
  ) {
    void loadRouting(true);
  }
  renderSummary(routing);
  if (!rulesLoaded && !rulesLoading) {
    void loadRouting();
  }
}
