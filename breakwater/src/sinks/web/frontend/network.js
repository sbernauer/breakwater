// The network map: the Pixelflut clients, the workers they send their pixels to, the collector that
// gathers the bands the workers merge, and the viewers watching it in the web UI, plus the traffic
// between them. Only shown for a distributed setup (breakwater-deich), see `tabs.js`.
//
// For the workers, the viewers and the web sink's compression the server sends cumulative counters
// together with its clock, so we compute the rates here, over the last few snapshots. The clients'
// rates come ready-made from the workers' own statistics.

import { on, onConnectionChange } from "./connection.js";
import { activeTab, onTabChange } from "./tabs.js";
import { viewerId } from "./util.js";

const SVG_NS = "http://www.w3.org/2000/svg";

// The rates are computed over this many snapshots, i.e. about as many seconds.
const RATE_WINDOW = 4;
// At most this many clients (viewers) get a node of their own, the others share one.
const MAX_CLIENTS = 20;
const MAX_VIEWERS = 20;
// How busy a worker is: the share of the time the collector spends receiving its bands. Close to
// 100%, its bands can't arrive at the full rate any more, whether the network, the worker or the
// collector is the bottleneck.
const LOAD = { warning: 0.6, critical: 0.85 };
// Whether a worker's bands arrive in time: less than this share of the frame rate arriving, or a
// latency of this many frame periods, is a warning (critical).
const DELIVERY = { warning: { fps: 0.95, periods: 1 }, critical: { fps: 0.5, periods: 2 } };

// Layout, in CSS pixels.
// Below this the map scrolls instead of squashing the cards.
const MIN_WIDTH = 1000;
const MIN_HEIGHT = 480;
const PAD = 20;
const TOP = 40; // room for the column titles
const CLIENT_H = 32;
const CLIENT_GAP = 6;
const WORKER_H = 168;
const WORKER_H_COMPACT = 58;
const WORKER_GAP = 16;
const COLLECTOR_H = 184;
const VIEWER_H = 26;
const VIEWER_GAP = 6;

// Traffic is a magnitude, so it gets one hue, from dark (about 1 Mbit/s, close to the surface) to
// light (10 Gbit/s and more).
const TRAFFIC_RAMP = [
  "#0f4a96", "#1757ac", "#1b64be", "#2370cd", "#257de0", "#338ced",
  "#519ced", "#6aabf1", "#84b9f3", "#9dc8f7", "#b6d5f8",
];
const IDLE_COLOR = "#3a3a3a";
// Health is a state, so it gets the status colours - always together with a shape (see
// `.status-mark`) and a label, never on their own.
const STATUSES = ["ok", "warning", "critical"];
const STATUS_COLOR = { ok: "#0aac23", warning: "#fbb315", critical: "#dc3c3d", unknown: "#666666", none: IDLE_COLOR };
const LOAD_LABEL = {
  ok: `under ${percent(LOAD.warning)} busy`,
  warning: `${percent(LOAD.warning)} to ${percent(LOAD.critical)} busy`,
  critical: `${percent(LOAD.critical)} busy or more`,
  unknown: "measuring",
};
const DELIVERY_LABEL = {
  ok: "all bands in time",
  warning: "some bands missing or late",
  critical: "most bands missing or very late",
  unknown: "measuring",
  // A worker that merges no rows sends the collector no band, only its statistics.
  none: "merges no rows, sends no band",
};

const view = document.getElementById("network-view");
const kpisEl = document.getElementById("net-kpis");
const stage = document.getElementById("net-stage");
const canvasEl = document.getElementById("net-canvas");
const svg = document.getElementById("net-edges");
const nodesLayer = document.getElementById("net-nodes");
const emptyEl = document.getElementById("net-empty");
const tooltip = document.getElementById("net-tooltip");
const legendEl = document.getElementById("net-legend");
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");

let yourIp = null;
let resolution = null;
// The latest snapshot plus the rates we derived for its workers, viewers and compression.
let latest = null;
// The last few counter snapshots the rates are computed from, see `counterWindow`.
const workerHistory = new Map();
const viewerHistory = new Map();
const compressionHistory = new Map();
const renderHistory = new Map();

// What's on screen, keyed by node and edge keys, see `buildModel`.
const nodes = new Map();
const edges = new Map();
const columnTitles = {};
// The node or edge that is hovered or focused: it and its neighbours are highlighted.
let focusKey = null;
// Set when the edges have to follow nodes that got new positions or sizes.
let geometryDirty = false;
// The clients (viewers) in the order they were shown last time, see `stickyOrder`.
let clientOrder = [];
let viewerOrder = [];

// =====================================================================
// Data
// =====================================================================

on("hello", (msg) => {
  yourIp = msg.your_ip ?? null;
  resolution = { width: msg.width, height: msg.height };
});

on("stats", (msg) => {
  if (!msg.cluster) {
    return;
  }
  const { timestamp_ns: timestamp, fps, workers, collector_band: collectorBand } = msg.cluster;
  forgetOthers(workerHistory, workers.map((w) => w.id));
  // Only sent while the web sink runs, see `web_stats.rs`.
  const web = msg.web ?? { timestamp_ns: 0, viewers: [], compression: null };
  forgetOthers(viewerHistory, web.viewers.map((v) => v.id));
  latest = {
    stats: msg,
    fps,
    timestamp,
    collectorBand,
    webTimestamp: web.timestamp_ns,
    workers: workers.map((w) => {
      const rates = workerRates(w, timestamp);
      // A worker sends the collector its merged band, or its pixels of the rows the collector
      // merges itself when no worker has a merge weight.
      const sendsBands = w.band !== null || collectorBand !== null;
      const delivery = sendsBands ? deliveryStatus(rates, fps) : "none";
      return { ...w, rates, sendsBands, load: loadStatus(rates), delivery };
    }),
    viewers: web.viewers.map((v) => ({ ...v, rates: viewerRates(v, web.timestamp_ns) })),
    compression: web.compression && compressionRates(web.compression, web.timestamp_ns),
    render: renderRates(msg.cluster, timestamp),
  };
  if (isShown()) {
    render();
  }
});

