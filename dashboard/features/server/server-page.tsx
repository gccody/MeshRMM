import { LoaderCircle } from "lucide-react";
import { Suspense, lazy } from "react";
import "./server.css";

// Few open the page, so it loads when they do; it's a chunk of its own.
const ServerSettings = lazy(() => import("./server-settings"));

// `/server`
export function ServerPage() {
  return (
    <Suspense fallback={<div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading…</strong></div>}>
      <ServerSettings />
    </Suspense>
  );
}
