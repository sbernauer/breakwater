// The chat in the sidebar.

import { on, onConnectionChange, send } from "./connection.js";
import { loadSetting, saveSetting } from "./util.js";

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
chatName.value = loadSetting("chatName") || "";
chatName.addEventListener("input", () => {
  saveSetting("chatName", chatName.value.trim());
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
  // The server echoes the message back to everyone (including us), so we don't add it locally.
  if (!send({ type: "chat", name, text })) {
    addMessage("", "Not connected — please wait a moment and try again.", true);
    return;
  }
  chatText.value = "";
});

on("hello", (msg) => {
  maxChatMessages = msg.chat_history_len ?? maxChatMessages;
});
on("chat", (msg) => addMessage(msg.name, msg.text, false, msg.ip));
on("chat_error", (msg) => addMessage("", msg.text, true));
onConnectionChange((connected) => {
  if (connected) {
    // The server replays its recent chat messages on every connect, so drop the ones we
    // already have to not show them twice. Messages older than the server's history are lost
    // that way, which is fine - the chat is not meant to be an archive.
    chatMessages.replaceChildren();
    updateChatJump();
  }
});