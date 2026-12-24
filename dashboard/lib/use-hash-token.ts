import { useSyncExternalStore } from "react";
import { useLocation } from "react-router";
import { hashParameter } from "../features/auth/next-path";

const never = () => () => {};

// The link's token: undefined while unknown (the prerendered page and the
// first render, which must match it), then the token or null.
export function useHashToken(): string | null | undefined {
  return useHashParameter("token");
}

// Read from the router, which follows its own links as well as the browser's
// fragment changes; a link within the site fires no hashchange.
export function useHashParameter(name: string): string | null | undefined {
  const { hash } = useLocation();
  const hydrated = useSyncExternalStore(never, () => true, () => false);
  return hydrated ? hashParameter(hash, name) : undefined;
}
