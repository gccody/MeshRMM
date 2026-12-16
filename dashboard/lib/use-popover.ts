import { useEffect, useLayoutEffect, useRef, useState } from "react";

// A menu or panel that opens from a trigger button and closes on a click
// outside it or on Escape, which gives focus back to the trigger. One that
// would run off the bottom of the window opens upward instead, if there's
// room there. One inside a panel, table or dialog that would cut it off is
// pinned to the window instead, and follows its trigger as the page scrolls.
export function usePopover<Trigger extends HTMLElement = HTMLButtonElement>() {
  const [open, setOpen] = useState(false);
  const container = useRef<HTMLDivElement>(null);
  const trigger = useRef<Trigger>(null);

  useEffect(() => {
    if (!open) return;
    const closeOnOutsideClick = (event: PointerEvent) => {
      if (!container.current?.contains(event.target as Node)) setOpen(false);
    };
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      setOpen(false);
      trigger.current?.focus();
    };
    document.addEventListener("pointerdown", closeOnOutsideClick);
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("pointerdown", closeOnOutsideClick);
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [open]);

  useLayoutEffect(() => {
    if (!open) return;
    const popover = container.current?.querySelector<HTMLElement>(":scope > .popover");
    const anchor = container.current?.getBoundingClientRect();
    if (!popover || !anchor) return;
    const height = popover.offsetHeight;
    const below = window.innerHeight - anchor.bottom;
    if (below < height + 12 && anchor.top > below) popover.dataset.side = "top";
    const follow = container.current && pinToWindow(popover, container.current);
    if (!follow) return;
    const onScroll = (event: Event) => {
      if (!(event.target instanceof Node && popover.contains(event.target))) follow();
    };
    const closeOnResize = () => setOpen(false);
    window.addEventListener("scroll", onScroll, { capture: true, passive: true });
    window.addEventListener("resize", closeOnResize);
    return () => {
      window.removeEventListener("scroll", onScroll, { capture: true });
      window.removeEventListener("resize", closeOnResize);
    };
  }, [open]);

  // Closes the popover and returns focus to its trigger, for a chosen item.
  const close = () => {
    setOpen(false);
    trigger.current?.focus();
  };

  return { open, setOpen, close, container, trigger };
}

// Fixes a popover where the stylesheet placed it, so no ancestor that hides
// its overflow can cut it off. It's left alone if nothing would, if the
// stylesheet already fixes it (small screens' bottom sheets), or if an
// ancestor would make a fixed position relative to itself rather than the
// window. The position is set through the CSSOM: the site's content security
// policy keeps style attributes out of the markup. Returns how to move it
// with its anchor, or null if it wasn't pinned.
function pinToWindow(popover: HTMLElement, anchor: HTMLElement): (() => void) | null {
  const style = getComputedStyle(popover);
  if (style.position !== "absolute") return null;
  let clipped = false;
  for (let node = popover.parentElement; node && node !== document.body; node = node.parentElement) {
    const ancestor = getComputedStyle(node);
    if (ancestor.transform !== "none" || ancestor.filter !== "none" || ancestor.backdropFilter !== "none" || /paint|layout|strict|content/.test(ancestor.contain) || /transform|filter/.test(ancestor.willChange)) return null;
    if (ancestor.overflowX !== "visible" || ancestor.overflowY !== "visible") clipped = true;
  }
  const parent = popover.offsetParent;
  if (!clipped || !(parent instanceof HTMLElement)) return null;
  // Measured from offsets, not the popover's own box, which its opening
  // animation is still moving.
  const frame = parent.getBoundingClientRect();
  const left = frame.left + parent.clientLeft + popover.offsetLeft;
  const top = frame.top + parent.clientTop + popover.offsetTop;
  const width = popover.offsetWidth;
  const height = popover.offsetHeight;
  const start = anchor.getBoundingClientRect();
  // Anchored on the side the stylesheet anchors it, so it grows away from
  // its trigger if its content does.
  const fromRight = style.right !== "auto" && style.left === "auto";
  const fromBottom = popover.dataset.side === "top";
  const place = () => {
    const now = anchor.getBoundingClientRect();
    const x = left + now.left - start.left;
    const y = top + now.top - start.top;
    const viewport = document.documentElement;
    popover.style.setProperty("left", fromRight ? "auto" : `${x}px`);
    popover.style.setProperty("right", fromRight ? `${viewport.clientWidth - x - width}px` : "auto");
    popover.style.setProperty("top", fromBottom ? "auto" : `${y}px`);
    popover.style.setProperty("bottom", fromBottom ? `${viewport.clientHeight - y - height}px` : "auto");
  };
  popover.style.setProperty("position", "fixed");
  popover.style.setProperty("width", `${width}px`);
  place();
  return place;
}
