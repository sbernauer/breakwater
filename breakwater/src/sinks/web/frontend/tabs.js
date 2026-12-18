// The tabs switching the main area between the canvas and the network map. Only a distributed
// setup (the breakwater-deich collector) has a network to show, so the tabs stay hidden until a
// `stats` message carries cluster information.
//
// The network tab is reachable directly as `#network`, e.g. for a beamer that should only show the
// map.

import { on } from "./connection.js";

const TABS = ["canvas", "network"];

const tabsEl = document.getElementById("tabs");
const buttons = [...tabsEl.querySelectorAll("[data-tab]")];
const views = {
  canvas: document.getElementById("player"),
  network: document.getElementById("network-view"),
};
const changeHandlers = [];

let available = false;
let active = "canvas";

// The tab currently shown.
export function activeTab() {
  return active;
}

// Calls `handler(tab)` whenever another tab is shown.
export function onTabChange(handler) {
  changeHandlers.push(handler);
}

// The tab the URL asks for. We only show it once it is available, until then it's the canvas.
function requestedTab() {
  const tab = location.hash.slice(1);
  return TABS.includes(tab) ? tab : "canvas";
}

function show(tab) {
  if (!available) {
    tab = "canvas";
  }
  if (tab === active) {
    return;
  }
  active = tab;
  for (const button of buttons) {
    const selected = button.dataset.tab === tab;
    button.classList.toggle("active", selected);
    button.setAttribute("aria-selected", selected);
  }
  for (const [name, view] of Object.entries(views)) {
    view.hidden = name !== tab;
  }
  for (const handler of changeHandlers) {
    handler(tab);
  }
}

for (const button of buttons) {
  button.addEventListener("click", () => {
    const tab = button.dataset.tab;
    // Keep the canvas URL free of a hash, it's the default anyway.
    history.replaceState(null, "", tab === "canvas" ? location.pathname + location.search : `#${tab}`);
    show(tab);
  });
}
window.addEventListener("hashchange", () => show(requestedTab()));

on("stats", (msg) => {
  // Doesn't change while we talk to the same server, but we may reconnect to another one.
  const isCluster = !!msg.cluster;
  if (isCluster === available) {
    return;
  }
  available = isCluster;
  tabsEl.hidden = !available;
  show(available ? requestedTab() : "canvas");
});
