// The network map: the Pixelflut clients, the workers they send their pixels to, and the collector
// that merges the workers' canvases, plus the traffic between them. Only shown for a distributed
// setup (breakwater-deich), see `tabs.js`.
//
// For every worker the server sends cumulative counters (frames, bytes, time spent receiving frames
// and the summed latency) together with the collector's clock, so we compute the rates here, over
// the last few snapshots. The clients' rates come ready-made from the workers' own statistics.

import { on, onConnectionChange } from "./connection.js";
import { activeTab, onTabChange } from "./tabs.js";

const SVG_NS = "http://www.w3.org/2000/svg";

// The worker rates are computed over this many snapshots, i.e. about as many seconds.
const RATE_WINDOW = 4;
// At most this many clients get a node of their own, the others share one.
const MAX_CLIENTS = 20;
// A worker's uplink is busy (or saturated) once the collector spends this share of the time
// receiving the worker's frames, or once less than this share of the frames arrives.
const BUSY = { share: 0.6, fps: 0.9 };
const SATURATED = { share: 0.85, fps: 0.5 };

// Layout, in CSS pixels.
// Below this the map scrolls instead of squashing the cards.
const MIN_WIDTH = 760;
const MIN_HEIGHT = 480;
const PAD = 20;
const TOP = 40; // room for the column titles
const CLIENT_H = 32;
const CLIENT_GAP = 6;
const WORKER_H = 132;
const WORKER_H_COMPACT = 58;
const WORKER_GAP = 16;
const COLLECTOR_H = 108;

// Client traffic is a magnitude, so it gets one hue, from dark (about 1 Mbit/s, close to the
// surface) to light (10 Gbit/s and more).
const TRAFFIC_RAMP = [
  "#0f4a96", "#1757ac", "#1b64be", "#2370cd", "#257de0", "#338ced",
  "#519ced", "#6aabf1", "#84b9f3", "#9dc8f7", "#b6d5f8",
];
const IDLE_COLOR = "#3a3a3a";
// The uplink health is a state, so it gets the status colours - always together with a shape (see
// `.status-mark`) and a label, never on their own.
const STATUS = {
  ok: { color: "#0aac23", label: `under ${percent(BUSY.share)} busy` },
  busy: { color: "#fbb315", label: `${percent(BUSY.share)} to ${percent(SATURATED.share)} busy, or dropping frames` },
  saturated: { color: "#dc3c3d", label: `${percent(SATURATED.share)} busy or more, or most frames missing` },
  unknown: { color: "#666666", label: "measuring" },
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
// The latest cluster snapshot plus the rates we derived for its workers.
let latest = null;
// Per worker id, the last few counter snapshots the rates are computed from.
const history = new Map();

// What's on screen, keyed by node and edge keys, see `buildModel`.
const nodes = new Map();
const edges = new Map();
const columnTitles = {};
// The node or edge that is hovered or focused: it and its neighbours are highlighted.
let focusKey = null;
// Set when the edges have to follow nodes that got new positions or sizes.
let geometryDirty = false;
// The client IPs in the order they were shown last time, see `collectClients`.
let clientOrder = [];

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
  const { timestamp_ns: timestamp, fps, workers } = msg.cluster;
  const ids = new Set(workers.map((w) => w.id));
  for (const id of history.keys()) {
    if (!ids.has(id)) {
      history.delete(id);
    }
  }
  latest = {
    stats: msg,
    fps,
    timestamp,
    workers: workers.map((w) => {
      const rates = workerRates(w, timestamp);
      return { ...w, rates, status: uplinkStatus(rates, fps) };
    }),
  };
  if (isShown()) {
    render();
  }
});

