// The statistics in the sidebar: the stat grid and the list of the top IPs. The server pushes
// them about once a second.

import { on } from "./connection.js";
import { fmtSI, loadSetting, saveSetting } from "./util.js";

const stIps = document.getElementById("st-ips");
const stIpsSplit = document.getElementById("st-ips-split");
const stTraffic = document.getElementById("st-traffic");
const stTotal = document.getElementById("st-total");
const stConns = document.getElementById("st-conns");
const topTraffic = document.getElementById("top-traffic");

function updateStats(s) {
  const v4 = s.ips_v4 || 0;
  const v6 = s.ips_v6 || 0;
  stIps.textContent = v4 + v6;
  stIpsSplit.textContent = `${v4} v4 · ${v6} v6`;
  stConns.textContent = s.connections;
  stTraffic.innerHTML = fmtSI(s.bytes_per_s * 8, "bit/s");
  stTotal.innerHTML = fmtSI(s.bytes, "B");

  // Per-IP rates are computed server-side (`bytes_per_s_for_ip`). Diffing the cumulative
  // `bytes_for_ip` against wall-clock time on the client produced bogus spikes (TBit/s) when
  // the tab is throttled, e.g. on mobile running at <= 1 fps.
  latestStats = s;
  renderTopList();
  // Also available for future views:
  //   s.ips_v4, s.ips_v6, s.fps
}

// How the "Top" list is ranked: "traffic" = current send rate (bytes/s), "total" = cumulative
// bytes, "denied" = denied connection count. Defaults to traffic. The latest stats snapshot is
// cached so toggling re-renders the list immediately instead of waiting for the next (~1/s)
// stats message.
const TOP_SORT_MODES = ["traffic", "total", "denied"];
const savedTopSortMode = loadSetting("topSortMode");
let topSortMode = TOP_SORT_MODES.includes(savedTopSortMode) ? savedTopSortMode : "traffic";
let latestStats = null;
// The IP address the server sees us as, so we can point out our own traffic. Sent in `hello`.
let yourIp = null;

// Top 10 IPs ranked by the selected mode. `bytes_for_ip` already contains both IPv4 and IPv6
// addresses, so they are ranked together in a single list. The per-row metrics shown (rate,
// connections, total) stay the same regardless of mode — only the ranking key changes.
function renderTopList() {
  if (!latestStats) return;
  const rates = latestStats.bytes_per_s_for_ip || {};
  const totals = latestStats.bytes_for_ip || {};
  const conns = latestStats.connections_for_ip || {};
  const denied = latestStats.denied_connections_for_ip || {};

  const rankBy = topSortMode === "total" ? totals
    : topSortMode === "denied" ? denied
    : rates;
  const ranked = Object.entries(rankBy)
    .filter(([, value]) => value > 0)
    .sort((a, b) => b[1] - a[1]);

  // The actual top 10, paired with the rank to display.
  const top = ranked.slice(0, 10).map(([ip], i) => [ip, i + 1]);

  // Append the viewer's own IP if it didn't make the top 10, so that the "you" marker is also
  // visible for the many people who only send a few pixels. It keeps its real rank, so the
  // additional 11th entry doesn't look like a top 10 placement. Note that we can only do this if
  // the client shows up in the current ranking at all - a spectator that never sent a pixel is
  // not part of the statistics.
  const ownRank = ranked.findIndex(([ip]) => ip === yourIp);
  if (ownRank >= top.length) {
    top.push([yourIp, ownRank + 1]);
  }

  if (top.length === 0) {
    const empty = topSortMode === "denied" ? "no denied connections"
      : topSortMode === "total" ? "no data yet"
      : "no traffic currently";
    topTraffic.innerHTML = `<li class="empty">${empty}</li>`;
    return;
  }

  // The accented primary metric reflects the active ranking; the right column shows a
  // complementary figure so each row still carries both traffic and size context in every mode.
  topTraffic.innerHTML = top
    .map(([ip, rank]) => {
      const rate = fmtSI((rates[ip] || 0) * 8, "bit/s");
      const total = fmtSI(totals[ip] || 0, "B");
      let primary, right;
      if (topSortMode === "denied") {
        primary = `${denied[ip] || 0} <small>denied</small>`;
        right = `${total} total`;
      } else if (topSortMode === "total") {
        primary = total;
        right = rate;
      } else {
        primary = rate;
        right = `${total} total`;
      }
      // Point out the viewer's own IP, so everybody can find their own traffic in the list.
      const self = ip === yourIp;

      return `<li${self ? ' class="self"' : ""}>` +
        `<span class="rank">${rank}</span>` +
        `<div class="entry">` +
          `<div class="ip" title="${ip}">${ip}${self ? '<span class="you">you</span>' : ""}</div>` +
          `<div class="meta">` +
            `<span>` +
              `<span class="rate">${primary}</span> ` +
              `<span class="conns">(${conns[ip] || 0} conn)</span>` +
            `</span>` +
            `<span class="total">${right}</span>` +
          `</div>` +
        `</div>` +
      `</li>`;
    })
    .join("");
}

// Wire up the traffic/total switch: persist the mode, update the active button + heading label,
// and re-render straight away from the cached snapshot.
const topSortLabel = document.getElementById("top-sort-label");
const segBtns = document.querySelectorAll(".top-head .seg-btn");
function applyTopSortMode() {
  segBtns.forEach((b) => b.classList.toggle("active", b.dataset.mode === topSortMode));
  topSortLabel.textContent = topSortMode; // "traffic" | "total" | "denied"
}
segBtns.forEach((btn) => {
  btn.addEventListener("click", () => {
    topSortMode = btn.dataset.mode;
    saveSetting("topSortMode", topSortMode);
    applyTopSortMode();
    renderTopList();
  });
});
applyTopSortMode(); // reflect the restored preference on load

on("hello", (msg) => {
  yourIp = msg.your_ip ?? null;
  renderTopList();
});
on("stats", updateStats);