function forgetOthers(histories, keys) {
  const keep = new Set(keys);
  for (const key of histories.keys()) {
    if (!keep.has(key)) {
      histories.delete(key);
    }
  }
}

// Adds `snapshot` (cumulative counters, its `timestamp` on the server's clock and when the counters
// started, `connected_since_ns`) to the last `RATE_WINDOW` snapshots of `key`. Returns the oldest and
// newest of them and the seconds in between, `null` until there are two. Measuring on the server's
// clock keeps a throttled browser tab from distorting the rates.
function counterWindow(histories, key, snapshot) {
  let snapshots = histories.get(key);
  // A reconnect starts the counters from zero.
  if (!snapshots || snapshots[0].connected_since_ns !== snapshot.connected_since_ns) {
    snapshots = [];
    histories.set(key, snapshots);
  }
  snapshots.push(snapshot);
  if (snapshots.length > RATE_WINDOW) {
    snapshots.shift();
  }
  const first = snapshots[0];
  const last = snapshots[snapshots.length - 1];
  const seconds = (last.timestamp - first.timestamp) / 1e9;
  if (seconds <= 0) {
    return null;
  }
  const delta = (field) => last[field] - first[field];
  return { delta, seconds };
}

function workerRates(worker, timestamp) {
  const span = counterWindow(workerHistory, worker.id, {
    timestamp,
    connected_since_ns: worker.connected_since_ns,
    frames: worker.frames,
    frame_bytes: worker.frame_bytes,
    recv_ns: worker.recv_ns,
    latency_ns: worker.latency_ns,
  });
  if (!span) {
    return null;
  }
  const { delta, seconds } = span;
  const frames = delta("frames");
  return {
    fps: frames / seconds,
    bitsPerSecond: (delta("frame_bytes") * 8) / seconds,
    busy: delta("recv_ns") / 1e9 / seconds,
    latencyNs: frames > 0 ? delta("latency_ns") / frames : null,
    recvNs: frames > 0 ? delta("recv_ns") / frames : null,
  };
}

function viewerRates(viewer, timestamp) {
  const span = counterWindow(viewerHistory, viewer.id, {
    timestamp,
    connected_since_ns: viewer.connected_since_ns,
    frames: viewer.frames,
    frame_bytes: viewer.frame_bytes,
    skipped_frames: viewer.skipped_frames,
    json_bytes: viewer.json_bytes,
  });
  if (!span) {
    return null;
  }
  const { delta, seconds } = span;
  const frames = delta("frames");
  const skipped = delta("skipped_frames");
  return {
    fps: frames / seconds,
    bitsPerSecond: ((delta("frame_bytes") + delta("json_bytes")) * 8) / seconds,
    jsonBitsPerSecond: (delta("json_bytes") * 8) / seconds,
    skippedShare: frames + skipped > 0 ? skipped / (frames + skipped) : 0,
  };
}

// The collector merges the new bands and draws its canvas up to `fps` times a second.
function renderRates({ renders, render_ns: renderNs }, timestamp) {
  const span = counterWindow(renderHistory, "render", { timestamp, connected_since_ns: 0, renders, render_ns: renderNs });
  if (!span) {
    return null;
  }
  const { delta, seconds } = span;
  const count = delta("renders");
  return {
    fps: count / seconds,
    timeNs: count > 0 ? delta("render_ns") / count : null,
    // Same meaning as for the workers, see `LOAD`: close to 100%, it can't render at the full rate.
    busy: delta("render_ns") / 1e9 / seconds,
  };
}

// The web sink compresses each frame once for all viewers.
function compressionRates(compression, timestamp) {
  const span = counterWindow(compressionHistory, "web", { timestamp, connected_since_ns: 0, ...compression });
  if (!span) {
    return null;
  }
  const { delta, seconds } = span;
  const frames = delta("frames");
  return {
    fps: frames / seconds,
    timeNs: frames > 0 ? delta("compress_ns") / frames : null,
    ratio: delta("compressed_bytes") > 0 ? delta("raw_bytes") / delta("compressed_bytes") : null,
    frameBytes: frames > 0 ? delta("compressed_bytes") / frames : null,
    // Share of the time spent compressing: close to 100% means it can't keep up with the frame rate.
    load: delta("compress_ns") / 1e9 / seconds,
  };
}

function loadStatus(rates) {
  if (!rates) {
    return "unknown";
  }
  if (rates.busy >= LOAD.critical) {
    return "critical";
  }
  return rates.busy >= LOAD.warning ? "warning" : "ok";
}

// A band that misses its turn isn't lost: the next one contains its pixels, as every band is a full
// snapshot of its rows. Missing or late bands delay the pixels on the canvas.
function deliveryStatus(rates, targetFps) {
  if (!rates) {
    return "unknown";
  }
  const periods = (rates.latencyNs ?? 0) / (1e9 / targetFps);
  const below = ({ fps, periods: late }) => rates.fps < targetFps * fps || periods >= late;
  if (below(DELIVERY.critical)) {
    return "critical";
  }
  return below(DELIVERY.warning) ? "warning" : "ok";
}

// The clients of all workers, with their traffic and connections per worker, loudest first, see
// `stickyOrder`.
function collectClients(workers) {
  const clients = new Map();
  for (const worker of workers) {
    for (const [ip, connections] of Object.entries(worker.connections_for_ip)) {
      addClientLink(clients, ip, worker.id, 0, connections);
    }
    for (const [ip, bytesPerSecond] of Object.entries(worker.bytes_per_s_for_ip)) {
      addClientLink(clients, ip, worker.id, bytesPerSecond, 0);
    }
  }
  const list = stickyOrder([...clients.values()], (c) => c.ip, (c) => c.bytesPerSecond, clientOrder);
  clientOrder = list.map((c) => c.ip);
  return list;
}

// Adds traffic and connections of the client `ip` to `workerId` into `clients`.
function addClientLink(clients, ip, workerId, bytesPerSecond, connections) {
  if (!clients.has(ip)) {
    clients.set(ip, { ip, bytesPerSecond: 0, connections: 0, perWorker: new Map() });
  }
  const client = clients.get(ip);
  if (!client.perWorker.has(workerId)) {
    client.perWorker.set(workerId, { bytesPerSecond: 0, connections: 0 });
  }
  const link = client.perWorker.get(workerId);
  client.bytesPerSecond += bytesPerSecond;
  client.connections += connections;
  link.bytesPerSecond += bytesPerSecond;
  link.connections += connections;
}

