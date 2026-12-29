// Keep only presentation state in this signed-in tab. Never store a device
// selection, API result or pending action in navigation history.
export class ListPlace {
  top = 0;
  readonly sizes = new Map<string, number>();
  readonly fields = new Map<string, string | null>();

  remember(top: number) {
    this.top = top;
  }
}

// New visits start at the top. On Back, restore the old position as lazy
// pages, virtual rows and paged results arrive. Any user gesture takes over.
export function followPosition(place: ListPlace, fresh: boolean) {
  const wanted = place.top;
  let restoring = wanted > 0;
  const stop = () => {
    restoring = false;
    observer.disconnect();
    for (const event of gestures) window.removeEventListener(event, stop, true);
    window.clearTimeout(timer);
  };
  const restore = () => {
    if (!restoring) return;
    window.scrollTo({ top: wanted, behavior: "instant" });
    if (window.scrollY >= wanted - 1) stop();
  };
  const save = () => { if (!restoring) place.remember(window.scrollY); };
  const observer = new ResizeObserver(restore);
  const gestures = ["wheel", "pointerdown", "touchstart", "keydown"];
  let timer: number | undefined;
  if (restoring) {
    for (const event of gestures) window.addEventListener(event, stop, { capture: true, passive: true });
    timer = window.setTimeout(stop, 15_000);
    observer.observe(document.body);
    restore();
  } else if (fresh) {
    window.scrollTo({ top: 0, behavior: "instant" });
  } else save();
  window.addEventListener("scroll", save, { passive: true });
  return () => {
    stop();
    window.removeEventListener("scroll", save);
  };
}
