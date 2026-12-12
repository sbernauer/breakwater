// The player: the canvas showing the frames, its overlays (FPS, connection state, cursor readout)
// and its controls (fullscreen, PNG download).

import { on, onConnectionChange } from "./connection.js";
import { activeTab, onTabChange } from "./tabs.js";
import { copyText, loadSetting, saveSetting, viewerId, wsUrl } from "./util.js";

// =====================================================================
// Live canvas stream (real)
// =====================================================================
const canvas = document.getElementById("canvas");
const fpsEl = document.getElementById("fps");
const stFps = document.getElementById("st-fps");
const stRes = document.getElementById("st-res");

// The frame worker owns the `/ws/frames` websocket and the canvas; see the top of `frame-worker.js`
// for why. The JSON messages arrive on `/ws`, see `connection.js`.
let frameWorker = null;
// Set once the frame worker's script has loaded, see `startFrameWorker`.
let frameWorkerReady = false;
let framesConnected = false;
let eventsConnected = false;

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

function sizeCanvas(width, height) {
  canvasWidth = width;
  canvasHeight = height;

  // A canvas handed to a worker whose script then fails to load could never be handed over
  // again, so we wait until the worker is there. Its `ready` message brings us back here.
  if (!frameWorkerReady) {
    return;
  }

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

on("hello", (msg) => {
  // Sent once on connect, with the canvas dimensions.
  stRes.textContent = `${msg.width}×${msg.height}`;
  // Without a frame worker there is no canvas to show the frames on.
  if (frameWorker) {
    sizeCanvas(msg.width, msg.height);
  }
});
onConnectionChange((connected) => {
  eventsConnected = connected;
  updateConnState();
});

function startFrameWorker() {
  const worker = new Worker("frame-worker.js");

  worker.onmessage = ({ data: msg }) => {
    if (msg.type === "ready") {
      frameWorkerReady = true;
      // The `hello` may have arrived while the worker was still loading.
      if (canvasWidth) {
        sizeCanvas(canvasWidth, canvasHeight);
      }
    } else if (msg.type === "open") {
      framesConnected = true;
      updateConnState();
    } else if (msg.type === "close") {
      framesConnected = false;
      updateConnState();
    } else if (msg.type === "fps") {
      fpsEl.textContent = `${msg.fps} fps`;
      stFps.textContent = framesPaused() ? "paused" : `${msg.fps} fps`;
    } else if (msg.type === "color") {
      cursorColor = msg;
      updateCoordReadout();
    } else if (msg.type === "snapshot") {
      saveSnapshot(msg.blob);
    }
  };
  // Before `ready`, an error means that the worker's script failed to load, e.g. because the
  // server was restarting. Such a worker silently drops every message we send it, so we replace
  // it - after a second, so that a server which is down doesn't get a request storm. Later
  // errors are bugs in the worker, which the browser already reports in the console.
  worker.onerror = () => {
    if (frameWorkerReady) {
      return;
    }
    worker.terminate();
    setTimeout(() => {
      frameWorker = startFrameWorker();
    }, 1000);
  };

  worker.postMessage({ type: "start", url: wsUrl(`/ws/frames?viewer=${viewerId}`), paused: framesPaused() });
  return worker;
}

// Close the frames websocket while nobody can see the canvas - because the browser tab is hidden or
// the network map is shown instead - and reconnect once it is visible again. Nothing is composited
// for a hidden canvas anyway, while the server happily keeps pushing a few hundred Mbit/s at us.
// Closing also drops our frame subscription on the server, which stops compressing frames entirely
// once the last viewer is gone.
function framesPaused() {
  return document.hidden || activeTab() !== "canvas";
}
function updateFramesPaused() {
  frameWorker?.postMessage({ type: "paused", paused: framesPaused() });
}
document.addEventListener("visibilitychange", updateFramesPaused);
onTabChange(updateFramesPaused);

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
updateConnState();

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
let showCoords = loadSetting("showCoords") !== "false";
let cursorX = null; // last cursor position over the player, in client coordinates
let cursorY = null;
const coordReadout = document.getElementById("coord-readout");
// Set while the readout shows a "copied" confirmation instead of the current coordinate.
let copyFeedbackTimer = null;

const toggleCoordsEl = document.getElementById("toggle-coords");
toggleCoordsEl.checked = showCoords;
toggleCoordsEl.addEventListener("change", (e) => {
  showCoords = e.target.checked;
  saveSetting("showCoords", showCoords);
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