// Sorts `items` loudest first - roughly: an item only passes the one above it once it is clearly
// louder, so that items at about the same rate don't swap places every second. `previous` are the
// keys in the order shown last time.
function stickyOrder(items, keyOf, rateOf, previous) {
  const rank = new Map(previous.map((key, i) => [key, i]));
  // Start from the last order, new items after the known ones, the loudest first.
  const list = items.sort((a, b) => (rank.get(keyOf(a)) ?? Infinity) - (rank.get(keyOf(b)) ?? Infinity)
    || rateOf(b) - rateOf(a)
    || keyOf(a).localeCompare(keyOf(b), undefined, { numeric: true }));
  const clearlyLouder = (a, b) => rateOf(a) > rateOf(b) * 1.25;
  for (let i = 1; i < list.length; i++) {
    for (let j = i; j > 0 && clearlyLouder(list[j], list[j - 1]); j--) {
      [list[j - 1], list[j]] = [list[j], list[j - 1]];
    }
  }
  return list;
}

// Keeps the first `limit` items and merges the rest into one item with `merge(rest)`. The item
// `pinned` picks (the viewer's own one) is kept in any case.
function fold(list, limit, merge, pinned) {
  if (list.length <= limit) {
    return list;
  }
  const shown = list.slice(0, limit - 1);
  const rest = list.slice(limit - 1);
  const own = rest.findIndex(pinned);
  if (own >= 0 && shown.length > 0) {
    rest.push(shown.pop());
    shown.push(...rest.splice(own, 1));
  }
  return [...shown, merge(rest)];
}

// =====================================================================
// Layout: clients | workers | collector | viewers
// =====================================================================

function buildModel(width, height) {
  const W = Math.max(MIN_WIDTH, width);
  const H = Math.max(MIN_HEIGHT, height);
  const availH = H - TOP - PAD;
  const clientW = clamp(W * 0.17, 190, 240);
  const workerW = clamp(W * 0.21, 200, 290);
  const collectorW = clamp(W * 0.18, 220, 260);
  const viewerW = clamp(W * 0.15, 190, 230);
  // Equal gaps between the four columns.
  const gap = (W - 2 * PAD - clientW - workerW - collectorW - viewerW) / 3;
  const clientX = PAD;
  const workerX = clientX + clientW + gap;
  const collectorX = workerX + workerW + gap;
  const viewerX = collectorX + collectorW + gap;

  const model = { nodes: [], edges: [], width: W, height: H, columns: { clientX, workerX, collectorX, viewerX } };
  // Stacks `count` boxes of height `h` vertically centered, returns their tops.
  const stack = (count, h, gap) => {
    const total = count * h + Math.max(0, count - 1) * gap;
    model.height = Math.max(model.height, TOP + total + PAD);
    const top = TOP + Math.max(0, (availH - total) / 2);
    return Array.from({ length: count }, (_, i) => top + i * (h + gap));
  };

  // Workers, sorted by address, so that they stay in place.
  const workers = [...latest.workers].sort((a, b) => hostOf(a.address).localeCompare(hostOf(b.address), undefined, { numeric: true })
    || a.id.localeCompare(b.id));
  const compact = workers.length * WORKER_H + (workers.length - 1) * WORKER_GAP > availH;
  const workerH = compact ? WORKER_H_COMPACT : WORKER_H;
  stack(workers.length, workerH, WORKER_GAP).forEach((y, i) => {
    model.nodes.push({ key: `w:${workers[i].id}`, kind: "worker", data: workers[i], compact, x: workerX, y, w: workerW, h: workerH });
  });

  // Clients and viewers: as many as fit, the rest share one node.
  const fit = (h, gap) => Math.max(1, Math.floor((availH + gap) / (h + gap)));
  const clients = collectClients(workers);
  const shown = fold(clients, Math.min(MAX_CLIENTS, fit(CLIENT_H, CLIENT_GAP)), (rest) => {
    const merged = new Map();
    for (const c of rest) {
      for (const [id, link] of c.perWorker) {
        addClientLink(merged, null, id, link.bytesPerSecond, link.connections);
      }
    }
    const others = merged.get(null) ?? { ip: null, bytesPerSecond: 0, connections: 0, perWorker: new Map() };
    return { ...others, count: rest.length };
  }, (c) => c.ip === yourIp);
  stack(shown.length, CLIENT_H, CLIENT_GAP).forEach((y, i) => {
    const c = shown[i];
    const key = c.ip === null ? "c:*" : `c:${c.ip}`;
    model.nodes.push({ key, kind: "client", data: c, x: clientX, y, w: clientW, h: CLIENT_H });
    for (const [id, link] of c.perWorker) {
      model.edges.push({
        key: `${key}>w:${id}`,
        kind: "client",
        from: key,
        to: `w:${id}`,
        bitsPerSecond: link.bytesPerSecond * 8,
        connections: link.connections,
      });
    }
  });

  const [collectorY] = stack(1, COLLECTOR_H, 0);
  const collector = { workers, viewers: latest.viewers, compression: latest.compression, render: latest.render };
  model.nodes.push({ key: "collector", kind: "collector", data: collector, x: collectorX, y: collectorY, w: collectorW, h: COLLECTOR_H });
  for (const worker of workers) {
    model.edges.push({
      key: `w:${worker.id}>collector`,
      kind: "uplink",
      from: `w:${worker.id}`,
      to: "collector",
      bitsPerSecond: worker.rates?.bitsPerSecond ?? 0,
      worker,
    });
  }

  const rateOf = (v) => v.rates?.bitsPerSecond ?? 0;
  const viewers = stickyOrder([...latest.viewers], (v) => v.id, rateOf, viewerOrder);
  viewerOrder = viewers.map((v) => v.id);
  const shownViewers = fold(viewers, Math.min(MAX_VIEWERS, fit(VIEWER_H, VIEWER_GAP)), (rest) => ({
    id: null,
    count: rest.length,
    rates: { bitsPerSecond: rest.reduce((sum, v) => sum + rateOf(v), 0) },
  }), (v) => v.id === viewerId);
  stack(shownViewers.length, VIEWER_H, VIEWER_GAP).forEach((y, i) => {
    const viewer = shownViewers[i];
    const key = viewer.id === null ? "v:*" : `v:${viewer.id}`;
    model.nodes.push({ key, kind: "viewer", data: viewer, x: viewerX, y, w: viewerW, h: VIEWER_H });
    model.edges.push({ key: `collector>${key}`, kind: "viewer", from: "collector", to: key, bitsPerSecond: rateOf(viewer) });
  });
  return model;
}

