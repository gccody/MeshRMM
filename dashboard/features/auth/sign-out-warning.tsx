import { CircleAlert, LoaderCircle, LogOut } from "lucide-react";
import { useState } from "react";
import { useSession } from "./session";

// Shown over the signed-out pages when the server never heard of the
// sign-out, as the next person at this computer could still get in.
export function SignOutWarning() {
  const { state, signOutFailed, retrySignOut } = useSession();
  const [busy, setBusy] = useState(false);
  if (!signOutFailed || state.status !== "signed-out") return null;
  const retry = async () => {
    setBusy(true);
    await retrySignOut();
    setBusy(false);
  };
  return (
    <div className="sign-out-warning" role="alert">
      <CircleAlert size={17} aria-hidden="true" />
      <span>The server didn’t confirm the sign-out, so reloading this page may sign you back in. Try again before you leave this computer.</span>
      <button type="button" className="secondary-button" disabled={busy} onClick={() => void retry()}>
        {busy ? <LoaderCircle size={15} className="spin" /> : <LogOut size={15} />} Sign out again
      </button>
    </div>
  );
}
