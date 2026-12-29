import { Check, Copy } from "lucide-react";
import { useEffect, useState } from "react";

type Props = { value: string; label: string; iconOnly?: boolean; compact?: boolean };

// A newly generated command, code or link needs its own feedback, even if a
// write of the previous value is still waiting on clipboard permission.
export function CopyButton(props: Props) {
  return <CopyValue key={props.value} {...props} />;
}

function CopyValue({ value, label, iconOnly, compact }: Props) {
  const [state, setState] = useState<"idle" | "writing" | "copied" | "failed">("idle");
  useEffect(() => {
    if (state !== "copied") return;
    const timer = window.setTimeout(() => setState("idle"), 2500);
    return () => window.clearTimeout(timer);
  }, [state]);
  const copy = async () => {
    setState("writing");
    try {
      await navigator.clipboard.writeText(value);
      setState("copied");
    } catch {
      setState("failed");
    }
  };
  const copied = state === "copied";
  const title = copied ? "Copied" : label;
  return (
    <>
      <button type="button" className={iconOnly ? "icon-button" : "secondary-button"} onClick={() => { if (state !== "writing") void copy(); }}
        disabled={!value} aria-disabled={state === "writing"} aria-label={title} title={title} aria-live="polite">
        {copied ? <Check size={15} /> : <Copy size={15} />}{!iconOnly && (compact && !copied ? "Copy" : title)}
      </button>
      {state === "failed" && <span role="alert" className="form-error copy-error">Clipboard unavailable. Select the text and copy it manually.</span>}
    </>
  );
}