// =====================================================================
// Rendering
// =====================================================================

function isShown() {
  return activeTab() === "network" && !document.hidden;
}

function render() {
  if (!latest) {
    return;
  }
  renderKpis();
  const model = buildModel(stage.clientWidth, stage.clientHeight);
  canvasEl.style.width = `${model.width}px`;
  canvasEl.style.height = `${model.height}px`;
  svg.setAttribute("width", model.width);
  svg.setAttribute("height", model.height);

  emptyEl.hidden = latest.workers.length > 0;
  emptyEl.textContent = "No workers are connected yet. Start one with --collector-address pointing at this collector.";
  renderColumnTitles(model);
  syncNodes(model);
  syncEdges(model);
  geometryDirty = true;

  if (focusKey && !nodes.has(focusKey) && !edges.has(focusKey)) {
    clearFocus();
  } else if (focusKey) {
    applyFocus();
  }
}

function renderKpis() {
  const { stats, workers } = latest;
  const measured = workers.filter((w) => w.rates);
  const max = (values) => (values.length ? Math.max(...values) : null);
  const items = [
    [String(workers.length), workers.length === 1 ? "worker" : "workers"],
    [String((stats.ips_v4 ?? 0) + (stats.ips_v6 ?? 0)), "client IPs"],
    [fmtBits(stats.bytes_per_s * 8), "from clients"],
    [measured.length ? fmtBits(measured.reduce((sum, w) => sum + w.rates.bitsPerSecond, 0)) : "–", "to the collector"],
    [fmtBits(viewersBitsPerSecond(latest.viewers)), "to viewers"],
    [fmtDuration(max(measured.map((w) => w.rates.latencyNs).filter((v) => v !== null))), "highest band latency"],
    [percent(max(measured.map((w) => w.rates.busy))), "busiest worker"],
  ];
  kpisEl.replaceChildren(...items.map(([value, label]) => el("div", "net-kpi", [el("span", "v", value), el("span", "l", label)])));
}

function renderColumnTitles({ columns }) {
  const titles = [
    ["clients", "Clients", columns.clientX],
    ["workers", "Workers", columns.workerX],
    ["collector", "Collector", columns.collectorX],
    ["viewers", "Viewers", columns.viewerX],
  ];
  for (const [key, text, x] of titles) {
    if (!columnTitles[key]) {
      columnTitles[key] = el("div", "net-col-title", text);
      nodesLayer.append(columnTitles[key]);
    }
    columnTitles[key].style.transform = `translate(${x}px, 12px)`;
  }
}

function syncNodes(model) {
  const keys = new Set();
  for (const spec of model.nodes) {
    keys.add(spec.key);
    let node = nodes.get(spec.key);
    if (!node) {
      node = createNode(spec);
      nodes.set(spec.key, node);
    } else if (node.leaving) {
      clearTimeout(node.leaving);
      node.leaving = null;
      node.el.classList.remove("leaving");
    }
    Object.assign(node, { kind: spec.kind, data: spec.data, tx: spec.x, ty: spec.y, w: spec.w, h: spec.h });
    node.el.style.width = `${spec.w}px`;
    node.el.style.height = `${spec.h}px`;
    fillNode(node, spec);
  }
  for (const [key, node] of nodes) {
    if (!keys.has(key) && !node.leaving) {
      node.el.classList.add("leaving");
      node.leaving = setTimeout(() => {
        node.el.remove();
        nodes.delete(key);
      }, 150);
    }
  }
}

function createNode(spec) {
  const nodeEl = el("div", `net-node ${spec.kind} entering`);
  nodeEl.tabIndex = 0;
  nodeEl.addEventListener("pointerenter", (e) => setFocus(spec.key, e));
  nodeEl.addEventListener("pointermove", positionTooltip);
  nodeEl.addEventListener("pointerleave", () => clearFocus(spec.key));
  nodeEl.addEventListener("focus", () => setFocus(spec.key));
  nodeEl.addEventListener("blur", () => clearFocus(spec.key));
  nodesLayer.append(nodeEl);
  // New nodes fade in where they belong instead of flying in.
  requestAnimationFrame(() => nodeEl.classList.remove("entering"));
  return { key: spec.key, el: nodeEl, x: spec.x, y: spec.y, tx: spec.x, ty: spec.y, w: spec.w, h: spec.h, leaving: null, shownAt: null };
}

