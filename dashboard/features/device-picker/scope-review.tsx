import { Search, X } from "lucide-react";
import { useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { ModalDialog } from "../../lib/modal-dialog";
import { useCompanies } from "../agents/use-devices";
import { useWorkspace } from "../workspace/workspace-context";
import { type TargetDevice, selectionScope } from "./scope";
import "./scope-review.css";

type Scope = ReturnType<typeof selectionScope>;
type Props = { devices: readonly TargetDevice[]; shown?: ReadonlySet<string> };

function useScope({ devices, shown }: Props) {
  const { inventory } = useWorkspace();
  const companies = useCompanies(inventory.devices);
  return useMemo(() => selectionScope(devices, companies, shown), [devices, companies, shown]);
}

function Summary({ scope, count }: { scope: Scope; count: number }) {
  return (
    <span className="scope-summary" role="status">
      <strong>{count} {count === 1 ? "device" : "devices"} selected</strong>
      {scope.hidden.size > 0 && <span className="badge badge-warn">{scope.hidden.size} hidden</span>}
      <span>{scope.summary}</span>
    </span>
  );
}

// In a sticky toolbar, open the full review outside its stacking context.
export function ReviewSelection({ devices, shown, onRemoveHidden }: Props & { onRemoveHidden: (hidden: ReadonlySet<string>) => void }) {
  const scope = useScope({ devices, shown });
  const [open, setOpen] = useState(false);
  const title = useId();
  const opener = useRef<HTMLButtonElement>(null);
  return (
    <>
      <Summary scope={scope} count={devices.length} />
      <button ref={opener} type="button" className="link-button" onClick={() => setOpen(true)} aria-haspopup="dialog">Review selection</button>
      {open && createPortal(
        <ModalDialog className="dialog toolbox-modal" labelledBy={title} onClose={() => setOpen(false)} returnFocus={opener}>
          <button type="button" className="modal-close" onClick={() => setOpen(false)} aria-label="Close"><X size={19} /></button>
          <h2 id={title}>Review selection</h2>
          <Summary scope={scope} count={devices.length} />
          {scope.hidden.size > 0 && <p>Hidden devices are still selected. They aren’t in the current list.</p>}
          <ScopeList devices={devices} scope={scope} />
          <div className="dialog-actions">
            {scope.hidden.size > 0 && <button type="button" className="secondary-button" onClick={() => { onRemoveHidden(scope.hidden); setOpen(false); }}>Remove {scope.hidden.size} hidden</button>}
            <button type="button" className="primary-button" onClick={() => setOpen(false)}>Done</button>
          </div>
        </ModalDialog>,
        document.body,
      )}
    </>
  );
}

// Inside a job dialog, keep review in the existing focus trap.
export function ReviewTargets({ devices, shown }: Props) {
  const scope = useScope({ devices, shown });
  const [open, setOpen] = useState(false);
  if (!devices.length) return null;
  return (
    <details className="scope-review" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>Review devices · <Summary scope={scope} count={devices.length} /></summary>
      {open && <ScopeList devices={devices} scope={scope} />}
    </details>
  );
}

// Page the review so even selecting an entire fleet adds only a few rows.
const PAGE = 25;
function ScopeList({ devices, scope }: Props & { scope: Scope }) {
  const [query, setQuery] = useState("");
  const [offset, setOffset] = useState(0);
  const rows = useMemo(() => {
    const term = query.trim().toLowerCase();
    const matches = term ? devices.filter((device) => [device.name, scope.companyName(device), device.id].some((text) => text.toLowerCase().includes(term))) : devices;
    if (!scope.hidden.size) return matches;
    return [...matches.filter((d) => scope.hidden.has(d.id)), ...matches.filter((d) => !scope.hidden.has(d.id))];
  }, [devices, query, scope]);
  const start = offset >= rows.length ? 0 : offset;
  return (
    <div className="scope-list">
      <label className="search-field"><Search size={15} aria-hidden="true" />
        <input type="search" aria-label="Search selected devices" placeholder="Device, company or ID…" value={query} onChange={(event) => { setQuery(event.target.value); setOffset(0); }} onKeyDown={(event) => { if (event.key === "Enter") event.preventDefault(); }} />
      </label>
      {!rows.length && <p className="field-help">No selected devices match.</p>}
      <ul key={start}>
        {rows.slice(start, start + PAGE).map((device) => (
          <li key={device.id}>
            <strong>{device.name}</strong>
            <span>{scope.companyName(device)}{device.connected ? "" : " · Offline"}</span>
            {scope.hidden.has(device.id) && <span className="badge badge-warn">Hidden</span>}
            <small>{device.id}</small>
          </li>
        ))}
      </ul>
      {rows.length > PAGE && <div className="scope-pages">
        <button type="button" className="link-button" disabled={!start} onClick={() => setOffset(start - PAGE)}>Previous</button>
        <span role="status">{start + 1}–{Math.min(start + PAGE, rows.length)} of {rows.length}</span>
        <button type="button" className="link-button" disabled={start + PAGE >= rows.length} onClick={() => setOffset(start + PAGE)}>Next</button>
      </div>}
    </div>
  );
}
