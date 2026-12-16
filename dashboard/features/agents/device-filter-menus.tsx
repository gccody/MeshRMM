import { type KeyboardEvent, useEffect, useRef, useState } from "react";
import { Building2, Check, ChevronDown, Search, Tags as TagsIcon } from "lucide-react";
import { usePopover } from "../../lib/use-popover";
import { type TagMatch, matchesTagName } from "../tags/model";
import { TagChip } from "../tags/tag-chip";
import { type CompanyFilter, NO_COMPANY } from "./device-filters";
import { companyName, matchesCompanyName } from "./model";
import type { Company, Tag } from "./types";

// Shows every device, one company's, or those in none.
export function CompanyFilterMenu({ companies, company, onChange }: {
  companies: readonly Company[];
  company: CompanyFilter;
  onChange: (company: CompanyFilter) => void;
}) {
  const { open, setOpen, close, container, trigger } = usePopover();
  // A link may name a company this browser doesn't know (yet).
  const label = company === "" ? "All companies"
    : company === NO_COMPANY ? "No company"
    : companyName(companies, company) ?? "Unknown company";
  const choose = (id: CompanyFilter) => {
    close();
    onChange(id);
  };

  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className={`company-filter${company ? " active" : ""}`} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "company-filter-menu" : undefined} aria-label={`Company: ${label}`}>
        <Building2 size={15} aria-hidden="true" /><span>{label}</span><ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && <CompanyFilterList companies={companies} company={company} onChoose={choose} />}
    </div>
  );
}

// The open company menu, with a search box that starts empty each time.
function CompanyFilterList({ companies, company, onChoose }: {
  companies: readonly Company[];
  company: CompanyFilter;
  onChoose: (company: CompanyFilter) => void;
}) {
  const [query, setQuery] = useState("");
  const list = useRef<HTMLDivElement>(null);
  const search = useRef<HTMLInputElement>(null);
  useEffect(() => search.current?.focus(), []);
  const searching = Boolean(query.trim());
  // While searching, only the companies that match.
  const options = searching
    ? companies.filter((candidate) => matchesCompanyName(candidate.name, query)).map((candidate) => ({ id: candidate.id, label: candidate.name }))
    : [
      { id: "", label: "All companies" },
      ...companies.map((candidate) => ({ id: candidate.id, label: candidate.name })),
      { id: NO_COMPANY, label: "No company" },
    ];

  // The arrow keys move between the search box and the options.
  const moveFocus = (event: KeyboardEvent<HTMLElement>) => {
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
    const items = [search.current, ...(list.current?.querySelectorAll<HTMLButtonElement>("button") ?? [])];
    const index = items.indexOf(document.activeElement as HTMLInputElement | HTMLButtonElement);
    const next = items[Math.min(items.length - 1, Math.max(0, index + (event.key === "ArrowDown" ? 1 : -1)))];
    if (!next) return;
    event.preventDefault();
    next.focus();
  };

  return (
    <div id="company-filter-menu" className="popover menu company-filter-menu" role="group" aria-label="Show devices in">
      <label className="menu-search"><Search size={15} aria-hidden="true" />
        <input
          ref={search}
          type="search"
          aria-label="Search companies"
          placeholder="Search companies"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter" && searching && options[0]) onChoose(options[0].id);
            else moveFocus(event);
          }}
        />
      </label>
      <div ref={list} className="menu-options">
        {options.map((option) => (
          <button key={option.id || "all"} type="button" aria-pressed={option.id === company} onClick={() => onChoose(option.id)} onKeyDown={moveFocus}>
            <Check size={16} aria-hidden="true" className={option.id === company ? undefined : "invisible"} /><span>{option.label}</span>
          </button>
        ))}
        {options.length === 0 && <p className="menu-empty" role="status">No matching companies</p>}
      </div>
    </div>
  );
}

// The tags label: "All tags", one tag's name, or the first and how many more.
function tagFilterLabel(tags: readonly Tag[], chosen: readonly string[]) {
  if (!chosen.length) return "All tags";
  const first = tags.find((tag) => tag.id === chosen[0])?.name ?? "Unknown tag";
  return chosen.length === 1 ? first : `${first} +${chosen.length - 1}`;
}

// Shows the devices with any, or all, of chosen tags.
export function TagFilterMenu({ tags, chosen, match, onChange }: {
  tags: readonly Tag[];
  chosen: readonly string[];
  match: TagMatch;
  onChange: (tags: string[], match: TagMatch) => void;
}) {
  const { open, setOpen, container, trigger } = usePopover();
  const label = tagFilterLabel(tags, chosen);
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className={`company-filter${chosen.length ? " active" : ""}`} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "tag-filter-menu" : undefined} aria-label={`Tags: ${label}`}>
        <TagsIcon size={15} aria-hidden="true" /><span>{label}</span><ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && <TagFilterList tags={tags} chosen={chosen} match={match} onChange={onChange} />}
    </div>
  );
}

// The open tags menu: tick several, and whether devices need any or all.
// It stays open while choosing, and its search box starts empty each time.
function TagFilterList({ tags, chosen, match, onChange }: {
  tags: readonly Tag[];
  chosen: readonly string[];
  match: TagMatch;
  onChange: (tags: string[], match: TagMatch) => void;
}) {
  const [query, setQuery] = useState("");
  const search = useRef<HTMLInputElement>(null);
  useEffect(() => search.current?.focus(), []);
  const shown = tags.filter((tag) => matchesTagName(tag.name, query));
  // A link may name tags this browser doesn't know (yet); they stay chosen.
  const unknown = chosen.filter((id) => !tags.some((tag) => tag.id === id));
  const toggle = (id: string) => onChange(chosen.includes(id) ? chosen.filter((candidate) => candidate !== id) : [...chosen, id], match);

  return (
    <div id="tag-filter-menu" className="popover menu company-filter-menu tag-filter-menu" role="group" aria-label="Show devices with tags">
      <label className="menu-search"><Search size={15} aria-hidden="true" />
        <input ref={search} type="search" aria-label="Search tags" placeholder="Search tags" value={query} onChange={(event) => setQuery(event.target.value)} />
      </label>
      {chosen.length > 1 && (
        <div className="segmented tag-match" role="group" aria-label="Devices need">
          <button type="button" aria-pressed={match === "any"} onClick={() => onChange([...chosen], "any")}>Any of these</button>
          <button type="button" aria-pressed={match === "all"} onClick={() => onChange([...chosen], "all")}>All of them</button>
        </div>
      )}
      <div className="menu-options">
        {shown.map((tag) => (
          <button key={tag.id} type="button" aria-pressed={chosen.includes(tag.id)} onClick={() => toggle(tag.id)}>
            <Check size={16} aria-hidden="true" className={chosen.includes(tag.id) ? undefined : "invisible"} /><TagChip tag={tag} />
          </button>
        ))}
        {unknown.length > 0 && !query.trim() && (
          <button type="button" aria-pressed="true" onClick={() => onChange(chosen.filter((id) => !unknown.includes(id)), match)}>
            <Check size={16} aria-hidden="true" /><span>{unknown.length === 1 ? "An unknown tag" : `${unknown.length} unknown tags`}</span>
          </button>
        )}
        {shown.length === 0 && <p className="menu-empty" role="status">{tags.length ? "No matching tags" : "No tags yet"}</p>}
      </div>
      {chosen.length > 0 && <button type="button" className="link-button tag-filter-clear" onClick={() => onChange([], "any")}>Clear tags</button>}
    </div>
  );
}
