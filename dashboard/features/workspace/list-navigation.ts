import { useLayoutEffect, useState } from "react";
import { useLocation, useNavigationType } from "react-router";
import { ListPlace, followPosition } from "../../lib/list-history";
import type { View } from "./views";

type Origin = { view: View; url: string };
type Entry = Origin & { key: string; parent?: Origin; place: ListPlace };
const lists: readonly View[] = ["devices", "companies", "updates", "applications", "security", "software", "alerts", "jobs", "job", "help-requests"];

// One entry per router history key, so two visits to the same list can
// remember different places. Replacing a tab retains its original parent.
export function useListNavigation(view: View) {
  const { key, pathname, search } = useLocation();
  const action = useNavigationType();
  const [history] = useState(() => new Map<string, Entry>());
  const url = pathname + search;
  const [entry, setEntry] = useState<Entry>(() => ({ key, url, view, place: new ListPlace() }));
  if (key !== entry.key) {
    const parent = action === "REPLACE" && entry.view === view ? entry.parent
      : action === "PUSH" && lists.includes(entry.view) && view !== entry.view ? { view: entry.view, url: entry.url }
      : undefined;
    setEntry(history.get(key) ?? { key, url, view, parent, place: new ListPlace() });
  }

  useLayoutEffect(() => {
    const original = window.history.scrollRestoration;
    window.history.scrollRestoration = "manual";
    return () => { window.history.scrollRestoration = original; };
  }, []);
  useLayoutEffect(() => {
    history.set(entry.key, entry);
    // Discard the oldest visit before a long-running dashboard accumulates
    // more than a few recent positions.
    if (history.size > 40) history.delete(history.keys().next().value!);
    return followPosition(entry.place, action !== "REPLACE");
  }, [action, entry, history]);
  return entry;
}
