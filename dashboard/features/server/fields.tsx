import { FileCheck2, Lock, Upload } from "lucide-react";
import { type ChangeEvent, type ReactNode, useId, useState } from "react";
import { NOT_A_LOGIN_FIELD, NOT_A_LOGIN_PASSWORD } from "../../lib/autofill";
import type { FileValue } from "./model";

// The server's limit on an uploaded certificate or key.
const MAX_FILE_BYTES = 256 * 1024;

export function TextField({ label, value, onChange, help, ...input }: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  help?: ReactNode;
  placeholder?: string;
  type?: "text" | "email" | "number";
  required?: boolean;
  min?: number;
  disabled?: boolean;
}) {
  const id = useId();
  return (
    <>
      <label htmlFor={id}>{label}
        <input id={id} value={value} onChange={(event) => onChange(event.target.value)} aria-describedby={help ? `${id}-help` : undefined} spellCheck={false} {...NOT_A_LOGIN_FIELD} {...input} />
      </label>
      {help && <small id={`${id}-help`} className="field-help">{help}</small>}
    </>
  );
}

// Addresses, one a line.
export function ListField({ label, value, onChange, help, disabled }: { label: string; value: string; onChange: (value: string) => void; help: ReactNode; disabled?: boolean }) {
  const id = useId();
  return (
    <>
      <label htmlFor={id}>{label}
        <textarea id={id} {...NOT_A_LOGIN_FIELD} rows={3} value={value} onChange={(event) => onChange(event.target.value)} aria-describedby={`${id}-help`} spellCheck={false} disabled={disabled} />
      </label>
      <small id={`${id}-help`} className="field-help">{help}</small>
    </>
  );
}

// One of a few ways to do something, with what each means.
export function Choice<Value extends string>({ legend, value, options, onChange, disabled }: {
  legend: string;
  value: Value;
  options: readonly { value: Value; label: string; detail: string }[];
  onChange: (value: Value) => void;
  disabled?: boolean;
}) {
  const name = useId();
  return (
    <fieldset className="choice-list" disabled={disabled}>
      <legend>{legend}</legend>
      {options.map((option) => (
        <label key={option.value}>
          <input type="radio" name={name} checked={value === option.value} onChange={() => onChange(option.value)} />
          <span><strong>{option.label}</strong>{option.detail}</span>
        </label>
      ))}
    </fieldset>
  );
}

// A password or passphrase. A saved one isn't shown, only that there is one.
export function SecretField({ label, value, onChange, help, optional, disabled }: {
  label: string;
  value: FileValue | null;
  onChange: (value: FileValue | null) => void;
  help?: ReactNode;
  optional?: boolean;
  disabled?: boolean;
}) {
  const id = useId();
  // The saved one, to go back to when what was typed is deleted.
  const [saved] = useState(value);
  const typed = value !== null && typeof value === "object" && "text" in value ? value.text : "";
  return (
    <>
      <label htmlFor={id}>{label}{optional && " (optional)"}
        <input
          id={id}
          type="password"
          {...NOT_A_LOGIN_PASSWORD}
          value={typed}
          placeholder={typeof saved === "string" ? `In ${saved}` : saved ? "Saved; type to replace it" : ""}
          onChange={(event) => onChange(event.target.value ? { text: event.target.value } : saved)}
          aria-describedby={help ? `${id}-help` : undefined}
          disabled={disabled}
        />
      </label>
      {help && <small id={`${id}-help`} className="field-help">{help}</small>}
    </>
  );
}

// A certificate or key: uploaded, or already on the server.
export function FileField({ label, value, onChange, accept, help, optional, disabled }: {
  label: string;
  value: FileValue | null;
  onChange: (value: FileValue | null) => void;
  accept?: string;
  help?: ReactNode;
  optional?: boolean;
  disabled?: boolean;
}) {
  const id = useId();
  const [picked, setPicked] = useState<string | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [byPath, setByPath] = useState(typeof value === "string");

  const pick = async (event: ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (!file) return;
    if (file.size === 0 || file.size > MAX_FILE_BYTES) {
      setProblem(file.size === 0 ? `${file.name} is empty.` : `${file.name} is too large to be a certificate or key.`);
      return;
    }
    const bytes = new Uint8Array(await file.arrayBuffer());
    setProblem(null);
    setPicked(file.name);
    onChange({ base64: window.btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join("")) });
  };

  return (
    <div className="form-stack-field server-file">
      <label htmlFor={id}>{label}{optional && " (optional)"}</label>
      {byPath
        ? <input id={id} {...NOT_A_LOGIN_FIELD} value={typeof value === "string" ? value : ""} placeholder="/etc/ssl/private/file.pem" onChange={(event) => onChange(event.target.value || null)} spellCheck={false} disabled={disabled} />
        : (
          <div className="server-file-row">
            <span className={value ? "server-file-name" : "server-file-name empty"}>
              {value ? <><FileCheck2 size={15} aria-hidden="true" />{picked ?? "Uploaded"}</> : "No file"}
            </span>
            <span className="secondary-button server-file-pick">
              <Upload size={15} aria-hidden="true" />{value ? "Replace" : "Upload"}
              <input id={id} type="file" accept={accept} onChange={(event) => void pick(event)} disabled={disabled} aria-describedby={help ? `${id}-help` : undefined} />
            </span>
            {value && optional && <button type="button" className="link-button" onClick={() => { setPicked(null); onChange(null); }} disabled={disabled}>Remove</button>}
          </div>
        )}
      {problem && <p role="alert" className="form-error">{problem}</p>}
      <small id={`${id}-help`} className="field-help server-file-help">
        {help}{help && " "}
        <button type="button" className="link-button" disabled={disabled} onClick={() => { setByPath(!byPath); setPicked(null); onChange(null); }}>{byPath ? "Upload it instead" : "Use a file on the server instead"}</button>
      </small>
    </div>
  );
}

// Says who sets what the form can't change.
export function LockedNote({ sources }: { sources: readonly string[] }) {
  if (!sources.length) return null;
  return <p className="server-locked"><Lock size={14} aria-hidden="true" /><span>Some of this is set by {[...new Set(sources)].join(", ").replace(/, ([^,]*)$/u, " and $1")}, and can only be changed there.</span></p>;
}
