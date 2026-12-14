import { CircleAlert, LoaderCircle, RefreshCw, Search, ShieldCheck } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { formatRelative } from "../../lib/format";
import { ShowMore } from "../../lib/show-more";
import { usePagedList } from "../../lib/use-paged-list";
import { SEARCH_DELAY_MS } from "../../lib/use-settled";
import { NO_COMPANY } from "../agents/device-filters";
import { useCompanies, useTags } from "../agents/use-devices";
import { HeaderActions } from "../workspace/header-actions";
import { useWorkspace } from "../workspace/workspace-context";
import {
  ENCRYPTION_LABELS,
  MAX_DEFINITIONS_DAYS,
  MAX_SECURITY_QUERY_LENGTH,
  SECURITY_PAGE_SIZE,
  type SecurityCounts,
  type SecurityFilters,
  type SecurityRow,
  definitionsAgeDays,
  parseSecurityFilters,
  securityKey,
  securityParams,
  securityRowId,
} from "./model";
import { fetchSecurityPage } from "./security-api";

const MESSAGES = { first: "The devices could not be loaded.", more: "More devices could not be loaded." };

const deviceCount = (count: number) => `${count} ${count === 1 ? "device" : "devices"}`;

// The tiles over the list: how many devices are in each state that needs
// attention, each one a filter.
const TILES: { label: string; count: (counts: SecurityCounts) => number; filter: Partial<SecurityFilters>; empty: string }[] = [
  { label: "Antivirus off", count: (counts) => counts.antivirus_unprotected, filter: { antivirus: "unprotected" }, empty: "Every device is protected" },
  { label: "Firewall off", count: (counts) => counts.firewall_off, filter: { firewall: "off" }, empty: "Every firewall is on" },
  { label: "Not encrypted", count: (counts) => counts.unencrypted, filter: { encryption: "unencrypted" }, empty: "Every disk is encrypted" },
];

const NO_STATE_FILTERS: Partial<SecurityFilters> = { antivirus: "", firewall: "", encryption: "", definitionsOlderThanDays: "" };

