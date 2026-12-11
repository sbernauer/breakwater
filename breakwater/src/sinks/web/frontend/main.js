// =====================================================================
// Live canvas stream (real)
// =====================================================================
const canvas = document.getElementById("canvas");
const fpsEl = document.getElementById("fps");
const stFps = document.getElementById("st-fps");
const stRes = document.getElementById("st-res");

// There are two websockets. This page owns `/ws`, which carries the JSON messages (hello, stats and
// chat). The frame worker owns `/ws/frames` and the canvas; see the top of `frame-worker.js` for why.
const wsBase = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}`;
let eventsSocket = null;
let eventsReconnectTimer = null;
let eventsConnected = false;
let frameWorker = null;
let framesConnected = false;

// Canvas geometry, mirrored from the `hello` message. Once the canvas has been handed to the
// worker the page can neither set nor reliably read its size, but the cursor readout still
// needs to map client coordinates onto pixels.
let canvasWidth = 0;
let canvasHeight = 0;
let canvasHandedOver = false;

// Connection-state pill, shown while either websocket is down. `everConnected` distinguishes the
// first connect ("Connecting…") from a later drop ("Reconnecting…").
const connStatusEl = document.getElementById("conn-status");
let everConnected = false;
function updateConnState() {
  // Without a frame worker (unsupported browser, see below) there is no frames websocket.
  const connected = eventsConnected && (framesConnected || !frameWorker);
  if (connected) {
    everConnected = true;
    connStatusEl.classList.remove("show");
  } else {
    connStatusEl.textContent = everConnected ? "Reconnecting…" : "Connecting…";
    connStatusEl.classList.add("show");
  }
}

// Everything the server sends on `/ws`.
function handleServerMessage(msg) {
  if (msg.type === "hello") {
    // Sent once on connect: canvas dimensions and the endpoints to advertise.
    stRes.textContent = `${msg.width}×${msg.height}`;
    renderEndpoints(msg.advertised_endpoints);
    yourIp = msg.your_ip ?? null;
    renderTopList();
    maxChatMessages = msg.chat_history_len ?? maxChatMessages;

    // Without a frame worker there is no canvas to show the frames on.
    if (frameWorker) {
      sizeCanvas(msg.width, msg.height);
    }
  } else if (msg.type === "stats") {
    updateStats(msg);
  } else if (msg.type === "chat") {
    addMessage(msg.name, msg.text, false, msg.ip);
  } else if (msg.type === "chat_error") {
    addMessage("", msg.text, true);
  }
}

function sizeCanvas(width, height) {
  canvasWidth = width;
  canvasHeight = height;

  if (canvasHandedOver) {
    // Reconnected - the worker still owns the canvas, so just let it know the size.
    frameWorker.postMessage({ type: "resize", width, height });
  } else {
    // Size the element *before* handing it over: `transferControlToOffscreen` may only be
    // called once and the page can't change the size afterwards, so the intrinsic size that
    // `object-fit: contain` letterboxes against has to be correct up front.
    canvas.width = width;
    canvas.height = height;
    canvasHandedOver = true;
    const offscreen = canvas.transferControlToOffscreen();
    frameWorker.postMessage({ type: "canvas", canvas: offscreen, width, height }, [offscreen]);
  }
}

function connectEvents() {
  clearTimeout(eventsReconnectTimer);
  eventsSocket = new WebSocket(`${wsBase}/ws`);

  eventsSocket.onopen = () => {
    eventsConnected = true;
    updateConnState();
    // The server replays its recent chat messages on every connect, so drop the ones we
    // already have to not show them twice. Messages older than the server's history are lost
    // that way, which is fine - the chat is not meant to be an archive.
    chatMessages.replaceChildren();
    updateChatJump();
  };
  eventsSocket.onmessage = (event) => handleServerMessage(JSON.parse(event.data));
  eventsSocket.onclose = () => {
    eventsSocket = null;
    eventsConnected = false;
    updateConnState();
    // Don't reconnect while the page is hidden, see the `visibilitychange` listener below.
    if (!document.hidden) {
      eventsReconnectTimer = setTimeout(connectEvents, 1000);
    }
  };
  eventsSocket.onerror = () => eventsSocket?.close();
}

function startFrameWorker() {
  const worker = new Worker("frame-worker.js");

  worker.onmessage = ({ data: msg }) => {
    if (msg.type === "open") {
      framesConnected = true;
      updateConnState();
    } else if (msg.type === "close") {
      framesConnected = false;
      updateConnState();
    } else if (msg.type === "fps") {
      fpsEl.textContent = `${msg.fps} fps`;
      stFps.textContent = `${msg.fps} fps`;
    } else if (msg.type === "color") {
      cursorColor = msg;
      updateCoordReadout();
    } else if (msg.type === "snapshot") {
      saveSnapshot(msg.blob);
    }
  };

  worker.postMessage({ type: "start", url: `${wsBase}/ws/frames` });
  return worker;
}

// Close both websockets while the tab is in the background and reconnect once it is visible again.
// Nothing is composited for a hidden tab anyway, while the server happily keeps pushing a few
// hundred Mbit/s at us. Closing also drops our frame subscription on the server, which stops
// compressing frames entirely once the last viewer is gone. Stats and chat aren't shown either, and
// the server replays the recent chat messages when we reconnect.
document.addEventListener("visibilitychange", () => {
  frameWorker?.postMessage({ type: "paused", paused: document.hidden });
  if (document.hidden) {
    clearTimeout(eventsReconnectTimer);
    eventsSocket?.close();
  } else if (!eventsSocket) {
    connectEvents();
  }
});

// Decompressing the frames needs the Compression Streams API, and we hand the canvas to a
// worker to keep the frame path off the main thread. Without either we can't show a single
// frame, so we say so instead of leaving the user with a canvas that stays black forever.
// Note that every browser shipping DecompressionStream also has OffscreenCanvas, so this
// excludes nobody who wasn't excluded before.
if (typeof DecompressionStream === "undefined"
  || typeof Worker === "undefined"
  || typeof canvas.transferControlToOffscreen !== "function") {
  document.getElementById("unsupported").hidden = false;
  fpsEl.hidden = true;
  stFps.textContent = "unsupported";
} else {
  frameWorker = startFrameWorker();
}
// Stats and chat don't need the frames, so they also work in browsers that can't show the canvas.
updateConnState();
connectEvents();

// =====================================================================
// Fullscreen (real)
// =====================================================================
const player = document.getElementById("player");
const fsEnter = document.getElementById("fs-enter");
const fsExit = document.getElementById("fs-exit");

function toggleFullscreen() {
  if (document.fullscreenElement) {
    document.exitFullscreen();
  } else {
    player.requestFullscreen?.();
  }
}
document.getElementById("fullscreen").addEventListener("click", toggleFullscreen);
document.addEventListener("fullscreenchange", () => {
  const fs = !!document.fullscreenElement;
  fsEnter.style.display = fs ? "none" : "";
  fsExit.style.display = fs ? "" : "none";
});

// =====================================================================
// Download the current frame as a PNG
// =====================================================================
// The worker owns the canvas, so it has to encode the PNG for us - `canvas.toBlob` is not
// available for a canvas whose control has been transferred away.
document.getElementById("download").addEventListener("click", () => {
  frameWorker?.postMessage({ type: "snapshot" });
});

function saveSnapshot(blob) {
  // Nothing was drawn yet, so a download would just give us an empty image.
  if (!blob) {
    return;
  }
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  // UTC, so that screenshots sort chronologically no matter which timezone they were taken in.
  link.download = `pixelflut-${new Date().toISOString().slice(0, 19).replace(/:/g, "-")}Z.png`;
  // Some browsers only start the download for links that are part of the document.
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  // Not immediately, as revoking too early can cancel the download that we just started.
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

// =====================================================================
// Cursor coordinate + color readout (on by default)
// =====================================================================
// Restore the saved preference (defaults to on when never set).
let showCoords = localStorage.getItem("showCoords") !== "false";
let cursorX = null; // last cursor position over the player, in client coordinates
let cursorY = null;
const coordReadout = document.getElementById("coord-readout");
// Set while the readout shows a "copied" confirmation instead of the current coordinate.
let copyFeedbackTimer = null;

const toggleCoordsEl = document.getElementById("toggle-coords");
toggleCoordsEl.checked = showCoords;
toggleCoordsEl.addEventListener("change", (e) => {
  showCoords = e.target.checked;
  localStorage.setItem("showCoords", showCoords);
  updateCoordReadout();
});

// Map a point in client coordinates to a pixel of the letterboxed (object-fit: contain) canvas.
// Returns `null` for points next to the canvas, i.e. on the black bars.
function pixelAt(clientX, clientY) {
  if (!canvasWidth || !canvasHeight) {
    return null;
  }
  const rect = canvas.getBoundingClientRect();
  const scale = Math.min(rect.width / canvasWidth, rect.height / canvasHeight);
  const dispW = canvasWidth * scale;
  const dispH = canvasHeight * scale;
  const x = clientX - rect.left - (rect.width - dispW) / 2;
  const y = clientY - rect.top - (rect.height - dispH) / 2;
  if (x < 0 || y < 0 || x >= dispW || y >= dispH) {
    return null;
  }

  return { px: Math.floor(x / scale), py: Math.floor(y / scale) };
}

// The colour under the cursor, as last reported by the worker: `{ px, py, hex }`. The page no
// longer has the pixels itself, so it asks the worker for the one it currently needs.
let cursorColor = null;
let requestedCursor = null;

// Tell the worker which pixel's colour we want. It answers after every frame, so the readout
// stays live even while the pointer doesn't move.
function requestCursorColor(pixel) {
  const key = pixel ? `${pixel.px},${pixel.py}` : null;
  if (key === requestedCursor) {
    return;
  }
  requestedCursor = key;
  frameWorker?.postMessage(
    pixel ? { type: "cursor", px: pixel.px, py: pixel.py } : { type: "cursor", px: null },
  );
}

// Show the pixel coordinate (plus the pixel's color) just below the cursor.
function updateCoordReadout() {
  // While we are showing the "copied" confirmation we leave the readout alone.
  if (copyFeedbackTimer) {
    return;
  }
  const pixel = showCoords && cursorX !== null ? pixelAt(cursorX, cursorY) : null;
  requestCursorColor(pixel);
  if (!pixel) {
    coordReadout.style.display = "none";
    return;
  }
  const { px, py } = pixel;
  // The colour is answered asynchronously, so right after the pointer moves we may not have it
  // for this pixel yet. Show the bare coordinate for that one frame rather than a stale colour.
  const known = cursorColor && cursorColor.px === px && cursorColor.py === py;
  coordReadout.textContent = known ? `${px}, ${py} #${cursorColor.hex}` : `${px}, ${py}`;
  coordReadout.style.left = `${cursorX + 12}px`;
  coordReadout.style.top = `${cursorY + 16}px`;
  coordReadout.style.display = "block";
}

