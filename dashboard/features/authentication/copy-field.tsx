import { CopyButton } from "../../lib/copy-button";

// A value to paste into another system, under its name, with a button that
// copies it.
export function CopyField({ label, value }: { label: string; value: string }) {
  return (
    <div className="copy-field">
      <span>{label}</span>
      <div className="installer-command">
        <code>{value}</code>
        <CopyButton value={value} label={`Copy ${label}`} compact />
      </div>
    </div>
  );
}