function fillNode(node, spec) {
  const { el: nodeEl, data } = node;
  if (spec.kind === "client") {
    const isSelf = data.ip !== null && data.ip === yourIp;
    nodeEl.classList.toggle("self", isSelf);
    nodeEl.classList.toggle("others", data.ip === null);
    const name = data.ip === null ? `${data.count} more clients` : data.ip;
    nodeEl.setAttribute("aria-label", `${name}: ${fmtBits(data.bytesPerSecond * 8)}`);
    nodeEl.replaceChildren(
      el("span", "ip", name),
      ...(isSelf ? [el("span", "you", "you")] : []),
      el("span", "rate", fmtBits(data.bytesPerSecond * 8)),
    );
  } else if (spec.kind === "worker") {
    const { rates } = data;
    const clientCount = Object.keys(data.connections_for_ip).length;
    nodeEl.classList.toggle("compact", spec.compact);
    nodeEl.dataset.load = data.load;
    nodeEl.setAttribute("aria-label", `Worker ${hostOf(data.address)}, ${LOAD_LABEL[data.load]}`);
    nodeEl.replaceChildren(
      el("div", "head", [statusMark(data.load, LOAD_LABEL[data.load]), el("span", "host", hostOf(data.address)), el("span", "id", data.id.slice(0, 8))]),
      el("div", "headline", [
        el("span", "big", fmtBits(data.bytes_per_s * 8)),
        el("span", "dim", `from ${clientCount} ${clientCount === 1 ? "client" : "clients"}`),
      ]),
      el("div", "dim band", bandSummary(data.band)),
      el("dl", "metrics", [
        metric("connections", String(data.connections)),
        metric("up", fmtUptime((latest.timestamp - data.connected_since_ns) / 1e9)),
        metric("bands", rates && data.sendsBands ? `${Math.round(rates.fps)}/${latest.fps} fps` : "–"),
        metric("busy", rates ? percent(rates.busy) : "–"),
        metric("latency", fmtDuration(rates?.latencyNs)),
        metric("receive", fmtDuration(rates?.recvNs)),
      ]),
    );
  } else if (spec.kind === "viewer") {
    const isSelf = data.id === viewerId;
    const rate = fmtBits(data.rates?.bitsPerSecond ?? 0);
    nodeEl.classList.toggle("self", isSelf);
    nodeEl.classList.toggle("others", data.id === null);
    nodeEl.setAttribute("aria-label", `${viewerName(data)}: ${rate}`);
    const dot = el("span", "dot");
    dot.style.background = trafficColor(data.rates?.bitsPerSecond ?? 0);
    // The column title already says that these are viewers, so the row only needs to tell them apart.
    let label = el("span", "name", isSelf ? "You" : `${data.count} more`);
    if (data.id !== null && !isSelf) {
      label = data.browser === "Other" && data.os === "Other"
        ? el("span", "name id", data.id.slice(0, 4))
        : el("span", "name", `${data.browser}, ${data.os}`);
    }
    nodeEl.replaceChildren(dot, label, el("span", "rate", rate));
  } else {
    const { workers, viewers, compression, render } = data;
    const total = workers.reduce((sum, w) => sum + (w.rates?.bitsPerSecond ?? 0), 0);
    const compressing = compression?.fps > 0;
    const load = loadStatus(render);
    nodeEl.dataset.load = load;
    nodeEl.setAttribute("aria-label", `Collector, ${LOAD_LABEL[load]}`);
    nodeEl.replaceChildren(
      el("div", "head", [statusMark(load, LOAD_LABEL[load]), el("span", "host", "Collector")]),
      el("div", "headline", [
        el("span", "big", fmtBits(total)),
        el("span", "dim", `from ${workers.length} ${workers.length === 1 ? "worker" : "workers"}`),
      ]),
      el("div", "headline", [
        el("span", "big", fmtBits(viewersBitsPerSecond(viewers))),
        el("span", "dim", `to ${viewers.length} ${viewers.length === 1 ? "viewer" : "viewers"}`),
      ]),
      el("div", "dim", resolution ? `${resolution.width}×${resolution.height} canvas at ${latest.fps} fps` : ""),
      el("dl", "metrics", [
        metric("renders", render ? `${Math.round(render.fps)}/${latest.fps} fps` : "–"),
        metric("busy", render ? percent(render.busy) : "–"),
        metric("compress", compressing ? fmtDuration(compression.timeNs) : "idle"),
        metric("ratio", compressing && compression.ratio ? `${fmtRatio(compression.ratio)}×` : "–"),
      ]),
    );
  }
}

// Which rows a worker merges, e.g. "merges rows 0–359 · 33%".
function bandSummary(band) {
  if (!band) {
    return "merges no rows";
  }
  const share = resolution ? ` · ${percent(band.count / resolution.height)}` : "";
  return `merges ${rowsText(band)}${share}`;
}

function rowsText({ first, count }) {
  return `rows ${first}–${first + count - 1}`;
}

function viewerName(viewer) {
  if (viewer.id === null) {
    return `${viewer.count} more viewers`;
  }
  return viewer.id === viewerId ? "You" : `Viewer ${viewer.id.slice(0, 4)}`;
}

function viewersBitsPerSecond(viewers) {
  return viewers.reduce((sum, v) => sum + (v.rates?.bitsPerSecond ?? 0), 0);
}

function metric(label, value) {
  return el("div", null, [el("dt", null, label), el("dd", null, value)]);
}

function statusMark(status, label) {
  const mark = el("span", `status-mark ${status}`);
  mark.title = label;
  return mark;
}

function syncEdges(model) {
  const keys = new Set();
  for (const spec of model.edges) {
    keys.add(spec.key);
    let edge = edges.get(spec.key);
    if (!edge) {
      edge = createEdge(spec);
      edges.set(spec.key, edge);
    }
    Object.assign(edge, spec);
    const color = spec.kind === "uplink" ? STATUS_COLOR[spec.worker.delivery] : trafficColor(spec.bitsPerSecond);
    const width = edgeWidth(spec.bitsPerSecond);
    edge.base.setAttribute("stroke", color);
    edge.base.setAttribute("stroke-width", width);
    edge.packets.setAttribute("stroke", color);
    edge.packets.setAttribute("stroke-width", width);
    // Square "pixels" travelling along the edge, faster with more traffic.
    const dash = Math.max(2.5, width);
    edge.period = dash * 4;
    edge.packets.setAttribute("stroke-dasharray", `${dash} ${dash * 3}`);
    edge.speed = spec.bitsPerSecond > 0 ? clamp(30 + 28 * (Math.log10(spec.bitsPerSecond) - 6), 18, 150) : 0;
    edge.packets.style.visibility = edge.speed > 0 ? "" : "hidden";
    edge.g.classList.toggle("idle", edge.speed === 0);
    if (edge.label) {
      const { rates, delivery } = spec.worker;
      edge.label.replaceChildren(
        statusMark(delivery, DELIVERY_LABEL[delivery]),
        el("span", null, rates ? fmtBits(rates.bitsPerSecond) : "measuring"),
      );
    }
  }
  for (const [key, edge] of edges) {
    if (!keys.has(key)) {
      edge.g.remove();
      edge.label?.remove();
      edges.delete(key);
    }
  }
}

