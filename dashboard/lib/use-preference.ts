import { useCallback, useState } from "react";
import { readPreference, writePreference } from "./preferences";

// A choice this browser remembers. It reads storage as it mounts, so only
// components that first render after hydration (the signed-in workspace and
// what is under it) may use it: the prerendered page knows no preferences.
export function usePreference<T extends string>(name: string, parse: (value: string | null) => T) {
  const [value, setValue] = useState<T>(() => parse(readPreference(name)));
  const set = useCallback((next: T) => {
    setValue(next);
    writePreference(name, next);
  }, [name]);
  return [value, set] as const;
}
