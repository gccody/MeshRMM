import { useSyncExternalStore } from "react";
import { hashParameter } from "../features/auth/next-path";

const subscribe = (onChange: () => void) => {
  window.addEventListener("hashchange", onChange);
  return () => window.removeEventListener("hashchange", onChange);
};

// The link's token: undefined while unknown (the prerendered page and the
// first render, which must match it), then the token or null.
export function useHashToken(): string | null | undefined {
  return useHashParameter("token");
}

export function useHashParameter(name: string): string | null | undefined {
  return useSyncExternalStore(subscribe, () => hashParameter(window.location.hash, name), () => undefined);
}
