import { CircleAlert, X } from "lucide-react";
import { useSearchParams } from "react-router";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { MoveDeviceDialog } from "../companies/company-dialogs";
import { SetFieldDialog } from "../custom-fields/field-filter";
import { fetchDefinitions, matchingDevices } from "../custom-fields/fields-api";
import { type FieldDefinition, type FieldFilter, sameFieldFilter } from "../custom-fields/model";
import { EnrollmentModal } from "../enrollment/enrollment-modal";
import { useInstallerDownload } from "../enrollment/use-installer-download";
import { RemoteNotices, useConnectFlow } from "../session/connect-flow";
import { StartJobModal } from "../automation/start-job-modal";
import { TagDevicesDialog } from "../tags/tag-dialogs";
import type { TagMatch } from "../tags/model";
import { RunScriptModal } from "../toolbox/run-script-modal";
import { WakeDialog } from "../wake/wake-dialog";
import { StartMaintenanceDialog } from "../maintenance/maintenance-dialog";
import { type ActionErrorSource, listActionErrors } from "../workspace/action-errors";
import { useWorkspace } from "../workspace/workspace-context";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { AgentOverview, type FieldControls } from "./agent-overview";
import type { DeviceActions } from "./device-actions";
import { chosenAgents } from "./model";
import type { Agent } from "./types";
import { useCompanies, useDevices, useTags } from "./use-devices";
import {
  type AgentStatusFilter,
  type CompanyFilter,
  DEFAULT_DEVICE_FILTERS,
  DEFAULT_DEVICE_SORT,
  type DeviceFilters,
  type DeviceSort,
  NO_COMPANY,
  clampDeviceQuery,
  filterAgents,
  parseDeviceFilters,
  serializeDeviceFilters,
} from "./device-filters";

// Errors from the actions this page starts. A session-resume error shows in
// the paused card instead.
const DEVICE_ACTIONS: readonly ActionErrorSource[] = ["remote", "close-session", "delete"];

// Safari rate-limits history updates, so typing reaches the URL in batches.
const QUERY_WRITE_DELAY_MS = 250;