player.addEventListener("mousemove", (e) => {
  cursorX = e.clientX;
  cursorY = e.clientY;
  updateCoordReadout();
});
player.addEventListener("mouseleave", () => {
  cursorX = cursorY = null;
  coordReadout.style.display = "none";
});

// Click a pixel to copy the Pixelflut command for its coordinates, so people don't have to count
// pixels by hand. Only the coordinates, picking a color is up to them.
// The listener is on the canvas (and not on the player), so that clicking the controls on top of
// it doesn't copy anything.
canvas.addEventListener("click", async (e) => {
  const pixel = pixelAt(e.clientX, e.clientY);
  if (!pixel) {
    return;
  }
  const command = `PX ${pixel.px} ${pixel.py}`;
  const copied = await copyText(command);

  // Confirm in place of the coordinate readout, i.e. where the eyes already are.
  coordReadout.textContent = copied ? `copied "${command}" ✓` : command;
  coordReadout.style.left = `${e.clientX + 12}px`;
  coordReadout.style.top = `${e.clientY + 16}px`;
  coordReadout.style.display = "block";
  clearTimeout(copyFeedbackTimer);
  copyFeedbackTimer = setTimeout(() => {
    copyFeedbackTimer = null;
    updateCoordReadout();
  }, 1200);
});

