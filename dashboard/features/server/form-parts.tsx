import { LoaderCircle } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { AuthenticationRequired, errorText } from "../../lib/http";
import type { Changes, ServerPage as Page } from "./model";

// Sends changes, which restart the server once it takes them.
export type Save = (changes: Changes) => Promise<void>;
export type FormProps = { page: Page; save: Save };

// Changes when the settings a form shows do, so it starts over with them, and
// edits in the other forms stay. Uploads all look alike, so once the server
// has restarted with a new one it changes too.
export function formKey(page: Page, prefixes: readonly string[]) {
  const settings = Object.entries(page.settings).filter(([name]) => prefixes.some((prefix) => name.startsWith(prefix)));
  const text = JSON.stringify(settings);
  return text.includes('"uploaded"') ? `${page.revision}${text}` : text;
}

// A form's submit button, and what went wrong.
export function useSaving(save: Save) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const submit = async (changes: Changes) => {
    setBusy(true);
    setError(null);
    try {
      await save(changes);
    } catch (failure) {
      if (failure instanceof AuthenticationRequired || !mounted.current) return;
      setError(errorText(failure, "The settings could not be saved."));
    } finally {
      if (mounted.current) setBusy(false);
    }
  };
  return { busy, error, submit };
}

export function SaveRow({ busy, error, problem, changed, label = "Save and restart" }: { busy: boolean; error: string | null; problem: string | null; changed: boolean; label?: string }) {
  return (
    <>
      {error && <p role="alert" className="form-error">{error}</p>}
      {!error && changed && problem && <p className="field-help">{problem}</p>}
      <div><button className="primary-button" disabled={busy || !changed || problem !== null}>{busy && <LoaderCircle size={16} className="spin" />} {busy ? "Checking…" : label}</button></div>
    </>
  );
}
