import { createContext, type ReactNode, useCallback, useContext, useId, useLayoutEffect, useRef, useState } from "react";
import { useLocation } from "react-router";

type Question = { action: string; message: string; danger: boolean; finish: (answer: boolean) => void };
const Ask = createContext<(question: Question | null) => void>(() => { throw new Error("Missing confirmation provider"); });

// Cancel if the originating form closes, the account changes or the user
// navigates away before answering. Never submit on an implicit dismissal.
export function useConfirmation() {
  const ask = useContext(Ask);
  const pending = useRef<Question | null>(null);
  const { key } = useLocation();
  useLayoutEffect(() => () => pending.current?.finish(false), [key]);
  return useCallback((action: string, message: string, danger = true) => new Promise<boolean>((resolve) => {
    pending.current?.finish(false);
    const question: Question = {
      action, message, danger,
      finish(answer) {
        if (pending.current !== question) return;
        pending.current = null;
        resolve(answer);
        ask(null);
      },
    };
    pending.current = question;
    ask(question);
  }), [ask]);
}

// Native modal focus and inertness also work on top of an edit dialog.
// Cancel comes first so pressing Enter never confirms a destructive action.
export function ConfirmationProvider({ children }: { children: ReactNode }) {
  const [question, setQuestion] = useState<Question | null>(null);
  const active = useRef<Question | null>(null);
  const dialog = useRef<HTMLDialogElement>(null);
  const ask = useCallback((next: Question | null) => {
    if (next) active.current?.finish(false);
    // Close while the dialog is still in the document so the browser
    // restores focus to the invoking control before React removes it.
    if (!next) dialog.current?.close();
    active.current = next;
    setQuestion(next);
  }, []);
  const id = useId();
  useLayoutEffect(() => {
    const node = dialog.current;
    if (!node || !question) return;
    node.showModal();
    return () => node.close();
  }, [question]);
  return (
    <Ask.Provider value={ask}>
      {children}
      {question && (
        <dialog ref={dialog} className="dialog confirmation" aria-labelledby={id} aria-describedby={`${id}-message`}
          onCancel={(event) => { event.preventDefault(); question.finish(false); }}
          onKeyDown={(event) => event.stopPropagation()}>
          <h2 id={id}>{question.action}</h2>
          <p id={`${id}-message`}>{question.message}</p>
          <div className="dialog-actions">
            <button type="button" className="secondary-button" onClick={() => question.finish(false)}>Cancel</button>
            <button type="button" className={question.danger ? "danger-button" : "primary-button"} onClick={() => question.finish(true)}>{question.action}</button>
          </div>
        </dialog>
      )}
    </Ask.Provider>
  );
}
