const KEY = "xp-client-token";

/** Storage can be unavailable (a private window, an operator-disabled store): the token then
 *  lives in memory for this page instead of failing the script on load. */
export function readToken(): string {
  try {
    return localStorage.getItem(KEY) || "";
  } catch {
    return "";
  }
}

export function writeToken(value: string): void {
  try {
    if (value) localStorage.setItem(KEY, value);
    else localStorage.removeItem(KEY);
  } catch {
    // Memory-only session; the page still works until it is reloaded.
  }
}

let token = readToken();

export function getToken(): string {
  return token;
}

export function setToken(value: string): void {
  token = value;
}