function createEdge(spec) {
  const g = svgEl("g", `net-edge ${spec.kind}`);
  const base = svgEl("path", "base");
  const packets = svgEl("path", "packets");
  const hit = svgEl("path", "hit");
  g.append(base, packets, hit);
  // Uplinks on top of the client edges.
  if (spec.kind === "uplink") {
    svg.append(g);
  } else {
    svg.prepend(g);
  }
  hit.addEventListener("pointerenter", (e) => setFocus(spec.key, e));
  hit.addEventListener("pointermove", positionTooltip);
  hit.addEventListener("pointerleave", () => clearFocus(spec.key));
  const edge = { g, base, packets, hit, offset: 0, period: 1, speed: 0, label: null };
  if (spec.kind === "uplink") {
    edge.label = el("div", "edge-label");
    nodesLayer.append(edge.label);
  }
  return edge;
}

// Where the edges attach: each side of a node spreads its edges over the node's height, in the order
// of the nodes at their other ends, so that they don't cross right at the node.
function updateGeometry() {
  const ports = new Map();
  const attach = (nodeKey, side, edge, otherKey) => {
    const port = `${nodeKey}|${side}`;
    if (!ports.has(port)) {
      ports.set(port, { node: nodes.get(nodeKey), list: [] });
    }
    ports.get(port).list.push({ edge, other: nodes.get(otherKey) });
  };
  for (const edge of edges.values()) {
    attach(edge.from, "out", edge, edge.to);
    attach(edge.to, "in", edge, edge.from);
  }
  const portY = new Map();
  for (const { node, list } of ports.values()) {
    if (!node) {
      continue;
    }
    list.sort((a, b) => (a.other?.y ?? 0) - (b.other?.y ?? 0));
    // Keep the ports off the rounded corners.
    const inset = Math.min(12, node.h / 4);
    list.forEach(({ edge }, i) => {
      portY.set(`${node.key}|${edge.key}`, node.y + inset + ((node.h - 2 * inset) * (i + 1)) / (list.length + 1));
    });
  }

  for (const edge of edges.values()) {
    const from = nodes.get(edge.from);
    const to = nodes.get(edge.to);
    if (!from || !to) {
      continue;
    }
    const x1 = from.x + from.w;
    const y1 = portY.get(`${edge.from}|${edge.key}`);
    const x2 = to.x;
    const y2 = portY.get(`${edge.to}|${edge.key}`);
    const mx = (x1 + x2) / 2;
    const d = `M${x1},${y1} C${mx},${y1} ${mx},${y2} ${x2},${y2}`;
    edge.base.setAttribute("d", d);
    edge.packets.setAttribute("d", d);
    edge.hit.setAttribute("d", d);
    // With symmetric control points the curve passes through the middle of its ends.
    edge.label?.style.setProperty("transform", `translate(${mx}px, ${(y1 + y2) / 2}px) translate(-50%, -50%)`);
  }
}

// =====================================================================
// Animation: nodes glide to new positions, packets flow along the edges
// =====================================================================

let frameRequest = null;
let lastFrame = 0;

function startAnimation() {
  if (frameRequest === null) {
    lastFrame = performance.now();
    frameRequest = requestAnimationFrame(animate);
  }
}

function stopAnimation() {
  cancelAnimationFrame(frameRequest);
  frameRequest = null;
}

function animate(now) {
  const dt = Math.min(0.1, (now - lastFrame) / 1000);
  lastFrame = now;
  const still = reducedMotion.matches;
  // Exponential approach, settles in about 400 ms.
  const step = still ? 1 : 1 - Math.exp(-dt * 10);

  for (const node of nodes.values()) {
    const dx = node.tx - node.x;
    const dy = node.ty - node.y;
    if (dx === 0 && dy === 0 && node.shownAt !== null) {
      continue;
    }
    if (Math.abs(dx) < 0.5 && Math.abs(dy) < 0.5) {
      node.x = node.tx;
      node.y = node.ty;
    } else {
      node.x += dx * step;
      node.y += dy * step;
    }
    node.shownAt = `${node.x},${node.y}`;
    node.el.style.transform = `translate(${node.x}px, ${node.y}px)`;
    geometryDirty = true;
  }
  if (geometryDirty) {
    updateGeometry();
    geometryDirty = false;
  }
  if (!still) {
    for (const edge of edges.values()) {
      if (edge.speed > 0) {
        // A decreasing offset moves the dashes from the start of the path towards its end.
        edge.offset = (edge.offset - edge.speed * dt) % edge.period;
        edge.packets.setAttribute("stroke-dashoffset", edge.offset.toFixed(2));
      }
    }
  }
  frameRequest = requestAnimationFrame(animate);
}

// =====================================================================
// Hover and focus: highlight a node or edge with its neighbours, show the details
// =====================================================================

function setFocus(key, event) {
  focusKey = key;
  applyFocus();
  if (event) {
    positionTooltip(event);
  } else {
    // Keyboard focus: next to the node.
    const node = nodes.get(key);
    if (node) {
      placeTooltip(node.x + node.w + 12 - stage.scrollLeft, node.y - stage.scrollTop + stage.offsetTop);
    }
  }
}

function clearFocus(key) {
  if (key !== undefined && key !== focusKey) {
    return;
  }
  focusKey = null;
  stage.classList.remove("focusing");
  for (const item of [...nodes.values(), ...edges.values()]) {
    (item.el ?? item.g).classList.remove("lit");
    item.label?.classList.remove("lit");
  }
  tooltip.hidden = true;
}

function applyFocus() {
  const lit = new Set([focusKey]);
  const edge = edges.get(focusKey);
  if (edge) {
    lit.add(edge.from).add(edge.to);
  } else {
    for (const e of edges.values()) {
      if (e.from === focusKey || e.to === focusKey) {
        lit.add(e.key).add(e.from).add(e.to);
      }
    }
  }
  stage.classList.add("focusing");
  for (const [key, node] of nodes) {
    node.el.classList.toggle("lit", lit.has(key));
  }
  for (const [key, e] of edges) {
    e.g.classList.toggle("lit", lit.has(key));
    e.label?.classList.toggle("lit", lit.has(key));
  }
  fillTooltip();
}

