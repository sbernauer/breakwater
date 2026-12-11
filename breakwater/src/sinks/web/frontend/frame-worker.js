// Frame worker.
//
// The worker owns the websocket, decompresses every frame and paints it onto the canvas that the
// page transfers to it. The main thread therefore never touches a multi-megabyte frame; it only
// relays chat/stats JSON and UI events. That keeps DOM work (chat, the stats list) from stalling
// rendering and, more importantly, gets decoding off the one thread that also has to run layout and
// compositing.

"use strict";

let socket = null;
let socketUrl = null;
let reconnectTimer = null;
let paused = false;      // set while the page is hidden

let offscreen = null;
let ctx = null;
let imageData = null;    // reused ImageData sized to the canvas

let latest = null;       // newest compressed frame not yet decoded; older ones are dropped
let decoding = false;
let framesThisSecond = 0;
let framesDrawn = 0;
let cursor = null;       // pixel whose colour the page wants reported, or null

// Pool of decode workers. Inflating is the dominant client-side cost - at 1920x1080 it is ~97%
// of the client-side frame cost - and it parallelises cleanly across the server's
// independently-compressed chunks, so we spread each frame over several threads.
//
// Capped at 4 on purpose. Measured at 1920x1080 on a busy canvas, the decode time per frame
// falls off sharply and then flattens, while CPU keeps climbing roughly linearly with the
// number of slots:
//
//   slots:            1       2       4       8
//   Chrome:        17.3ms  12.2ms   9.1ms   6.6ms      (71% -> 80% -> 89% -> 106% CPU)
//   Firefox:       29.9ms  18.8ms  12.9ms   9.2ms
//
// Four slots already leave ~60% of the 33.3ms frame slot free even on the slower engine, which
// is all the headroom we need; buying the rest would just burn a viewer's battery. One core is
// also left over for the frame worker (assembling + painting) and the page (UI).
const POOL_SIZE = Math.max(1, Math.min(4, (navigator.hardwareConcurrency || 4) - 1));
const pool = [];
// One reusable output buffer per pool slot, handed back and forth with the worker so a steady
// 30 fps doesn't allocate (and collect) megabytes per second.
const spareBuffers = [];
const pendingJobs = new Map();
let nextJobId = 1;

function createPool() {
  for (let slot = 0; slot < POOL_SIZE; slot++) {
    // Relative to this worker's own URL.
    const worker = new Worker("decode-worker.js");
    worker.onmessage = ({ data }) => {
      const job = pendingJobs.get(data.id);
      if (job) {
        pendingJobs.delete(data.id);
        job.resolve(data);
      }
    };
    // A dead worker must not leave `decodeFrameInto` awaiting forever - that would wedge the
    // decode loop and freeze the canvas on its last frame.
    worker.onerror = () => {
      for (const [id, job] of pendingJobs) {
        if (job.slot === slot) {
          pendingJobs.delete(id);
          job.resolve({ id, ok: false, error: "decode worker crashed" });
        }
      }
    };
    pool.push(worker);
    spareBuffers.push(null);
  }
}

// A frame arrives as several zlib-compressed chunks packed into one message, so the server can
// compress them in parallel - and so can we. Layout (little-endian):
//   u32  chunkCount
//   u32  compressedLen   × chunkCount
//   compressed bytes     (chunks back-to-back, in order)
// Decompressing each chunk and concatenating the output in order reproduces the full RGBA
// framebuffer, which ends up in `dest` (the ImageData backing store).
async function decodeFrameInto(buffer, dest) {
  const header = new DataView(buffer);
  const chunkCount = buffer.byteLength >= 4 ? header.getUint32(0, true) : 0;
  const headerLen = (1 + chunkCount) * 4;
  // Validate the header *before* dispatching any work, so a bogus length can't leave jobs
  // in flight that nobody is waiting for.
  if (chunkCount < 1 || headerLen > buffer.byteLength) {
    throw new Error(`frame header claims ${chunkCount} chunks, which does not fit the message`);
  }

  const lengths = [];
  // `offsets[i]` is where chunk `i`'s compressed bytes start, so a band's byte range is just
  // `offsets[lo] .. offsets[hi]`.
  const offsets = [headerLen];
  for (let i = 0; i < chunkCount; i++) {
    const len = header.getUint32(4 + i * 4, true);
    lengths.push(len);
    offsets.push(offsets[i] + len);
  }
  if (offsets[chunkCount] !== buffer.byteLength) {
    throw new Error(
      `frame is ${buffer.byteLength} bytes, but its header describes ${offsets[chunkCount]}`,
    );
  }

  // The server splits the framebuffer into `chunkCount` contiguous ranges of
  // `ceil(total / chunkCount)` bytes (only the last one is shorter), so we know where every
  // chunk's output belongs without decompressing them in order. Deriving it from the
  // transmitted `chunkCount` keeps this working whatever the server's
  // FRAME_COMPRESSION_CHUNKS is set to.
  const total = dest.length;
  const chunkSize = Math.ceil(total / chunkCount);

  // Hand each slot a contiguous run of chunks, i.e. one band of the framebuffer.
  const slots = Math.min(pool.length, chunkCount);
  const perSlot = Math.ceil(chunkCount / slots);
  const jobs = [];
  for (let slot = 0; slot < slots; slot++) {
    const lo = slot * perSlot;
    const hi = Math.min(lo + perSlot, chunkCount);
    if (lo >= hi) {
      break;
    }
    const bandStart = lo * chunkSize;
    const bandLength = Math.min(hi * chunkSize, total) - bandStart;
    // A copy of this band's compressed bytes, so it can be transferred (rather than cloned)
    // into the worker. It is a fraction of the frame, and the alternative - cloning the whole
    // message per slot - would be strictly more work.
    const compressed = buffer.slice(offsets[lo], offsets[hi]);
    const out = spareBuffers[slot];
    spareBuffers[slot] = null;

    const id = nextJobId++;
    const transfer = out ? [compressed, out] : [compressed];
    jobs.push(new Promise((resolve) => {
      pendingJobs.set(id, { resolve, slot });
      pool[slot].postMessage(
        { id, compressed, lengths: lengths.slice(lo, hi), chunkSize, bandLength, out },
        transfer,
      );
    }).then((result) => ({ ...result, slot, bandStart, bandLength })));
  }

  // These never reject - a failed band comes back as `ok: false` - so no job can be orphaned.
  const results = await Promise.all(jobs);

  // Take the buffers back for reuse first, so a failing band doesn't cost us the buffer.
  for (const result of results) {
    if (result.out) {
      spareBuffers[result.slot] = result.out;
    }
  }
  const failed = results.find((result) => !result.ok);
  if (failed) {
    throw new Error(failed.error);
  }
  for (const result of results) {
    dest.set(new Uint8Array(result.out, 0, result.bandLength), result.bandStart);
  }
}

