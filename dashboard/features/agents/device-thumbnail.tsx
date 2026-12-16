import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import { LoaderCircle, X } from "lucide-react";
import { ModalDialog } from "../../lib/modal-dialog";
import type { Thumbnail, ThumbnailStore } from "./thumbnails";
import type { Agent } from "./types";

// A tile waits this long before asking for its image, so tiles that only
// scroll past ask for nothing.
const SETTLE_DELAY_MS = 150;

const formatUpdated = (date: Date | null) =>
  date?.toLocaleString([], { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }) ?? null;

// The device's latest screen image, as far as this page has loaded it.
function useThumbnail(store: ThumbnailStore, id: string): Thumbnail | null {
  const subscribe = useCallback((listener: () => void) => store.subscribe(id, listener), [store, id]);
  return useSyncExternalStore(subscribe, () => store.snapshot(id), () => null);
}

// The device's latest screen image, loaded when its tile is drawn and the
// page is in front, and again when the server says it changed or a load
// failed, which the store sees to. The wall draws only the tiles on screen
// or about to be.
export function useDeviceScreen(store: ThumbnailStore, id: string): Thumbnail | null {
  const thumbnail = useThumbnail(store, id);
  useEffect(() => {
    const check = () => {
      if (document.visibilityState === "visible") void store.refresh(id);
    };
    const timer = window.setTimeout(check, SETTLE_DELAY_MS);
    document.addEventListener("visibilitychange", check);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", check);
    };
  }, [store, id]);
  return thumbnail;
}

// A device's screen image at full size, loaded when asked for: the list
// doesn't load screens, so it may not have it yet, or there may be none.
export function ScreenPreview({ agent, store, returnFocus, onClose }: {
  agent: Agent;
  store: ThumbnailStore;
  returnFocus: React.RefObject<HTMLElement | null>;
  onClose: () => void;
}) {
  const thumbnail = useDeviceScreen(store, agent.id);
  const [checked, setChecked] = useState(false);
  useEffect(() => {
    let current = true;
    void store.refresh(agent.id).finally(() => { if (current) setChecked(true); });
    return () => { current = false; };
  }, [store, agent.id]);
  const updated = thumbnail ? formatUpdated(thumbnail.updatedAt) : null;
  const titleId = `thumbnail-title-${agent.id}`;
  return (
    <ModalDialog className="dialog thumbnail-modal" labelledBy={titleId} returnFocus={returnFocus} onClose={onClose}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={18} /></button>
      <h2 id={titleId}>{agent.name}</h2>
      {thumbnail ? (
        <>
          <p>{agent.connected ? "Refreshes every 5 minutes while shown." : "Offline. This is the last image it sent."}{updated && <> Captured {updated}.</>}</p>
          <img className="thumbnail-preview" src={thumbnail.url} alt={`The main display of ${agent.name}${updated ? ` at ${updated}` : ""}`} />
        </>
      ) : checked ? (
        <p>This device hasn’t sent an image of its screen yet.</p>
      ) : (
        <p className="page-status" role="status"><LoaderCircle size={16} className="spin" aria-hidden="true" /> Loading its screen…</p>
      )}
    </ModalDialog>
  );
}