function fillTooltip() {
  const node = nodes.get(focusKey);
  const edge = edges.get(focusKey);
  const rows = [];
  let title = "";
  let note = null;
  if (edge?.kind === "client") {
    const client = nodes.get(edge.from)?.data;
    const worker = nodes.get(edge.to)?.data;
    title = `${client?.ip ?? "Other clients"} to ${worker ? hostOf(worker.address) : "worker"}`;
    rows.push([fmtBits(edge.bitsPerSecond), "Pixelflut traffic"]);
    rows.push([String(edge.connections), edge.connections === 1 ? "connection" : "connections"]);
  } else if (edge?.kind === "uplink") {
    const { rates, delivery } = edge.worker;
    const period = 1e9 / latest.fps;
    title = `${hostOf(edge.worker.address)} to the collector`;
    rows.push([DELIVERY_LABEL[delivery], ""]);
    if (edge.worker.band) {
      rows.push([rates ? fmtBits(rates.bitsPerSecond) : "–", `its merged band, ${rowsText(edge.worker.band)}`]);
    } else if (latest.collectorBand) {
      rows.push([rates ? fmtBits(rates.bitsPerSecond) : "–", "its pixels of the rows the collector merges"]);
    }
    if (edge.worker.sendsBands) {
      rows.push([rates ? `${rates.fps.toFixed(1)} fps` : "–", `of ${latest.fps} fps arriving`]);
    }
    if (rates?.latencyNs != null) {
      rows.push([fmtDuration(rates.latencyNs), `average latency, ${(rates.latencyNs / period).toFixed(2)} frame periods`]);
    }
    note = `In time means within one frame period (${fmtDuration(period)}).`;
  } else if (edge?.kind === "viewer") {
    const viewer = nodes.get(edge.to)?.data;
    title = `Collector to ${viewer ? viewerName(viewer) : "viewer"}`;
    rows.push([fmtBits(edge.bitsPerSecond), "web UI traffic"]);
  } else if (node?.kind === "viewer") {
    const v = node.data;
    const { rates } = v;
    title = viewerName(v);
    rows.push([fmtBits(rates?.bitsPerSecond ?? 0), "web UI traffic"]);
    if (v.id !== null) {
      rows.push([v.browser, `on ${v.os}`]);
      const encoderFps = latest.compression?.fps ?? 0;
      rows.push([rates ? `${rates.fps.toFixed(1)} fps` : "–", rates?.fps > 0 ? `of ${encoderFps.toFixed(1)} fps of the canvas` : "no canvas, e.g. on this tab"]);
      if (rates?.skippedShare > 0) {
        rows.push([percent(rates.skippedShare), "of the frames skipped, the connection can't keep up"]);
      }
      rows.push([fmtBits(rates?.jsonBitsPerSecond ?? 0), "of it statistics and chat"]);
      rows.push([fmtUptime((latest.webTimestamp - v.connected_since_ns) / 1e9), "connected"]);
      note = "Viewers are shown without their IP addresses.";
    }
  } else if (node?.kind === "client") {
    const c = node.data;
    title = c.ip ?? `${c.count} more clients`;
    rows.push([fmtBits(c.bytesPerSecond * 8), "Pixelflut traffic"]);
    rows.push([String(c.connections), c.connections === 1 ? "connection" : "connections"]);
    for (const [id, link] of c.perWorker) {
      const worker = nodes.get(`w:${id}`)?.data;
      const connections = `${link.connections} ${link.connections === 1 ? "connection" : "connections"}`;
      rows.push([fmtBits(link.bytesPerSecond * 8), `over ${connections} to worker ${worker ? hostOf(worker.address) : id.slice(0, 8)}`]);
    }
  } else if (node?.kind === "worker") {
    const w = node.data;
    const { rates } = w;
    title = `Worker ${hostOf(w.address)}`;
    rows.push([w.id, "id"]);
    rows.push([fmtBits(w.bytes_per_s * 8), `from ${w.connections} ${w.connections === 1 ? "connection" : "connections"}`]);
    rows.push([w.band ? rowsText(w.band) : "no rows", `merged by it, merge weight ${w.merge_weight}`]);
    if (w.sendsBands) {
      rows.push([rates ? `${rates.fps.toFixed(1)} fps` : "–", `of ${latest.fps} fps arriving`]);
    }
    rows.push([rates ? fmtBits(rates.bitsPerSecond) : "–", "to the collector"]);
    rows.push([rates ? percent(rates.busy) : "–", "busy: the share of the time the collector spends receiving its bands"]);
    rows.push([fmtDuration(rates?.recvNs), "receive time per band"]);
    rows.push([fmtDuration(rates?.latencyNs), "average band latency"]);
    rows.push([fmtUptime((latest.timestamp - w.connected_since_ns) / 1e9), "connected"]);
  } else if (node?.kind === "collector") {
    const { workers, viewers, compression, render } = node.data;
    title = "Collector";
    rows.push([fmtBits(workers.reduce((sum, w) => sum + (w.rates?.bitsPerSecond ?? 0), 0)), "bands received"]);
    rows.push([String(workers.length), workers.length === 1 ? "worker" : "workers"]);
    if (latest.collectorBand) {
      rows.push([rowsText(latest.collectorBand), "merged by the collector itself, as no worker has a merge weight"]);
    }
    if (resolution) {
      rows.push([`${resolution.width}×${resolution.height}`, `canvas at ${latest.fps} fps`]);
    }
    if (render) {
      rows.push([`${render.fps.toFixed(1)} fps`, `of ${latest.fps} fps rendered, i.e. new frames merged and drawn`]);
      rows.push([fmtDuration(render.timeNs), "per render"]);
      rows.push([percent(render.busy), "busy: the share of the time spent rendering"]);
    }
    rows.push([fmtBits(viewersBitsPerSecond(viewers)), `to ${viewers.length} ${viewers.length === 1 ? "viewer" : "viewers"}`]);
    if (compression?.fps > 0) {
      rows.push([`${compression.fps.toFixed(1)} fps`, "compressed, once for all viewers"]);
      rows.push([fmtDuration(compression.timeNs), "per frame"]);
      rows.push([`${fmtRatio(compression.ratio)}×`, `smaller, ${fmtBytes(compression.frameBytes)} per frame`]);
      rows.push([percent(compression.load), "of the time spent compressing"]);
    } else {
      note = "Nobody watches the canvas, so no frames are compressed.";
    }
  } else {
    tooltip.hidden = true;
    return;
  }
  tooltip.replaceChildren(
    el("div", "title", title),
    ...rows.map(([value, label]) => el("div", "row", [el("strong", null, value), el("span", null, label)])),
    ...(note ? [el("div", "note", note)] : []),
  );
  tooltip.hidden = false;
}

