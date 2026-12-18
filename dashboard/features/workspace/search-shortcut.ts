type ShortcutEvent = Pick<KeyboardEvent, "key" | "metaKey" | "ctrlKey" | "defaultPrevented"> & {
  target: EventTarget | null;
};

// Whether the user is typing in a field, where "/" is just a character.
const isTyping = (target: EventTarget | null) => {
  const element = target as { isContentEditable?: boolean; tagName?: string } | null;
  return Boolean(element && (element.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(element.tagName ?? "")));
};

/**
 * Whether a key moves focus to the device search: Ctrl+K, ⌘K, or "/" unless
 * the user is typing elsewhere. A key something on the page already took,
 * such as a remote screen sending it to its device, isn't the shortcut.
 */
export function isSearchShortcut(event: ShortcutEvent): boolean {
  if (event.defaultPrevented) return false;
  if (event.key === "k" && (event.metaKey || event.ctrlKey)) return true;
  return event.key === "/" && !isTyping(event.target);
}
