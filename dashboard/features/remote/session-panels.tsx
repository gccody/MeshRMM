// What shows beside and over the device's screen: the chat, the transfers'
// progress, the diagnostics overlay, and the toolbox's results.
import { Send, Square, X } from "lucide-react";
import { type FormEvent, type KeyboardEvent, useEffect, useRef, useState } from "react";
import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { timeFormat } from "../../lib/format";
import { ModalDialog } from "../../lib/modal-dialog";
import { RunResult } from "../toolbox/run-result";
import { type ChatState, chatTextProblem } from "./chat";
import type { RemoteSession } from "./session";
import type { ToolsEvent } from "./session-tools";
import { type Progress, type TransfersState, progressPercent, progressText } from "./transfer";

const messageTime = timeFormat({ hour: "numeric", minute: "2-digit" });

// The chat with the person at the device, which shows on its screen.
export function ChatPanel({ session, chat, deviceName }: { session: RemoteSession; chat: ChatState; deviceName: string }) {
  const [text, setText] = useState("");
  const list = useRef<HTMLOListElement>(null);
  const count = chat.messages.length;
  useEffect(() => {
    const element = list.current;
    if (element) element.scrollTop = element.scrollHeight;
  }, [count]);
  const problem = text.trim() ? chatTextProblem(text) : null;
  const send = (event?: FormEvent) => {
    event?.preventDefault();
    if (!text.trim() || problem) return;
    if (session.sendChat(text)) setText("");
  };
  // Enter sends; Shift+Enter starts a new line.
  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      send();
    }
  };
  return (
    <aside className="remote-chat" aria-labelledby="remote-chat-title">
      <header>
        <strong id="remote-chat-title">Chat</strong>
        <span>{chat.available ? `With the person at ${deviceName}` : "Unavailable until the device connects"}</span>
        <button type="button" className="row-button" aria-label="Close the chat" title="Close the chat" onClick={() => session.setChatOpen(false)}><X size={15} aria-hidden="true" /></button>
      </header>
      <ol ref={list} className="remote-chat-messages" aria-live="polite">
        {count === 0 && <li className="remote-chat-empty">Your messages show in a window on the device’s screen, where the person there can answer.</li>}
        {chat.messages.map((message) => (
          <li key={message.id} data-outgoing={message.outgoing || undefined}>
            <span className="remote-chat-meta">{message.outgoing ? "You" : "The device’s user"} · {messageTime(message.at)}</span>
            <p>{message.text}</p>
          </li>
        ))}
      </ol>
      <form onSubmit={send}>
        <textarea
          {...NOT_A_LOGIN_FIELD}
          rows={2}
          value={text}
          placeholder="Write a message"
          aria-label="Message"
          aria-invalid={problem !== null}
          disabled={!chat.available}
          onChange={(event) => setText(event.target.value)}
          onKeyDown={onKeyDown}
        />
        {problem && <p className="dialog-error" role="alert">{problem}</p>}
        <button className="primary-button" disabled={!chat.available || !text.trim() || problem !== null}><Send size={15} aria-hidden="true" />Send</button>
      </form>
    </aside>
  );
}

function TransferRow({ verb, progress, onStop }: { verb: string; progress: Progress; onStop?: () => void }) {
  const percent = progressPercent(progress);
  return (
    <div className="remote-transfer">
      <span className="remote-transfer-name">{verb} {progress.name ? `“${progress.name}”` : "files"}</span>
      <progress max={100} value={percent} aria-label={`${verb} files`} />
      <span className="remote-transfer-text">{progressText(progress)}</span>
      {onStop && <button type="button" className="row-button" title="Stop sending" aria-label="Stop sending" onClick={onStop}><Square size={14} aria-hidden="true" /></button>}
    </div>
  );
}

// The files on their way, either way.
export function TransfersBar({ session, transfers }: { session: RemoteSession; transfers: TransfersState }) {
  if (!transfers.sending && !transfers.receiving) return null;
  return (
    <div className="remote-transfers" role="status">
      {transfers.sending && <TransferRow verb="Sending" progress={transfers.sending} onStop={() => session.stopSending()} />}
      {transfers.queued > 0 && <span className="remote-transfer-queued">{transfers.queued} more to send</span>}
      {transfers.receiving && <TransferRow verb="Receiving" progress={transfers.receiving} />}
    </div>
  );
}

// A script's result, or why a run or file failed.
export function ToolsEventDialog({ event, deviceName, onClose }: { event: ToolsEvent; deviceName: string; onClose: () => void }) {
  return (
    <ModalDialog className="dialog toolbox-modal" labelledBy="remote-tools-event-title" onClose={onClose}>
      <button type="button" className="modal-close" aria-label="Close" onClick={onClose}><X size={16} aria-hidden="true" /></button>
      {event.kind === "run" ? (
        <>
          <h2 id="remote-tools-event-title">{event.run.script_name}</h2>
          <RunResult run={event.run} deviceName={deviceName} />
        </>
      ) : (
        <>
          <h2 id="remote-tools-event-title">{event.title}</h2>
          <p>{event.message}</p>
        </>
      )}
      <div className="dialog-actions">
        <button type="button" className="primary-button" onClick={onClose}>OK</button>
      </div>
    </ModalDialog>
  );
}