// Rates of a worker over the last `RATE_WINDOW` snapshots, measured on the collector's clock, so a
// throttled browser tab can't distort them. `null` until there are two snapshots.
function workerRates(worker, timestamp) {
  let snapshots = history.get(worker.id);
  // A reconnected worker starts its counters from zero.
  if (!snapshots || snapshots[0].connected_since_ns !== worker.connected_since_ns) {
    snapshots = [];
    history.set(worker.id, snapshots);
  }
  snapshots.push({
    timestamp,
    connected_since_ns: worker.connected_since_ns,
    frames: worker.frames,
    frame_bytes: worker.frame_bytes,
    recv_ns: worker.recv_ns,
    latency_ns: worker.latency_ns,
  });
  if (snapshots.length > RATE_WINDOW) {
    snapshots.shift();
  }

  const first = snapshots[0];
  const last = snapshots[snapshots.length - 1];
  const seconds = (last.timestamp - first.timestamp) / 1e9;
  if (seconds <= 0) {
    return null;
  }
  const frames = last.frames - first.frames;
  return {
    fps: frames / seconds,
    bitsPerSecond: ((last.frame_bytes - first.frame_bytes) * 8) / seconds,
    busy: (last.recv_ns - first.recv_ns) / 1e9 / seconds,
    latencyNs: frames > 0 ? (last.latency_ns - first.latency_ns) / frames : null,
    recvNs: frames > 0 ? (last.recv_ns - first.recv_ns) / frames : null,
  };
}

function uplinkStatus(rates, targetFps) {
  if (!rates) {
    return "unknown";
  }
  if (rates.busy >= SATURATED.share || rates.fps < targetFps * SATURATED.fps) {
    return "saturated";
  }
  if (rates.busy >= BUSY.share || rates.fps < targetFps * BUSY.fps) {
    return "busy";
  }
  return "ok";
}

// The clients of all workers, with their traffic per worker, loudest first - roughly: a client only
// passes the one above it once it is clearly louder, so that clients sending at about the same
// rate don't swap places every second.
function collectClients(workers) {
  const clients = new Map();
  const client = (ip) => {
    if (!clients.has(ip)) {
      clients.set(ip, { ip, bytesPerSecond: 0, connections: 0, perWorker: new Map() });
    }
    return clients.get(ip);
  };
  for (const worker of workers) {
    for (const [ip, connections] of Object.entries(worker.connections_for_ip)) {
      const c = client(ip);
      c.connections += connections;
      c.perWorker.set(worker.id, c.perWorker.get(worker.id) ?? 0);
    }
    for (const [ip, bytesPerSecond] of Object.entries(worker.bytes_per_s_for_ip)) {
      const c = client(ip);
      c.bytesPerSecond += bytesPerSecond;
      c.perWorker.set(worker.id, (c.perWorker.get(worker.id) ?? 0) + bytesPerSecond);
    }
  }
  const rank = new Map(clientOrder.map((ip, i) => [ip, i]));
  // Start from the last order, new clients after the known ones, the loudest first.
  const list = [...clients.values()].sort((a, b) => (rank.get(a.ip) ?? Infinity) - (rank.get(b.ip) ?? Infinity)
    || b.bytesPerSecond - a.bytesPerSecond
    || a.ip.localeCompare(b.ip, undefined, { numeric: true }));
  const clearlyLouder = (a, b) => a.bytesPerSecond > b.bytesPerSecond * 1.25;
  for (let i = 1; i < list.length; i++) {
    for (let j = i; j > 0 && clearlyLouder(list[j], list[j - 1]); j--) {
      [list[j - 1], list[j]] = [list[j], list[j - 1]];
    }
  }
  clientOrder = list.map((c) => c.ip);
  return list;
}

// =====================================================================
// Layout: clients | workers | collector
// =====================================================================