function positionTooltip(event) {
  const rect = view.getBoundingClientRect();
  placeTooltip(event.clientX - rect.left + 14, event.clientY - rect.top + 14);
}

function placeTooltip(x, y) {
  if (tooltip.hidden) {
    return;
  }
  const maxX = view.clientWidth - tooltip.offsetWidth - 8;
  const maxY = view.clientHeight - tooltip.offsetHeight - 8;
  tooltip.style.transform = `translate(${clamp(x, 8, Math.max(8, maxX))}px, ${clamp(y, 8, Math.max(8, maxY))}px)`;
}

// =====================================================================
// Legend, lifecycle
// =====================================================================

function renderLegend() {
  const ramp = el("span", "ramp");
  ramp.style.background = `linear-gradient(to right, ${TRAFFIC_RAMP.join(", ")})`;
  legendEl.replaceChildren(
    el("div", "group", [el("span", "name", "Traffic"), el("span", null, "1 Mbit/s"), ramp, el("span", null, "10 Gbit/s")]),
    statusLegend("Worker", LOAD_LABEL),
    statusLegend("Bands to the collector", DELIVERY_LABEL, ["none"]),
  );
}
renderLegend();

function statusLegend(name, labels, extraStatuses = []) {
  return el("div", "group", [
    el("span", "name", name),
    ...[...STATUSES, ...extraStatuses].map((status) => el("span", "status", [statusMark(status, labels[status]), el("span", null, labels[status])])),
  ]);
}

onTabChange((tab) => {
  if (tab === "network") {
    render();
    startAnimation();
  } else {
    stopAnimation();
    clearFocus();
  }
});

document.addEventListener("visibilitychange", () => {
  if (isShown()) {
    render();
    startAnimation();
  } else {
    stopAnimation();
  }
});

new ResizeObserver(() => {
  if (isShown()) {
    render();
  }
}).observe(stage);

// While we are disconnected the map keeps its last state, dimmed.
onConnectionChange((connected) => view.classList.toggle("stale", !connected));

// =====================================================================
// Helpers
// =====================================================================

function el(tag, className, content) {
  const element = document.createElement(tag);
  if (className) {
    element.className = className;
  }
  if (Array.isArray(content)) {
    element.append(...content);
  } else if (content !== undefined) {
    element.textContent = content;
  }
  return element;
}

function svgEl(tag, className) {
  const element = document.createElementNS(SVG_NS, tag);
  element.setAttribute("class", className);
  return element;
}

function clamp(value, min, max) {
  return Math.min(max, Math.max(min, value));
}

// "[::1]:4000" -> "::1", "10.0.0.2:4000" -> "10.0.0.2"
function hostOf(address) {
  if (address.startsWith("[")) {
    return address.slice(1, address.indexOf("]"));
  }
  const colon = address.lastIndexOf(":");
  return colon < 0 ? address : address.slice(0, colon);
}

// Throughput is drawn on a log scale: 1 Mbit/s and below is the thinnest, darkest edge, 10 Gbit/s and
// above the widest, lightest one.
function trafficPosition(bitsPerSecond) {
  return clamp((Math.log10(Math.max(1, bitsPerSecond)) - 6) / 4, 0, 1);
}

function trafficColor(bitsPerSecond) {
  if (bitsPerSecond <= 0) {
    return IDLE_COLOR;
  }
  return TRAFFIC_RAMP[Math.round(trafficPosition(bitsPerSecond) * (TRAFFIC_RAMP.length - 1))];
}

function edgeWidth(bitsPerSecond) {
  return bitsPerSecond > 0 ? 1.5 + trafficPosition(bitsPerSecond) * 6.5 : 1;
}

function fmtBits(bitsPerSecond) {
  if (!Number.isFinite(bitsPerSecond)) {
    return "–";
  }
  const prefixes = ["", "k", "M", "G", "T"];
  let value = bitsPerSecond;
  let i = 0;
  while (value >= 1000 && i < prefixes.length - 1) {
    value /= 1000;
    i++;
  }
  const digits = i === 0 || value >= 100 ? 0 : 1;
  return `${value.toFixed(digits)} ${prefixes[i]}bit/s`;
}

function fmtBytes(bytes) {
  return fmtBits(bytes).replace("bit/s", "B");
}

function fmtRatio(ratio) {
  return ratio >= 10 ? Math.round(ratio).toString() : ratio.toFixed(1);
}

function fmtDuration(ns) {
  if (ns === null || ns === undefined || !Number.isFinite(ns)) {
    return "–";
  }
  if (ns < 1e6) {
    return `${Math.round(ns / 1e3)} µs`;
  }
  if (ns < 1e9) {
    const ms = ns / 1e6;
    return `${ms < 10 ? ms.toFixed(1) : Math.round(ms)} ms`;
  }
  return `${(ns / 1e9).toFixed(1)} s`;
}

function fmtUptime(seconds) {
  const s = Math.max(0, Math.floor(seconds));
  if (s < 60) {
    return `${s} s`;
  }
  if (s < 3600) {
    return `${Math.floor(s / 60)} min`;
  }
  if (s < 86400) {
    return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  }
  return `${Math.floor(s / 86400)} d ${Math.floor((s % 86400) / 3600)} h`;
}

function percent(share) {
  return share === null || share === undefined ? "–" : `${Math.round(share * 100)}%`;
}
