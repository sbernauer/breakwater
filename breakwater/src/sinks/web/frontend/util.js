// Small helpers used by several modules.

// Identifies this page to the server, which counts the traffic of both of its websockets as one
// viewer on the network map. `crypto.randomUUID` would need a secure context, but the UI is often
// served over plain http.
export const viewerId = Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, "0")).join("");

// The URL of the websocket at `path` on the server this page was loaded from.
export function wsUrl(path) {
  return `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}${path}`;
}

// Format a number with decimal SI prefixes (matches the server's number formatting).
export function fmtSI(n, unit) {
  const prefixes = ["", "k", "M", "G", "T", "P", "E"];
  let i = 0;
  while (n >= 1000 && i < prefixes.length - 1) { n /= 1000; i++; }
  const value = i === 0 ? n.toString() : n.toFixed(1);
  return `${value} <small>${prefixes[i]}${unit}</small>`;
}

// Read and write the viewer's preferences. `localStorage` throws when the browser blocks storage,
// e.g. when all cookies are blocked; then the preferences just aren't remembered across reloads,
// instead of the exception stopping the rest of the page from loading.
export function loadSetting(key) {
  try {
    return localStorage.getItem(key);
  } catch (e) {
    return null;
  }
}

export function saveSetting(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch (e) { /* not remembered, see `loadSetting` */ }
}

// Copy `text` to the clipboard. The async Clipboard API only works in secure contexts (https or
// localhost); breakwater is often viewed over plain http on a LAN, so fall back to the legacy
// textarea + execCommand path there. Returns whether the copy succeeded.
export async function copyText(text) {
  if (navigator.clipboard && window.isSecureContext) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch (e) { /* fall through to the legacy path */ }
  }
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    document.body.removeChild(ta);
    return ok;
  } catch (e) {
    return false;
  }
}