function buildModel(width, height) {
  const W = Math.max(MIN_WIDTH, width);
  const H = Math.max(MIN_HEIGHT, height);
  const availH = H - TOP - PAD;
  const clientW = clamp(W * 0.2, 190, 240);
  const workerW = clamp(W * 0.25, 200, 290);
  const collectorW = clamp(W * 0.18, 180, 240);
  const clientX = PAD;
  const collectorX = W - PAD - collectorW;
  const workerX = (clientX + clientW + collectorX) / 2 - workerW / 2;

  const model = { nodes: [], edges: [], width: W, height: H, columns: { clientX, clientW, workerX, workerW, collectorX, collectorW } };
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

  // Clients: as many as fit, the rest share one node.
  const clients = collectClients(workers);
  const fit = Math.max(1, Math.floor((availH + CLIENT_GAP) / (CLIENT_H + CLIENT_GAP)));
  const limit = Math.min(MAX_CLIENTS, fit);
  let shown = clients;
  if (clients.length > limit) {
    shown = clients.slice(0, limit - 1);
    const rest = clients.slice(limit - 1);
    const others = { ip: null, count: rest.length, bytesPerSecond: 0, connections: 0, perWorker: new Map() };
    for (const c of rest) {
      others.bytesPerSecond += c.bytesPerSecond;
      others.connections += c.connections;
      for (const [id, bytesPerSecond] of c.perWorker) {
        others.perWorker.set(id, (others.perWorker.get(id) ?? 0) + bytesPerSecond);
      }
    }
    shown.push(others);
  }
  stack(shown.length, CLIENT_H, CLIENT_GAP).forEach((y, i) => {
    const c = shown[i];
    const key = c.ip === null ? "c:*" : `c:${c.ip}`;
    model.nodes.push({ key, kind: "client", data: c, x: clientX, y, w: clientW, h: CLIENT_H });
    for (const [id, bytesPerSecond] of c.perWorker) {
      model.edges.push({ key: `${key}>w:${id}`, kind: "client", from: key, to: `w:${id}`, bitsPerSecond: bytesPerSecond * 8 });
    }
  });

  const [collectorY] = stack(1, COLLECTOR_H, 0);
  model.nodes.push({ key: "collector", kind: "collector", data: { workers }, x: collectorX, y: collectorY, w: collectorW, h: COLLECTOR_H });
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
    [fmtDuration(max(measured.map((w) => w.rates.latencyNs).filter((v) => v !== null))), "highest frame latency"],
    [percent(max(measured.map((w) => w.rates.busy))), "busiest uplink"],
  ];
  kpisEl.replaceChildren(...items.map(([value, label]) => el("div", "net-kpi", [el("span", "v", value), el("span", "l", label)])));
}

function renderColumnTitles({ columns }) {
  const titles = [["clients", "Clients", columns.clientX], ["workers", "Workers", columns.workerX], ["collector", "Collector", columns.collectorX]];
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
    nodeEl.setAttribute("aria-label", `Worker ${hostOf(data.address)}`);
    nodeEl.replaceChildren(
      el("div", "head", [statusMark(data.status), el("span", "host", hostOf(data.address)), el("span", "id", data.id.slice(0, 8))]),
      el("div", "headline", [
        el("span", "big", fmtBits(data.bytes_per_s * 8)),
        el("span", "dim", `from ${clientCount} ${clientCount === 1 ? "client" : "clients"}`),
      ]),
      el("dl", "metrics", [
        metric("frames", rates ? `${Math.round(rates.fps)}/${latest.fps} fps` : "–"),
        metric("uplink", rates ? `${percent(rates.busy)} busy` : "–"),
        metric("latency", fmtDuration(rates?.latencyNs)),
        metric("receive", fmtDuration(rates?.recvNs)),
      ]),
    );
  } else {
    const { workers } = data;
    const total = workers.reduce((sum, w) => sum + (w.rates?.bitsPerSecond ?? 0), 0);
    nodeEl.setAttribute("aria-label", "Collector");
    nodeEl.replaceChildren(
      el("div", "head", [el("span", "host", "Collector")]),
      el("div", "headline", [
        el("span", "big", fmtBits(total)),
        el("span", "dim", `from ${workers.length} ${workers.length === 1 ? "worker" : "workers"}`),
      ]),
      el("div", "dim", resolution ? `${resolution.width}×${resolution.height} canvas at ${latest.fps} fps` : ""),
    );
  }
}

function metric(label, value) {
  return el("div", null, [el("dt", null, label), el("dd", null, value)]);
}