export function DevicesPanel() {
  const { authorizedFetch, can, inventory, remote, deleteAgent, deletingId, setDevicesSearch, actionErrors, reportActionError } = useWorkspace();
  const { devices } = inventory;
  // The list, but not the readings: those redraw only their own tiles.
  const agents = useDevices(devices);
  const companies = useCompanies(devices);
  const deviceTags = useTags(devices);
  const installer = useInstallerDownload(authorizedFetch);
  const [isEnrolling, setIsEnrolling] = useState(false);
  // The control that opened the enrollment dialog gets focus back.
  const enrollOpener = useRef<HTMLElement | null>(null);
  const [searchParams, setSearchParams] = useSearchParams();
  // Filters replace the history entry, so Back leaves the page.
  const writeFilters = (next: DeviceFilters) => setSearchParams(new URLSearchParams(serializeDeviceFilters(next)), { replace: true });
  // The same object until the account changes, so the tiles don't redraw.
  const allowed = useMemo<DeviceActions>(() => ({
    connect: can("sessions.connect"),
    connectBackground: can("sessions.connect") && can("sessions.control") && can("sessions.connect_background"),
    closeSession: can("sessions.connect") || can("sessions.close_any"),
    runScripts: can("scripts.run"),
    terminal: can("terminal.connect") || can("terminal.connect_system"),
    files: can("files.browse"),
    wake: can("devices.wake"),
    maintenance: can("devices.maintenance"),
    deliverFiles: can("files.deliver"),
    delete: can("devices.delete"),
    enroll: can("devices.enroll"),
    moveCompany: can("companies.manage"),
    editTags: can("devices.edit"),
  }), [can]);
  // The device a script is about to run on, and the button that asked.
  const [runScriptOn, setRunScriptOn] = useState<Agent | null>(null);
  const runScriptOpener = useRef<HTMLElement | null>(null);
  // The devices chosen for a job, the job being set up, and its opener.
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => new Set());
  const [startingJob, setStartingJob] = useState<"script" | "file" | null>(null);
  const jobOpener = useRef<HTMLElement | null>(null);
  // The offline devices being woken, and the control that asked.
  const [waking, setWaking] = useState<Agent[] | null>(null);
  const wakeOpener = useRef<HTMLElement | null>(null);
  const [maintaining, setMaintaining] = useState<Agent[] | null>(null);
  const maintenanceOpener = useRef<HTMLElement | null>(null);
  // The device being moved to another company, and the menu that asked.
  const [moving, setMoving] = useState<Agent | null>(null);
  const moveOpener = useRef<HTMLElement | null>(null);
  // The devices whose tags are being edited, and the control that asked.
  const [tagging, setTagging] = useState<Agent[] | null>(null);
  const tagOpener = useRef<HTMLElement | null>(null);
  // The devices a custom field is being set on, and the control that asked.
  const [settingField, setSettingField] = useState<Agent[] | null>(null);
  const fieldOpener = useRef<HTMLElement | null>(null);
  const [definitions, setDefinitions] = useState<readonly FieldDefinition[]>([]);
  // The devices the field filter matches, and the filter they are for.
  const [fieldMatches, setFieldMatches] = useState<{ filter: FieldFilter; ids: ReadonlySet<string> } | null>(null);
  const [fieldError, setFieldError] = useState<string | null>(null);
  // Counts the values set here, which the filter's devices may follow.
  const [fieldRound, setFieldRound] = useState(0);

  // The rows' actions keep their identity, so a row redraws only when its
  // own device, reading or state changes.
  const { closeSession } = remote;
  const { connect, dialog: connectDialog } = useConnectFlow();
  const onRemote = useCallback((agent: Agent) => connect(agent, false), [connect]);
  const onRemoteBackground = useCallback((agent: Agent) => connect(agent, true), [connect]);
  const onCloseSession = useCallback((agent: Agent) => void closeSession(agent), [closeSession]);
  const onDelete = useCallback((agent: Agent) => void deleteAgent(agent), [deleteAgent]);
  const onRunScript = useCallback((agent: Agent, opener: HTMLElement) => { runScriptOpener.current = opener; setRunScriptOn(agent); }, []);
  const onWake = useCallback((chosen: Agent[], opener: HTMLElement) => { wakeOpener.current = opener; setWaking(chosen); }, []);
  const onMaintenance = useCallback((chosen: Agent[], opener: HTMLElement) => { maintenanceOpener.current = opener; setMaintaining(chosen); }, []);
  const onMove = useCallback((agent: Agent, opener: HTMLElement) => { moveOpener.current = opener; setMoving(agent); }, []);
  const onEditTags = useCallback((chosen: Agent[], opener: HTMLElement) => { tagOpener.current = opener; setTagging(chosen); }, []);
  const handlers = useMemo(
    () => ({ onRemote, onRemoteBackground, onCloseSession, onDelete, onRunScript, onWake, onMaintenance, onMove, onEditTags }),
    [onRemote, onRemoteBackground, onCloseSession, onDelete, onRunScript, onWake, onMaintenance, onMove, onEditTags],
  );
  const onSelect = useCallback((agent: Agent, chosen: boolean) => setSelected((current) => {
    const next = new Set(current);
    if (chosen) next.add(agent.id);
    else next.delete(agent.id);
    return next;
  }), []);

  const filters = parseDeviceFilters(searchParams);
  const { status, company, tags, tagMatch } = filters;
  const fieldFilter = filters.field ?? null;
  const fieldKey = fieldFilter ? `${fieldFilter.key}
${fieldFilter.op}
${fieldFilter.value}` : "";
  // A stable key for the chosen tags, which the URL parses afresh each render.
  const tagKey = tags.join(",");
  // The search box updates at once; the URL follows after a pause in typing.
  const [queryInput, setQueryInput] = useState(filters.query);
  const [querySource, setQuerySource] = useState(filters.query);

  // Back/forward or a Devices link changes the URL under the search box.
  if (filters.query !== querySource) {
    setQuerySource(filters.query);
    if (filters.query !== queryInput) setQueryInput(filters.query);
  }

  useEffect(() => {
    if (queryInput === filters.query) return;
    const timer = window.setTimeout(() => writeFilters({ ...filters, query: queryInput }), QUERY_WRITE_DELAY_MS);
    return () => window.clearTimeout(timer);
    // writeFilters changes with the URL, which this effect already follows.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [filters.query, queryInput, status, company, tagKey, tagMatch]);

  // The Devices link carries the filters, including any not yet in the URL.
  const search = serializeDeviceFilters({ ...filters, query: queryInput });
  useEffect(() => {
    setDevicesSearch(search);
  }, [search, setDevicesSearch]);

  const changeStatus = (next: AgentStatusFilter) => writeFilters({ ...filters, query: queryInput, status: next });
  const changeCompany = (next: CompanyFilter) => writeFilters({ ...filters, query: queryInput, company: next });
  const changeTags = (next: string[], match: TagMatch) => writeFilters({ ...filters, query: queryInput, tags: next, tagMatch: match });
  const changeSort = (next: DeviceSort) => writeFilters({ ...filters, query: queryInput, sort: next });

  useEffect(() => {
    let cancelled = false;
    fetchDefinitions(authorizedFetch).then((fields) => { if (!cancelled) setDefinitions(fields); }, () => {});
    return () => { cancelled = true; };
  }, [authorizedFetch]);
  // The server finds the devices the field filter matches, their own values
  // or their companies'; asked again when the filter or the fleet changes.
  const fleetSize = agents.length;
  useEffect(() => {
    if (!fieldFilter) return;
    let cancelled = false;
    matchingDevices(authorizedFetch, fieldFilter).then(
      (ids) => {
        if (cancelled) return;
        setFieldMatches({ filter: fieldFilter, ids: new Set(ids) });
        setFieldError(null);
      },
      (failure: unknown) => { if (!cancelled && !(failure instanceof AuthenticationRequired)) setFieldError(errorText(failure, "The devices could not be filtered by the field.")); },
    );
    return () => { cancelled = true; };
    // fieldKey stands for the filter, which the URL parses afresh each render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [authorizedFetch, fieldKey, fleetSize, fieldRound]);
  const matchedIds = fieldMatches && sameFieldFilter(fieldMatches.filter, fieldFilter) ? fieldMatches.ids : null;
  const fieldControls = useMemo<FieldControls>(() => ({
    definitions,
    filter: fieldFilter,
    onFilterChange: (next) => writeFilters({ ...filters, query: queryInput, field: next }),
    onSet: (chosen, opener) => { fieldOpener.current = opener; setSettingField(chosen); },
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }), [definitions, fieldKey, filters.query, queryInput, status, company, tagKey, tagMatch]);
  const filteredAgents = useMemo(
    () => filterAgents(agents, { query: queryInput, status, company, tags: tagKey ? tagKey.split(",") : [], tagMatch, field: fieldFilter }, deviceTags, matchedIds),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [agents, deviceTags, queryInput, status, company, tagKey, tagMatch, fieldKey, matchedIds],
  );
  // New devices join the company the page shows.
  const enrollInto = company && company !== NO_COMPANY && companies.some((candidate) => candidate.id === company) ? company : "";

  return (
    <>
      <RemoteNotices />
      {fieldError && (
        <div className="error-banner" role="alert">
          <CircleAlert size={16} aria-hidden="true" /><span>{fieldError}</span>
          <button onClick={() => setFieldError(null)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      )}
      {listActionErrors(actionErrors, DEVICE_ACTIONS).map(({ source, message }) => (
        <div key={source} className="error-banner" role="alert">
          <CircleAlert size={16} aria-hidden="true" /><span>{message}</span>
          <button onClick={() => reportActionError(source, null)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      ))}
      <AgentOverview
        filteredAgents={filteredAgents}
        inventory={inventory}
        onReconnect={inventory.reconnect}
        onRefresh={() => void inventory.refresh()}
        onAddDevice={(opener) => { enrollOpener.current = opener; installer.reset(enrollInto); setIsEnrolling(true); }}
        companies={companies}
        tags={deviceTags}
        query={queryInput}
        status={status}
        company={company}
        tagFilter={tags}
        tagMatch={tagMatch}
        sort={filters.sort ?? DEFAULT_DEVICE_SORT}
        connectingId={remote.connectingId}
        connectingBackgroundId={remote.connectingBackgroundId}
        deletingId={deletingId}
        closingId={remote.closingId}
        allowed={allowed}
        onQueryChange={(query) => setQueryInput(clampDeviceQuery(query))}
        onStatusChange={changeStatus}
        onCompanyChange={changeCompany}
        onTagsChange={changeTags}
        onSortChange={changeSort}
        onClearFilters={() => { setQueryInput(""); writeFilters({ ...DEFAULT_DEVICE_FILTERS, sort: filters.sort }); }}
        handlers={handlers}
        selection={{
          ids: selected,
          onChange: onSelect,
          onSelectAll: (shown) => setSelected((current) => new Set([...current, ...shown.map((agent) => agent.id)])),
          onClear: () => setSelected(new Set()),
          onStartJob: (kind, opener) => { jobOpener.current = opener; setStartingJob(kind); },
        }}
        fields={fieldControls}
      />
      {settingField && <SetFieldDialog agents={settingField} fields={definitions} returnFocus={fieldOpener} onClose={() => { setSettingField(null); setFieldRound((round) => round + 1); }} />}
      {startingJob && <StartJobModal
        kind={startingJob}
        deviceIds={chosenAgents(selected, devices).map((agent) => agent.id)}
        onClose={() => setStartingJob(null)}
        returnFocus={jobOpener}
      />}
      {isEnrolling && <EnrollmentModal
        platform={installer.platform}
        error={installer.error}
        isDownloading={installer.isDownloading}
        downloaded={installer.downloaded}
        command={installer.command}
        onClose={() => setIsEnrolling(false)}
        onPlatformChange={installer.setPlatform}
        companies={companies}
        companyId={installer.companyId}
        onCompanyChange={installer.setCompanyId}
        onSubmit={(event) => void installer.download(event)}
        returnFocus={enrollOpener}
      />}
      {runScriptOn && <RunScriptModal
        initialAgentId={runScriptOn.id}
        onClose={() => setRunScriptOn(null)}
        returnFocus={runScriptOpener}
      />}
      {waking && <WakeDialog agents={waking} returnFocus={wakeOpener} onClose={() => setWaking(null)} />}
      {maintaining && <StartMaintenanceDialog agents={maintaining} returnFocus={maintenanceOpener} onClose={() => setMaintaining(null)} />}
      {tagging && <TagDevicesDialog agents={tagging} returnFocus={tagOpener} onClose={() => setTagging(null)} />}
      {moving && <MoveDeviceDialog agent={moving} returnFocus={moveOpener} onClose={() => setMoving(null)} />}
      {connectDialog}
    </>
  );
}
