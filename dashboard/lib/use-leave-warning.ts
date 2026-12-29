import { useCallback, useEffect } from "react";
import { type BlockerFunction, useBlocker } from "react-router";
import { useConfirmation } from "./confirmation";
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

  const confirmAction = useConfirmation();
  const blocker = useBlocker(useCallback<BlockerFunction>(
    ({ currentLocation, nextLocation }) => active && leavesDevicePage(currentLocation, nextLocation),
    [active],
  ));
  useEffect(() => {
    if (blocker.state !== "blocked") return;
    let current = true;
    void confirmAction("Leave page", question).then((leave) => {
      if (!current) return;
      if (leave) blocker.proceed();
      else blocker.reset();
    });
    return () => { current = false; };
  }, [blocker, question, confirmAction]);
}
