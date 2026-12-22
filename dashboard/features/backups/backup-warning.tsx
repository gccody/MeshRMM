import { CircleAlert } from "lucide-react";
import { useEffect, useState } from "react";
import { Link } from "react-router";
import type { AuthorizedFetch } from "../../lib/http";
import { fetchBackups } from "./backups-api";
import { backupWarning } from "./model";

const CHECK_MS = 10 * 60_000;

// Warns on every page that the server's backups fail or are overdue, those
// who can do something about it.
export function BackupWarning({ authorizedFetch, to }: { authorizedFetch: AuthorizedFetch; to: string }) {
  const [warning, setWarning] = useState<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    const check = () => {
      fetchBackups(authorizedFetch).then(
        (backups) => { if (!cancelled) setWarning(backupWarning(backups.standing)); },
        () => undefined,
      );
    };
    check();
    const timer = window.setInterval(check, CHECK_MS);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [authorizedFetch]);
  if (!warning) return null;
  return (
    <div className="error-banner" role="alert">
      <CircleAlert size={17} aria-hidden="true" /><span>{warning} <Link to={to}>See the backups</Link></span>
    </div>
  );
}
