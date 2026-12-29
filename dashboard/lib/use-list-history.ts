import { createContext, useContext, useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { ListPlace } from "./list-history";

export const ListPosition = createContext<ListPlace | null>(null);

// Search terms and open rows that don't have their own URL parameter.
export function useListField<T extends string | null>(name: string, initial: T) {
  const place = useContext(ListPosition);
  const [value, setValue] = useState<T>(() => (place?.fields.get(name) ?? initial) as T);
  useLayoutEffect(() => {
    place?.fields.set(name, value);
  }, [name, place, value]);
  return [value, setValue] as const;
}

// Re-read as many rows as the technician had loaded. Advance only when a
// page actually added rows, and stop on error, end or a change of filters.
export function useListPages(key: string, count: number, canLoad: boolean, showMore: () => void) {
  const place = useContext(ListPosition);
  const progress = useRef<{ place: ListPlace; key: string; wanted: number; asked: number } | null>(null);
  const more = useEffectEvent(showMore);
  useEffect(() => {
    if (!place || !count) return;
    if (place !== progress.current?.place || key !== progress.current.key) {
      progress.current = { place, key, wanted: place.sizes.get(key) ?? 0, asked: 0 };
    }
    const state = progress.current;
    place.sizes.set(key, count);
    if (count >= state.wanted) state.wanted = 0;
    if (canLoad && count < state.wanted && count > state.asked) {
      state.asked = count;
      more();
    }
  }, [place, key, count, canLoad]);
}
