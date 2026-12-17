// The session's chat with the person at the device (crates/chat): plain
// text both ways, kept for as long as the session lasts, reconnects
// included. Nothing of it is stored anywhere.

// What one message may hold: the Agent drops a longer one, or one that is
// blank or has a NUL (agent/protocol/src/control.rs `valid_chat_text`).
export const MAX_CHAT_BYTES = 4 * 1024;
// Messages kept; older ones scroll away.
export const MAX_TRANSCRIPT = 200;

export type ChatMessage = {
  id: number;
  // The technician wrote it.
  outgoing: boolean;
  text: string;
  at: number;
};

export type ChatState = {
  // The device's Agent can show the chat: it said so this connection.
  available: boolean;
  messages: readonly ChatMessage[];
  // Messages from the device the technician hasn't seen.
  unread: number;
  open: boolean;
};

export const EMPTY_CHAT: ChatState = { available: false, messages: [], unread: 0, open: false };

const utf8 = new TextEncoder();

// Why `text` can't be sent, or null when it can.
export function chatTextProblem(text: string): string | null {
  if (!text.trim()) return "Write a message first.";
  if (text.includes("\0")) return "The message has a character the device can’t show.";
  const bytes = utf8.encode(text).length;
  if (bytes > MAX_CHAT_BYTES) return `The message is too long by ${(bytes - MAX_CHAT_BYTES).toLocaleString()} bytes.`;
  return null;
}

let nextId = 1;

export function appendMessage(state: ChatState, outgoing: boolean, text: string, at: number): ChatState {
  const messages = [...state.messages, { id: nextId++, outgoing, text, at }];
  if (messages.length > MAX_TRANSCRIPT) messages.splice(0, messages.length - MAX_TRANSCRIPT);
  return { ...state, messages, unread: !outgoing && !state.open ? state.unread + 1 : state.unread };
}