// `/security`: the devices by their antivirus, firewall and disk encryption,
// with how many are in each state. The server filters, orders and counts
// them and sends them a page at a time.
export function SecurityPage() {
  const { authorizedFetch, inventory } = useWorkspace();
  const companies = useCompanies(inventory.devices);
  const tags = useTags(inventory.devices);
  const [searchParams, setSearchParams] = useSearchParams();
  const filters = parseSecurityFilters(searchParams);
  const [queryInput, setQueryInput] = useState(filters.query);
  const [querySource, setQuerySource] = useState(filters.query);
  const [daysInput, setDaysInput] = useState(filters.definitionsOlderThanDays);
  // The counts, for the scope (search, company and tag) they were counted in.
  const [counts, setCounts] = useState<{ scope: string; counts: SecurityCounts } | null>(null);
  const choose = (change: Partial<SecurityFilters>) =>
    setSearchParams(securityParams({ ...filters, ...change }), { replace: true });

  // Back and forward change the address under the search box.
  if (filters.query !== querySource) {
    setQuerySource(filters.query);
    if (filters.query !== queryInput) setQueryInput(filters.query);
  }

  // Typing reaches the address, and so the server, after a pause.
  useEffect(() => {
    if (queryInput === filters.query) return;
    const timer = window.setTimeout(() => choose({ query: queryInput }), SEARCH_DELAY_MS);
    return () => window.clearTimeout(timer);
    // choose changes with the address, which this effect already follows.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [queryInput, filters.query]);

  const key = securityKey(filters);
  const scope = securityKey({ ...filters, ...NO_STATE_FILTERS });
  const fetchPage = useCallback(async (offset: number) => {
    const page = await fetchSecurityPage(authorizedFetch, parseSecurityFilters(new URLSearchParams(key)), offset);
    setCounts({ scope, counts: page.counts });
    return { items: page.devices, matching: page.matching };
  }, [authorizedFetch, key, scope]);
  const { list, error, reload, showMore, loadingMore, remaining, current } = usePagedList(key, fetchPage, securityRowId, MESSAGES);
  const shownCounts = counts?.scope === scope ? counts.counts : null;
  const filtered = Boolean(filters.query.trim() || filters.antivirus || filters.firewall || filters.encryption || filters.definitionsOlderThanDays);

  const applyDays = () => {
    const days = Number(daysInput);
    const valid = daysInput.trim() === "" || (Number.isInteger(days) && days >= 1 && days <= MAX_DEFINITIONS_DAYS);
    if (valid) choose({ definitionsOlderThanDays: daysInput.trim() });
    else setDaysInput(filters.definitionsOlderThanDays);
  };

  return (
    <>
      <HeaderActions>
        <button type="button" className="icon-button" onClick={reload} aria-label="Refresh" title="Refresh"><RefreshCw size={16} /></button>
      </HeaderActions>
      {shownCounts && (
        <div className="update-tiles" role="group" aria-label="Show devices">
          {TILES.map((tile) => {
            const count = tile.count(shownCounts);
            const [name, value] = Object.entries(tile.filter)[0] as [keyof SecurityFilters, string];
            const pressed = filters[name] === value;
            return (
              <button key={tile.label} type="button" aria-pressed={pressed} className={`update-tile${count > 0 ? " attention" : ""}`} onClick={() => choose({ ...NO_STATE_FILTERS, ...(pressed ? {} : tile.filter) })}>
                <span>{tile.label}</span>
                <strong>{count}</strong>
                <small>{count === 0 ? tile.empty : `of ${deviceCount(shownCounts.reported)} reporting`}</small>
              </button>
            );
          })}
        </div>
      )}
      <section className="agent-panel">
        <div className="table-toolbar">
          <label className="search-field software-search">
            <Search size={16} aria-hidden="true" />
            <input type="search" aria-label="Search devices" value={queryInput} maxLength={MAX_SECURITY_QUERY_LENGTH} onChange={(event) => setQueryInput(event.target.value)} placeholder="Search devices" />
          </label>
          <div className="toolbar-filters">
            <select aria-label="Company" value={filters.company} onChange={(event) => choose({ company: event.target.value })}>
              <option value="">Every company</option>
              <option value={NO_COMPANY}>No company</option>
              {companies.map((company) => <option key={company.id} value={company.id}>{company.name}</option>)}
            </select>
            {(tags.length > 0 || filters.tag) && (
              <select aria-label="Tag" value={filters.tag} onChange={(event) => choose({ tag: event.target.value })}>
                <option value="">Every tag</option>
                {filters.tag && !tags.some((tag) => tag.id === filters.tag) && <option value={filters.tag}>Unknown tag</option>}
                {tags.map((tag) => <option key={tag.id} value={tag.id}>{tag.name}</option>)}
              </select>
            )}
            <select aria-label="Antivirus" value={filters.antivirus} onChange={(event) => choose({ antivirus: event.target.value as SecurityFilters["antivirus"] })}>
              <option value="">Any antivirus</option>
              <option value="protected">Protected</option>
              <option value="unprotected">Antivirus off</option>
              <option value="unknown">Antivirus unknown</option>
            </select>
            <select aria-label="Firewall" value={filters.firewall} onChange={(event) => choose({ firewall: event.target.value as SecurityFilters["firewall"] })}>
              <option value="">Any firewall</option>
              <option value="on">Firewall on</option>
              <option value="off">Firewall off</option>
              <option value="unknown">Firewall unknown</option>
            </select>
            <select aria-label="Encryption" value={filters.encryption} onChange={(event) => choose({ encryption: event.target.value as SecurityFilters["encryption"] })}>
              <option value="">Any encryption</option>
              <option value="encrypted">Encrypted</option>
              <option value="unencrypted">Not encrypted</option>
              <option value="unknown">Encryption unknown</option>
            </select>
            <label className="input-with-unit" title="Devices whose antivirus definitions are older than this">
              <input
                type="number"
                inputMode="numeric"
                min={1}
                max={MAX_DEFINITIONS_DAYS}
                step={1}
                aria-label="Definitions older than, in days"
                placeholder="Definitions age"
                value={daysInput}
                onChange={(event) => setDaysInput(event.target.value)}
                onBlur={applyDays}
                onKeyDown={(event) => { if (event.key === "Enter") applyDays(); }}
              />
              <span aria-hidden="true">days</span>
            </label>
          </div>
        </div>
        {!list ? (
          error
            ? <div className="empty-state"><CircleAlert size={22} aria-hidden="true" /><strong>{error}</strong><button type="button" className="secondary-button" onClick={reload}><RefreshCw size={16} /> Try again</button></div>
            : <div className="empty-state"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading devices…</strong></div>
        ) : list.items.length === 0 && remaining === 0 ? (
          <div className="empty-state">
            <ShieldCheck size={22} aria-hidden="true" />
            <strong>{filtered ? "No matching devices" : "No devices yet"}</strong>
            <span>{filtered ? "No device matches every filter." : "Devices report their security within a few minutes of connecting."}</span>
          </div>
        ) : (
          <>
            {error && <p className="table-message form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>}
            <div className="table-scroll">
              <table className="data-table fleet-security" aria-busy={!current}>
                <thead><tr><th scope="col">Device</th><th scope="col">Antivirus</th><th scope="col">Firewall</th><th scope="col">Encryption</th><th scope="col">Secure Boot</th><th scope="col">Last change</th></tr></thead>
                <tbody>{list.items.map((row) => <SecurityRowView key={row.device_id} row={row} />)}</tbody>
              </table>
            </div>
            <div className="panel-footer fleet-footer">
              <span className="field-help">
                {deviceCount(list.matching)}
                {remaining > 0 && ` · ${list.items.length} loaded`}
              </span>
              <ShowMore remaining={remaining} pageSize={SECURITY_PAGE_SIZE} loading={loadingMore} disabled={!current} onShowMore={() => void showMore()} />
            </div>
          </>
        )}
      </section>
    </>
  );
}

const Unknown = () => <span className="badge badge-muted">Unknown</span>;

function SecurityRowView({ row }: { row: SecurityRow }) {
  const age = row.definitions_updated_at === null ? null : definitionsAgeDays(row.definitions_updated_at);
  return (
    <tr>
      <td><strong><Link to={`/device?${new URLSearchParams({ id: row.device_id, tab: "security" })}`}>{row.device_name}</Link></strong></td>
      <td>
        {row.antivirus === null ? <Unknown /> : row.antivirus === "protected"
          ? <span className="badge badge-good">Protected</span>
          : <span className="badge badge-warn">Off</span>}
        {row.antivirus_products.length > 0 && <span>{row.antivirus_products.map((product) => product.name).join(", ")}</span>}
        {age !== null && age >= 1 && <span>Definitions {age === 1 ? "1 day" : `${age} days`} old</span>}
      </td>
      <td>
        {row.firewall === null ? <Unknown /> : row.firewall === "on"
          ? <span className="badge badge-good">On</span>
          : <span className="badge badge-warn">Off</span>}
        {row.firewall_off.length > 0 && row.firewall === "off" && <span>Off for {row.firewall_off.join(", ")}</span>}
      </td>
      <td>
        {row.encryption === null ? <Unknown /> : row.encryption === "encrypted"
          ? <span className="badge badge-good">Encrypted</span>
          : <span className="badge badge-warn">Not encrypted</span>}
        {row.unencrypted_volumes.length > 0 && (
          <span>{row.unencrypted_volumes.map((volume) => `${volume.volume} ${ENCRYPTION_LABELS[volume.status].toLowerCase()}`).join(", ")}</span>
        )}
      </td>
      <td>{row.secure_boot === null ? "—" : row.secure_boot ? "On" : "Off"}</td>
      <td>{row.received_at === null ? "Never" : formatRelative(row.received_at)}</td>
    </tr>
  );
}
