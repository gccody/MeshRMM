import { useCallback, useEffect } from "react";
import { type BlockerFunction, useBlocker } from "react-router";
import { leavesDevicePage } from "./leaving";

// Asks before a device's page is left while `active`, as leaving ends what it
// is doing. The browser asks when the tab closes or reloads; it says nothing
// for a link within the site or its Back button, so the page asks `question`.
export function useLeaveWarning(active: boolean, question: string) {
  useEffect(() => {
    if (!active) return;
    const warn = (event: BeforeUnloadEvent) => event.preventDefault();
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [active]);

  const blocker = useBlocker(useCallback<BlockerFunction>(
    ({ currentLocation, nextLocation }) => active && leavesDevicePage(currentLocation, nextLocation),
    [active],
  ));
  useEffect(() => {
    if (blocker.state !== "blocked") return;
    // The browser's Back button is undone first, which takes it a moment.
    if (window.confirm(question)) setTimeout(blocker.proceed, 0);
    else blocker.reset();
  }, [blocker, question]);
}
