import { Search } from "lucide-react";
import { type KeyboardEvent, useEffect, useId, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router";
import { DEFAULT_DEVICE_FILTERS, searchText, serializeDeviceFilters } from "../agents/device-filters";
import type { DeviceStore } from "../agents/device-store";
import { useCompanies, useDevices, useTags } from "../agents/use-devices";
import type { Agent } from "../agents/types";

// The most devices the menu lists; the rest are a click away on Devices.
const MAX_RESULTS = 8;

const devicePath = (agent: Agent) => `/device?id=${encodeURIComponent(agent.id)}`;

// Focus moves here on Ctrl+K, ⌘K or "/", unless the user is typing elsewhere.
const isTyping = (target: EventTarget | null) =>
  target instanceof HTMLElement && (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName));

// Jumps to a device from any page: its name, IP address, serial number or
// anything else the Devices search matches, best matches (names that start
// with the query) first.
export function DeviceSearch({ store }: { store: DeviceStore }) {
  const navigate = useNavigate();
  const agents = useDevices(store);
  const companies = useCompanies(store);
  const tags = useTags(store);
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  const container = useRef<HTMLDivElement>(null);
  const listId = useId();
  const companyNames = useMemo(() => new Map(companies.map((company) => [company.id, company.name])), [companies]);

  const search = query.trim().toLowerCase();
  const { results, total } = useMemo(() => {
    if (!search) return { results: [], total: 0 };
    const matches = agents.filter((agent) => searchText(agent, tags).includes(search));
    const starts = matches.filter((agent) => agent.name.toLowerCase().startsWith(search));
    const rest = matches.filter((agent) => !agent.name.toLowerCase().startsWith(search));
    return { results: [...starts, ...rest].slice(0, MAX_RESULTS), total: matches.length };
  }, [agents, tags, search]);
  const showing = open && Boolean(search);
  // The last entry shows every match on the Devices page.
  const entries = results.length + 1;
  const current = Math.min(active, entries - 1);

  useEffect(() => {
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      const shortcut = (event.key === "k" && (event.metaKey || event.ctrlKey)) || (event.key === "/" && !isTyping(event.target));
      if (!shortcut) return;
      event.preventDefault();
      input.current?.focus();
      input.current?.select();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent) => {
      if (!container.current?.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [open]);

  const finish = (path: string) => {
    setOpen(false);
    setQuery("");
    input.current?.blur();
    navigate(path);
  };
  const showAll = () => finish(`/${serializeDeviceFilters({ ...DEFAULT_DEVICE_FILTERS, query: query.trim() })}`);
  const choose = (index: number) => {
    const agent = results[index];
    if (agent) finish(devicePath(agent));
    else showAll();
  };

  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      if (query) setQuery("");
      else input.current?.blur();
      setOpen(false);
    } else if (!search) {
      return;
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      setOpen(true);
      setActive((current + (event.key === "ArrowDown" ? 1 : entries - 1)) % entries);
    } else if (event.key === "Enter") {
      event.preventDefault();
      choose(current);
    }
  };

  return (
    <div className="quick-search" ref={container}>
      <label className="search-field quick-search-field">
        <Search size={15} aria-hidden="true" />
        <input
          ref={input}
          type="search"
          role="combobox"
          aria-label="Find a device"
          aria-expanded={showing}
          aria-controls={showing ? listId : undefined}
          aria-activedescendant={showing ? `${listId}-${current}` : undefined}
          aria-autocomplete="list"
          placeholder="Find a device…"
          value={query}
          onChange={(event) => { setQuery(event.target.value.slice(0, 200)); setActive(0); setOpen(true); }}
          onFocus={() => setOpen(true)}
          onKeyDown={onKeyDown}
          autoComplete="off"
          spellCheck={false}
        />
        <kbd aria-hidden="true">Ctrl K</kbd>
      </label>
      {showing && (
        <ul id={listId} className="popover quick-search-results" role="listbox" aria-label="Devices">
          {results.map((agent, index) => (
            // The combobox input handles the keys (aria-activedescendant); a click is the pointer's way in.
            // eslint-disable-next-line jsx-a11y/click-events-have-key-events
            <li
              key={agent.id}
              id={`${listId}-${index}`}
              role="option"
              aria-selected={index === current}
              onPointerDown={(event) => event.preventDefault()}
              onClick={() => choose(index)}
              onPointerMove={() => setActive(index)}
            >
              <i className={`led ${agent.connected ? "online" : "offline"}`} aria-hidden="true" />
              <span className="quick-search-name">{agent.name}</span>
              <span className="quick-search-meta">{[agent.company_id ? companyNames.get(agent.company_id) : null, agent.system?.os].filter(Boolean).join(" · ")}</span>
            </li>
          ))}
          {results.length === 0 && <li className="quick-search-empty" role="presentation">No device matches</li>}
          {/* eslint-disable-next-line jsx-a11y/click-events-have-key-events */}
          <li
            id={`${listId}-${results.length}`}
            role="option"
            aria-selected={current === results.length}
            className="quick-search-all"
            onPointerDown={(event) => event.preventDefault()}
            onClick={showAll}
            onPointerMove={() => setActive(results.length)}
          >
            <Search size={14} aria-hidden="true" />
            <span>{total > results.length ? `Show all ${total} matches` : "Search Devices"} for “{query.trim()}”</span>
          </li>
        </ul>
      )}
    </div>
  );
}
