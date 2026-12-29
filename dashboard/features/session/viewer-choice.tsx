import { createContext, type ReactNode, useContext, useMemo } from "react";
import { usePreference } from "../../lib/use-preference";
import { preferredViewer, unsupportedReason, type Viewer } from "../remote/links";

type Choice = { viewer: Viewer; choose: (next: Viewer) => void; unsupported: string | null };
const ViewerChoice = createContext<Choice | null>(null);

// The workspace mounts after sign-in and remounts when the account changes.
// The table, device page, help requests and Quick Support share one choice.
export function ViewerChoiceProvider({ userId, onBrowserLaunch, children }: { userId: string; onBrowserLaunch: () => void; children: ReactNode }) {
  const unsupported = unsupportedReason(window);
  const [viewer, setViewer] = usePreference(`viewer.${userId}`, (value) => preferredViewer(value, unsupported));
  const choice = useMemo(() => ({
    viewer,
    unsupported,
    choose(next: Viewer) {
      if (next === "browser") onBrowserLaunch();
      setViewer(next);
    },
  }), [viewer, setViewer, unsupported, onBrowserLaunch]);
  return <ViewerChoice.Provider value={choice}>{children}</ViewerChoice.Provider>;
}

export function useViewerChoice() {
  const choice = useContext(ViewerChoice);
  if (!choice) throw new Error("The viewer choice is unavailable.");
  return choice;
}
