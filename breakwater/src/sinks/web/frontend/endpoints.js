// The "Connect" and "View" lists in the sidebar: the Pixelflut endpoints the server advertises (sent
// once in the `hello` message), and the URL of this page.

import { on } from "./connection.js";
import { copyText } from "./util.js";

const endpointsEl = document.getElementById("endpoints");

// Turn an endpoint <li> into a click-to-copy control with a brief "copied ✓" flash.
function makeCopyable(li, text) {
  li.classList.add("copyable");
  li.title = `Click to copy: ${text}`;
  li.addEventListener("click", async () => {
    if (await copyText(text)) {
      li.classList.add("copied");
      clearTimeout(li._copiedTimer);
      li._copiedTimer = setTimeout(() => li.classList.remove("copied"), 1200);
    }
  });
}

// The URL this viewer is reachable at (per-viewer, e.g. localhost vs the public host).
const viewUrl = document.getElementById("view-url");
viewUrl.textContent = location.origin;
makeCopyable(viewUrl, location.origin);

function renderEndpoints(endpoints) {
  endpointsEl.innerHTML = "";
  if (!endpoints || endpoints.length === 0) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = "unknown";
    endpointsEl.appendChild(li);
    return;
  }
  // Build with textContent (not innerHTML) since endpoints can be operator-supplied strings.
  for (const endpoint of endpoints) {
    const li = document.createElement("li");
    li.textContent = endpoint;
    makeCopyable(li, endpoint);
    endpointsEl.appendChild(li);
  }
}

on("hello", (msg) => renderEndpoints(msg.advertised_endpoints));