// =====================================================================
// Advertised endpoints (real — sent once in the hello message)
// =====================================================================
const endpointsEl = document.getElementById("endpoints");

// Copy `text` to the clipboard. The async Clipboard API only works in secure contexts (https or
// localhost); breakwater is often viewed over plain http on a LAN, so fall back to the legacy
// textarea + execCommand path there. Returns whether the copy succeeded.
async function copyText(text) {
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

// =====================================================================
// Stats (real — pushed by the server over the same WebSocket)
// =====================================================================
const stIps = document.getElementById("st-ips");
const stIpsSplit = document.getElementById("st-ips-split");
const stTraffic = document.getElementById("st-traffic");
const stTotal = document.getElementById("st-total");
const stConns = document.getElementById("st-conns");
const topTraffic = document.getElementById("top-traffic");

// Format a number with decimal SI prefixes (matches the server's number formatting).
function fmtSI(n, unit) {
  const prefixes = ["", "k", "M", "G", "T", "P", "E"];
  let i = 0;
  while (n >= 1000 && i < prefixes.length - 1) { n /= 1000; i++; }
  const value = i === 0 ? n.toString() : n.toFixed(1);
  return `${value} <small>${prefixes[i]}${unit}</small>`;
}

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
let topSortMode = TOP_SORT_MODES.includes(localStorage.getItem("topSortMode"))
  ? localStorage.getItem("topSortMode")
  : "traffic";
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
const segBtns = document.querySelectorAll(".seg-btn");
function applyTopSortMode() {
  segBtns.forEach((b) => b.classList.toggle("active", b.dataset.mode === topSortMode));
  topSortLabel.textContent = topSortMode; // "traffic" | "total" | "denied"
}
segBtns.forEach((btn) => {
  btn.addEventListener("click", () => {
    topSortMode = btn.dataset.mode;
    localStorage.setItem("topSortMode", topSortMode);
    applyTopSortMode();
    renderTopList();
  });
});
applyTopSortMode(); // reflect the restored preference on load

// =====================================================================
// Chat
// =====================================================================
const chatMessages = document.getElementById("chat-messages");
const chatJump = document.getElementById("chat-jump");
const chatForm = document.getElementById("chat-form");
const chatName = document.getElementById("chat-name");
const chatText = document.getElementById("chat-text");

// Whether the message list is scrolled (close enough to) the bottom, i.e. whether the user is
// following the live conversation instead of reading something further up.
function chatAtBottom() {
  return chatMessages.scrollHeight - chatMessages.scrollTop - chatMessages.clientHeight < 40;
}

function scrollChatToBottom() {
  chatMessages.scrollTop = chatMessages.scrollHeight;
}

// Number of messages that are currently below the visible part of the message list.
function chatMessagesBelow() {
  const listBottom = chatMessages.getBoundingClientRect().bottom;
  let below = 0;
  for (const message of chatMessages.children) {
    if (message.getBoundingClientRect().top >= listBottom) {
      below++;
    }
  }

  return below;
}

// The "jump to latest" button is only useful while there is something to jump to. It also tells
// how many messages are currently below the visible area.
function updateChatJump() {
  if (chatAtBottom()) {
    chatJump.hidden = true;
    return;
  }

  const below = chatMessagesBelow();
  chatJump.textContent = below > 0
    ? `↓ ${below} message${below === 1 ? "" : "s"} below`
    : "↓ Jump to latest";
  chatJump.hidden = false;
}

chatMessages.addEventListener("scroll", updateChatJump);
chatJump.addEventListener("click", () => {
  scrollChatToBottom();
  updateChatJump();
});

// Number of messages we keep in the DOM, so that a viewer which is left running for the whole
// event doesn't accumulate messages forever. The server tells us how many messages it replays on
// connect (in `hello`), and keeping exactly those means a reload shows the same messages as a
// viewer that was open the whole time.
let maxChatMessages = 100;

// Remember the chosen name across reloads; it can be changed at any time.
chatName.value = localStorage.getItem("chatName") || "";
chatName.addEventListener("input", () => {
  localStorage.setItem("chatName", chatName.value.trim());
});

function addMessage(author, text, system = false, ip = null) {
  // Checked *before* adding the message: if the user scrolled up to read something we leave the
  // scroll position alone instead of yanking them back down on every new message.
  const following = chatAtBottom();

  const el = document.createElement("div");
  el.className = system ? "msg system" : "msg";
  if (system) {
    el.textContent = text;
  } else {
    // First line: author name + originating IP (so name spoofing is easy to spot).
    const head = document.createElement("div");
    head.className = "msg-head";
    const a = document.createElement("span");
    a.className = "author";
    a.textContent = author;
    a.style.color = colorFor(author);
    head.appendChild(a);
    if (ip) {
      const ipEl = document.createElement("span");
      ipEl.className = "msg-ip";
      ipEl.textContent = ip;
      head.appendChild(ipEl);
    }
    // Second line: the message text.
    const body = document.createElement("div");
    body.className = "msg-text";
    body.textContent = text;
    el.appendChild(head);
    el.appendChild(body);
  }
  chatMessages.appendChild(el);
  while (chatMessages.childElementCount > maxChatMessages) {
    chatMessages.firstElementChild.remove();
  }
  if (following) {
    scrollChatToBottom();
  }
  updateChatJump();
}

function colorFor(name) {
  let h = 0;
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) % 360;
  return `hsl(${h} 70% 65%)`;
}

chatForm.addEventListener("submit", (e) => {
  e.preventDefault();
  const name = chatName.value.trim();
  const text = chatText.value.trim();
  if (!name) {
    addMessage("", "Please enter your name above before chatting.", true);
    chatName.focus();
    return;
  }
  if (!text) return;
  if (!eventsConnected) {
    addMessage("", "Not connected — please wait a moment and try again.", true);
    return;
  }
  // The server echoes the message back to everyone (including us), so we don't add it locally.
  eventsSocket.send(JSON.stringify({ type: "chat", name, text }));
  chatText.value = "";
});
