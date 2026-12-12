// The `/ws` websocket, which carries the JSON messages from the server: `hello` on connect, `stats`
// about once a second, and the chat. The frames have a websocket of their own, see `canvas.js`.
//
// Modules subscribe to the messages they need with `on(type, handler)`. They do so while they are
// loaded, i.e. before `main.js` calls `connect()`.

import { viewerId, wsUrl } from "./util.js";

const messageHandlers = new Map();
const connectionHandlers = [];
let socket = null;
let reconnectTimer = null;

// Calls `handler(msg)` for every message of the given `type` the server sends.
export function on(type, handler) {
  if (!messageHandlers.has(type)) {
    messageHandlers.set(type, []);
  }
  messageHandlers.get(type).push(handler);
}

// Calls `handler(connected)` whenever the websocket opens or closes.
export function onConnectionChange(handler) {
  connectionHandlers.push(handler);
}

// Sends `msg` as JSON. Returns `false` (and sends nothing) while we are not connected.
export function send(msg) {
  if (socket?.readyState !== WebSocket.OPEN) {
    return false;
  }
  socket.send(JSON.stringify(msg));
  return true;
}

export function connect() {
  clearTimeout(reconnectTimer);
  // Not while the page is hidden, which includes a tab opened in the background. The
  // `visibilitychange` listener below connects once it is shown.
  if (document.hidden) {
    return;
  }
  socket = new WebSocket(wsUrl(`/ws?viewer=${viewerId}`));

  socket.onopen = () => {
    for (const handler of connectionHandlers) {
      handler(true);
    }
  };
  socket.onmessage = (event) => {
    const msg = JSON.parse(event.data);
    for (const handler of messageHandlers.get(msg.type) ?? []) {
      handler(msg);
    }
  };
  socket.onclose = () => {
    socket = null;
    for (const handler of connectionHandlers) {
      handler(false);
    }
    // Don't reconnect while the page is hidden, see the `visibilitychange` listener below.
    if (!document.hidden) {
      reconnectTimer = setTimeout(connect, 1000);
    }
  };
  socket.onerror = () => socket?.close();
}

// Close the websocket while the tab is in the background and reconnect once it is visible again.
// Stats and chat aren't shown while the tab is hidden, and the server replays the recent chat
// messages when we reconnect.
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    clearTimeout(reconnectTimer);
    socket?.close();
  } else if (!socket) {
    connect();
  }
});