function statusMark(status) {
  const mark = el("span", `status-mark ${status}`);
  mark.title = `Uplink ${STATUS[status].label}`;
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
    const color = spec.kind === "uplink" ? STATUS[spec.worker.status].color : trafficColor(spec.bitsPerSecond);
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
      const { rates } = spec.worker;
      edge.label.replaceChildren(
        el("strong", null, rates ? percent(rates.busy) : "–"),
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

// Where the edges attach: each node spreads its edges over its height, in the order of the nodes
// at their other ends, so that they don't cross right at the node.
function updateGeometry() {
  const ports = new Map();
  const attach = (nodeKey, edge, otherKey) => {
    if (!ports.has(nodeKey)) {
      ports.set(nodeKey, []);
    }
    ports.get(nodeKey).push({ edge, other: nodes.get(otherKey) });
  };
  for (const edge of edges.values()) {
    attach(edge.from, edge, edge.to);
    attach(edge.to, edge, edge.from);
  }
  const portY = new Map();
  for (const [nodeKey, list] of ports) {
    const node = nodes.get(nodeKey);
    if (!node) {
      continue;
    }
    list.sort((a, b) => (a.other?.y ?? 0) - (b.other?.y ?? 0));
    // Keep the ports off the rounded corners.
    const inset = Math.min(12, node.h / 4);
    list.forEach(({ edge }, i) => {
      portY.set(`${nodeKey}|${edge.key}`, node.y + inset + ((node.h - 2 * inset) * (i + 1)) / (list.length + 1));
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
  } else if (edge?.kind === "uplink") {
    const { rates } = edge.worker;
    title = `${hostOf(edge.worker.address)} to the collector`;
    rows.push([rates ? fmtBits(rates.bitsPerSecond) : "–", "framebuffers"]);
    rows.push([rates ? percent(rates.busy) : "–", "of the time spent receiving them"]);
    rows.push([rates ? `${rates.fps.toFixed(1)} fps` : "–", `of ${latest.fps} fps`]);
    rows.push([STATUS[edge.worker.status].label, "uplink"]);
  } else if (node?.kind === "client") {
    const c = node.data;
    title = c.ip ?? `${c.count} more clients`;
    rows.push([fmtBits(c.bytesPerSecond * 8), "Pixelflut traffic"]);
    rows.push([String(c.connections), c.connections === 1 ? "connection" : "connections"]);
    for (const [id, bytesPerSecond] of c.perWorker) {
      const worker = nodes.get(`w:${id}`)?.data;
      rows.push([fmtBits(bytesPerSecond * 8), `to worker ${worker ? hostOf(worker.address) : id.slice(0, 8)}`]);
    }
  } else if (node?.kind === "worker") {
    const w = node.data;
    const { rates } = w;
    title = `Worker ${hostOf(w.address)}`;
    rows.push([w.id, "id"]);
    rows.push([fmtBits(w.bytes_per_s * 8), `from ${w.connections} ${w.connections === 1 ? "connection" : "connections"}`]);
    rows.push([rates ? `${rates.fps.toFixed(1)} fps` : "–", `of ${latest.fps} fps arriving`]);
    rows.push([rates ? fmtBits(rates.bitsPerSecond) : "–", "to the collector"]);
    rows.push([rates ? percent(rates.busy) : "–", "of the time spent receiving frames"]);
    rows.push([fmtDuration(rates?.recvNs), "receive time per frame"]);
    rows.push([fmtDuration(rates?.latencyNs), "average frame latency"]);
    rows.push([fmtUptime((latest.timestamp - w.connected_since_ns) / 1e9), "connected"]);
    note = "The latency compares the worker's clock with the collector's, so it is only right if both are in sync, e.g. via NTP.";
  } else if (node?.kind === "collector") {
    const { workers } = node.data;
    title = "Collector";
    rows.push([fmtBits(workers.reduce((sum, w) => sum + (w.rates?.bitsPerSecond ?? 0), 0)), "framebuffers received"]);
    rows.push([String(workers.length), workers.length === 1 ? "worker" : "workers"]);
    if (resolution) {
      rows.push([`${resolution.width}×${resolution.height}`, `canvas at ${latest.fps} fps`]);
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
    el("div", "group", [el("span", "name", "Client traffic"), el("span", null, "1 Mbit/s"), ramp, el("span", null, "10 Gbit/s")]),
    el("div", "group", [
      el("span", "name", "Worker uplink"),
      ...["ok", "busy", "saturated"].map((status) => el("span", "status", [statusMark(status), el("span", null, STATUS[status].label)])),
    ]),
  );
}
renderLegend();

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
