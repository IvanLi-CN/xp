import "./styles/page.css";
import type { ApiStatus, LoginReply } from "./lib/types";
import { setUnauthorizedHandler } from "./lib/api";
import { byId, setAttr, setText } from "./lib/dom";
import { getToken, setToken, writeToken } from "./lib/session";
import { refresh, startPolling, stopPolling } from "./poll";
import { ui } from "./state";
import { detectKind, exportEndpoints, importPaste, mountImport } from "./views/import";
import { buildMetrics } from "./views/metrics";
import { mountEndpoints } from "./views/endpoints";
import {
  markModeDirty,
  markRulesDirty,
  mountRouting,
  resetRouting,
  saveRouting,
} from "./views/routing";
import {
  markEveryDirty,
  markUrlDirty,
  mountSubscription,
  pullSubscription,
  saveInterval,
} from "./views/subscription";
import { checkUpgradeForm, mountUpgrade, runUpgrade } from "./views/upgrade";

const page = {
  refresh,
  status: (): ApiStatus | null => ui.lastStatus,
};

mountEndpoints(page);
mountRouting(page);
mountSubscription(page);
mountImport(page);
mountUpgrade(page);
setUnauthorizedHandler(() => authLost());

function showSession(visible: boolean): void {
  byId("login").hidden = visible;
  byId("app").hidden = !visible;
  byId("refreshBtn").hidden = !visible;
  byId("logoutBtn").hidden = !visible;
}

/** A rotated or expired token used to delete the session with no explanation: say why first. */
function authLost(): void {
  writeToken("");
  setToken("");
  resetRouting();
  stopPolling();
  showSession(false);
  byId("loginErr").textContent = "会话令牌无效，请重新输入。";
  byId<HTMLInputElement>("token").focus();
}

function logout(): void {
  writeToken("");
  setToken("");
  resetRouting();
  stopPolling();
  showSession(false);
  byId("loginErr").textContent = "";
  const input = byId<HTMLInputElement>("token");
  input.value = "";
  input.type = "password";
  setAttr(byId("tokenShow"), "aria-pressed", "false");
  setText(byId("tokenShow"), "显示");
  input.focus();
}

async function login(): Promise<void> {
  const input = byId<HTMLInputElement>("token");
  const button = byId<HTMLButtonElement>("loginBtn");
  const candidate = input.value.trim();
  if (button.disabled) return;
  byId("loginErr").textContent = "";
  button.disabled = true;
  try {
    const response = await fetch("/api/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ token: candidate }),
      // A dropped connection used to leave the form looking inert; bound the wait instead.
      signal: AbortSignal.timeout(30_000),
    });
    // A 503 (the daemon's connection cap) and a 400 are not a wrong token, and a non-JSON
    // body must not reach the operator as a parser message.
    const body = (await response.json().catch(() => ({
      ok: false,
      error: `HTTP ${response.status}`,
    }))) as LoginReply;
    if (!body.ok && body.error) throw new Error(body.error);
    if (!body.ok) throw new Error("令牌不正确，请从 /etc/xp-client/token 重新读取。");
    setToken(candidate);
    writeToken(candidate);
    showSession(true);
    resetRouting();
    await refresh();
    // Without this a fresh login shows one snapshot and then freezes: only the page-load
    // path used to start the interval.
    if (getToken() && !document.hidden) startPolling();
  } catch (error) {
    const name = error instanceof Error ? error.name : "";
    byId("loginErr").textContent =
      name === "TimeoutError" || name === "AbortError"
        ? "登录请求超时：路由器没有响应，请稍后重试。"
        : (error as Error).message;
  } finally {
    button.disabled = false;
  }
}

byId("loginBtn").onclick = () => void login();
byId<HTMLInputElement>("token").addEventListener("keydown", (event) => {
  if (event.key === "Enter") void login();
});
byId("tokenShow").onclick = () => {
  const input = byId<HTMLInputElement>("token");
  const shown = input.type === "text";
  input.type = shown ? "password" : "text";
  setAttr(byId("tokenShow"), "aria-pressed", shown ? "false" : "true");
  setText(byId("tokenShow"), shown ? "显示" : "隐藏");
};
byId("logoutBtn").onclick = logout;
byId("refreshBtn").onclick = () => void refresh();
byId("importBtn").onclick = () => void importPaste();
byId<HTMLTextAreaElement>("importText").addEventListener("input", () => {
  const guess = detectKind(byId<HTMLTextAreaElement>("importText").value);
  if (!guess) return;
  const radio = document.querySelector<HTMLInputElement>(
    `input[name="importKind"][value="${guess}"]`,
  );
  if (radio && !radio.checked) radio.checked = true;
});
byId("exportBtn").onclick = exportEndpoints;
byId("subBtn").onclick = () => void pullSubscription();
byId("subEveryBtn").onclick = () => void saveInterval();
byId<HTMLInputElement>("subUrl").addEventListener("input", markUrlDirty);
byId<HTMLInputElement>("subEvery").addEventListener("input", markEveryDirty);
document
  .querySelectorAll<HTMLInputElement>('input[name="routingMode"]')
  .forEach((input) => input.addEventListener("change", markModeDirty));
byId<HTMLTextAreaElement>("routingRules").addEventListener("input", markRulesDirty);
byId("routingBtn").onclick = () => void saveRouting();
byId<HTMLInputElement>("upBinary").addEventListener("input", checkUpgradeForm);
byId<HTMLInputElement>("upSha").addEventListener("input", checkUpgradeForm);
byId("upBtn").onclick = () => void runUpgrade();

// A hidden tab has no reason to keep sampling a router's counters.
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    stopPolling();
    return;
  }
  // A signed-out page has nothing to sample. Polling here used to send a request without a
  // token and report the consequence as an invalid session.
  if (!getToken()) return;
  void refresh();
  // `refresh` resolves even when the first status request was rejected, and a signed-out
  // page must not re-arm the interval.
  if (getToken()) startPolling();
});

buildMetrics();
checkUpgradeForm();
setText(byId("host"), location.host);
document.title = `xp-client · ${location.host}`;
if (getToken()) {
  showSession(true);
  void refresh();
  if (!document.hidden) startPolling();
} else {
  showSession(false);
}