// Decode and paint whatever the newest frame is. Deliberately *not* driven by
// requestAnimationFrame: the compositor picks the canvas up on its own, so tying decoding to
// vsync would only mean a decode that overruns a frame slot costs a whole extra one.
async function pump() {
  if (decoding) {
    return;
  }
  decoding = true;
  try {
    // If decoding can't keep up, intermediate frames are dropped rather than queued, which
    // keeps latency low - we always draw the most recent state of the canvas.
    while (latest && imageData) {
      const buffer = latest;
      latest = null;
      try {
        await decodeFrameInto(buffer, imageData.data);
        ctx.putImageData(imageData, 0, 0);
        framesThisSecond++;
        framesDrawn++;
        reportCursor();
      } catch (err) {
        // Ignore a corrupt/partial frame and wait for the next one.
      }
    }
  } finally {
    decoding = false;
  }
}

// The page can no longer read the pixels itself, so the colour under the cursor is reported
// from here - after every frame, so it stays live even while the pointer doesn't move.
function reportCursor() {
  if (!cursor || !imageData) {
    return;
  }
  const { px, py } = cursor;
  if (px < 0 || py < 0 || px >= imageData.width || py >= imageData.height) {
    return;
  }
  const i = (py * imageData.width + px) * 4;
  const d = imageData.data;
  const hex = [d[i], d[i + 1], d[i + 2]]
    .map((c) => c.toString(16).padStart(2, "0"))
    .join("");
  self.postMessage({ type: "color", px, py, hex });
}

function resize(width, height) {
  if (!offscreen || (offscreen.width === width && offscreen.height === height && imageData)) {
    return;
  }
  offscreen.width = width;
  offscreen.height = height;
  imageData = new ImageData(width, height);
}

function connect() {
  clearTimeout(reconnectTimer);
  socket = new WebSocket(socketUrl);
  socket.binaryType = "arraybuffer";

  socket.onopen = () => self.postMessage({ type: "open" });
  socket.onmessage = (event) => {
    if (typeof event.data === "string") {
      // hello/stats/chat are the page's business, not ours.
      self.postMessage({ type: "text", data: event.data });
    } else {
      latest = event.data;
      pump();
    }
  };
  socket.onclose = () => {
    socket = null;
    self.postMessage({ type: "close" });
    // Don't reconnect while the page is hidden, see the `visibility` message below.
    if (!paused) {
      reconnectTimer = setTimeout(connect, 1000);
    }
  };
  socket.onerror = () => socket?.close();
}

async function snapshot() {
  // Nothing drawn yet, so a download would just give us an empty image.
  if (!offscreen || framesDrawn === 0) {
    self.postMessage({ type: "snapshot", blob: null });
    return;
  }
  try {
    self.postMessage({
      type: "snapshot",
      blob: await offscreen.convertToBlob({ type: "image/png" }),
    });
  } catch (err) {
    self.postMessage({ type: "snapshot", blob: null });
  }
}

self.onmessage = ({ data: msg }) => {
  switch (msg.type) {
    case "start":
      socketUrl = msg.url;
      createPool();
      connect();
      break;
    case "canvas":
      offscreen = msg.canvas;
      // `alpha: false` lets the compositor skip blending; the server forces every pixel to be
      // opaque anyway, so there is nothing to blend.
      ctx = offscreen.getContext("2d", { alpha: false });
      resize(msg.width, msg.height);
      pump();
      break;
    case "resize":
      resize(msg.width, msg.height);
      break;
    case "cursor":
      cursor = msg.px === null ? null : { px: msg.px, py: msg.py };
      reportCursor();
      break;
    case "chat":
      if (socket && socket.readyState === WebSocket.OPEN) {
        socket.send(JSON.stringify({ type: "chat", name: msg.name, text: msg.text }));
      }
      break;
    case "snapshot":
      snapshot();
      break;
    case "visibility":
      paused = msg.hidden;
      if (msg.hidden) {
        clearTimeout(reconnectTimer);
        socket?.close();
      } else if (!socket) {
        connect();
      }
      break;
  }
};

setInterval(() => {
  self.postMessage({ type: "fps", fps: framesThisSecond });
  framesThisSecond = 0;
}, 1000);
