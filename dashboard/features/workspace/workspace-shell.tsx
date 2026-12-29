import { useConfirmation } from "../../lib/confirmation";
import { ChevronDown, ChevronRight, CircleAlert, LoaderCircle, LogIn, LogOut, Menu, Monitor, MonitorDown, Moon, PanelLeftClose, PanelLeftOpen, RefreshCw, Sun, UserRound, X } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useMemo, useReducer, useState } from "react";
import { Link, Navigate, Outlet, useLocation, useNavigate } from "react-router";
import { AuthenticationRequired, apiFetch, errorMessage } from "../../lib/http";
import { THEME_PREFERENCES, type ThemePreference, applyTheme, parseNames, parseTheme } from "../../lib/preferences";
import { usePopover } from "../../lib/use-popover";
import { usePreference } from "../../lib/use-preference";
import type { DeviceStore } from "../agents/device-store";
import { useAgentInventory } from "../agents/use-agent-inventory";
import { useDeviceCounts } from "../agents/use-devices";
import { topSeverity } from "../alerts/model";
import { type AlertFeed, useAlertCounts, useAlertFeed } from "../alerts/use-alert-feed";
import { useJobFeed } from "../automation/use-job-feed";
import { useUpdateFeed } from "../updates/use-update-feed";
import { waiting } from "../help-requests/model";
import { type HelpFeed, useHelpFeed, useHelpQueue } from "../help-requests/use-help-feed";
import type { InventoryConnection } from "../agents/inventory-stream";
import type { Agent } from "../agents/types";
import { loginPath } from "../auth/next-path";
import { type LockReason, useDocumentTitle, useSession } from "../auth/session";
import { SignOutWarning } from "../auth/sign-out-warning";
import type { Account, Permission } from "../auth/types";
import { BackupWarning } from "../backups/backup-warning";
import { formatIdleTimeout } from "../session/idle-session";
import { useIdleSession } from "../session/use-idle-session";
import { useRemoteHandoff } from "../session/use-remote-handoff";
import { useViewerPlatform } from "../session/use-viewer-platform";
import { ViewerChoiceProvider } from "../session/viewer-choice";
import { ViewerDownloadLinks } from "../session/viewer-download-links";
import type { GeneralSettings } from "../settings/general-settings";
import { useSettingsDraft } from "../settings/use-settings-draft";
import { type ActionErrorSource, actionErrorsReducer } from "./action-errors";
import { DeviceSearch } from "./device-search";
import { VIEW_ICONS } from "./nav-icons";
import { NAV_SECTIONS, type NavSection, VIEWS, VIEW_PATHS, type View, canView, groupViews, homeView, navViewFor, tabLabel, viewForPath } from "./views";
import { ListPosition } from "../../lib/use-list-history";
import { useListNavigation } from "./list-navigation";
import { type Workspace, WorkspaceContext } from "./workspace-context";

// The topbar status while the inventory on screen is out of date.
const CONNECTION_STATUS: Record<InventoryConnection, string> = {
  connecting: "Reconnecting",
  live: "Live",
  reconnecting: "Reconnecting",
  offline: "Offline",
};

const THEME_LABELS: Record<ThemePreference, { label: string; icon: typeof Sun }> = {
  system: { label: "System", icon: Monitor },
  light: { label: "Light", icon: Sun },
  dark: { label: "Dark", icon: Moon },
};

const parseSidebar = (value: string | null) => (value === "collapsed" ? "collapsed" : "expanded");

// The frame around every workspace page. The layout route renders it, so it
// stays mounted while the user moves between pages: the live inventory, the
// idle timer and unsaved settings are not reloaded or reset. Until the
// browser knows who is signed in (and in the prerendered page), it shows the
// page's heading over a loading state.
export function WorkspaceShell() {
  const { instance, state } = useSession();
  const location = useLocation();
  const view = viewForPath(location.pathname) ?? "devices";
  // A page such as a device's names itself.
  const [pageTitle, setPageTitle] = useState<string | null>(null);
  const title = pageTitle ?? VIEWS[view].title;
  useDocumentTitle(title);

  if (instance?.setup_required) return <Navigate to="/setup" replace />;
  if (state.status === "signed-out" && state.reason === null) {
    return <Navigate to={loginPath(`${location.pathname}${location.search}`)} replace />;
  }
  if (state.status === "signed-in") return (
    <SignedInWorkspace key={state.account.user.id} account={state.account} view={view} title={title} setPageTitle={setPageTitle} />
  );

  const status = state.status === "loading" ? "Checking session" : state.status === "unavailable" ? "Unavailable" : "Session paused";
  return (
    <Frame instanceName={instance?.name} status={status}>
      {state.status === "signed-out" && state.reason !== null
        ? <><SignOutWarning /><PausedCard reason={state.reason} idleTimeoutMinutes={state.idleTimeoutMinutes ?? null} /></>
        : (
          <>
            <PageHeading title={title} />
            {state.status === "unavailable" ? <UnavailablePanel message={state.message} retrying={state.retrying} /> : <LoadingPanel />}
          </>
        )}
    </Frame>
  );
}

function SignedInWorkspace({ account, view, title, setPageTitle }: {
  account: Account;
  view: View;
  title: string;
  setPageTitle: (title: string | null) => void;
}) {
  const confirmAction = useConfirmation();
  const { instance, refresh, signOut, lock } = useSession();
  const location = useLocation();
  const entry = useListNavigation(view);
  const [devicesSearch, setDevicesSearch] = useState("");
  const [isNavOpen, setIsNavOpen] = useState(false);
  const [sidebar, setSidebar] = usePreference("sidebar", parseSidebar);
  const [headerSlot, setHeaderSlot] = useState<HTMLElement | null>(null);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const [actionErrors, dispatchActionError] = useReducer(actionErrorsReducer, {});
  const [settings, setSettings] = useState<GeneralSettings | null>(null);
  const enrolling = account.two_factor.enrollment_required;
  const can = useCallback((permission: Permission) => account.permissions.includes(permission), [account]);

  const refreshAccount = useCallback(async () => {
    await refresh();
  }, [refresh]);

  const authorizedFetch = useCallback(async (path: string, init?: RequestInit) => {
    const response = await apiFetch(path, init);
    if (response.status === 401) {
      await response.body?.cancel();
      lock("expired");
      throw new AuthenticationRequired();
    }
    if (response.status === 403) {
      const body: unknown = await response.clone().json().catch(() => null);
      if (body && typeof body === "object" && "code" in body && body.code === "two_factor_enrollment_required") void refresh().catch(() => {});
    }
    return response;
  }, [lock, refresh]);

  const alerts = useAlertFeed({ enabled: can("alerts.view") && !enrolling, authorizedFetch });
  const jobs = useJobFeed();
  const updates = useUpdateFeed();
  const help = useHelpFeed({ enabled: can("help_requests.view") && !enrolling, authorizedFetch });
  const inventory = useAgentInventory({
    enabled: can("devices.view") && !enrolling,
    authorizedFetch,
    onAlerts: alerts.handle,
    onJobs: jobs.handle,
    onUpdates: updates.handle,
    onHelp: help.handle,
    // A refused or revoked socket means the session or the user's access
    // changed; the account says which.
    onRefused: useCallback(() => void refresh().catch(() => {}), [refresh]),
  });
  const { devices, hasData, status: inventoryStatus, connection, reset: resetInventory } = inventory;
  // The socket brings what changes while it is open, not what it missed.
  const reloadHelp = help.reload;
  useEffect(() => {
    if (connection === "live") void reloadHelp();
  }, [connection, reloadHelp]);
  const reportActionError = useCallback(
    (source: ActionErrorSource, message: string | null) => dispatchActionError({ source, message }),
    [],
  );
  const reportRemoteError = useCallback((message: string | null) => reportActionError("remote", message), [reportActionError]);
  const remote = useRemoteHandoff({ authorizedFetch, reportError: reportRemoteError, userId: account.user.id });
  const settingsDraft = useSettingsDraft(settings);

  useIdleSession({
    enabled: true,
    userId: account.user.id,
    timeoutMinutes: account.idle_timeout_minutes,
    onTimeout: useCallback(() => {
      resetInventory();
      void signOut("idle");
    }, [resetInventory, signOut]),
  });

  // Navigating closes the small-screen menu, so it doesn't cover the new page.
  const [navPath, setNavPath] = useState(location.pathname);
  if (navPath !== location.pathname) {
    setNavPath(location.pathname);
    setIsNavOpen(false);
  }

  const deleteAgent = useCallback(async (agent: Agent) => {
    const confirmed = await confirmAction("Delete device", `Delete ${agent.name}? The Agent will uninstall itself and remove its local files. If it is offline, cleanup will run the next time it connects.`);
    if (!confirmed) return false;
    setDeletingId(agent.id);
    reportActionError("delete", null);
    try {
      const response = await authorizedFetch(`/v1/agents/${encodeURIComponent(agent.id)}`, { method: "DELETE" });
      if (!response.ok) throw new Error(await errorMessage(response, "The device could not be deleted."));
      // The server publishes agent_deleted to the event socket.
      return true;
    } catch (requestError) {
      if (!(requestError instanceof AuthenticationRequired)) {
        reportActionError("delete", requestError instanceof Error ? requestError.message : "The device could not be deleted.");
      }
      return false;
    } finally {
      setDeletingId(null);
    }
  }, [authorizedFetch, reportActionError, confirmAction]);

  const instanceName = instance?.name ?? "MeshRMM";
  // The same object until something in it changes, so pages re-render for
  // what they read, not each time the shell does.
  const workspace = useMemo<Workspace>(() => ({
    account,
    instanceName,
    can,
    refreshAccount,
    authorizedFetch,
    inventory,
    alerts,
    jobs,
    updates,
    help,
    remote,
    deleteAgent,
    deletingId,
    actionErrors,
    reportActionError,
    devicesSearch,
    setDevicesSearch,
    settings,
    setSettings,
    settingsDraft,
    headerSlot,
    setPageTitle,
  }), [account, actionErrors, alerts, authorizedFetch, can, deleteAgent, deletingId, devicesSearch, headerSlot, help, instanceName, inventory, jobs, refreshAccount, remote, reportActionError, setPageTitle, settings, settingsDraft, updates]);

  if (enrolling && view !== "account") return <Navigate to={VIEW_PATHS.account} replace />;
  if (!canView(account, view) && view === "devices") {
    const home = homeView(account);
    if (home !== "devices") return <Navigate to={VIEW_PATHS[home]} replace />;
  }

  const status = inventoryStatus === "live" ? "Live"
    : inventoryStatus === "stale" ? CONNECTION_STATUS[connection]
    : "Signed in";
  const collapsed = sidebar === "collapsed";

  return (
    <WorkspaceContext.Provider value={workspace}>
      <Frame
        instanceName={instanceName}
        status={status}
        statusState={inventoryStatus === "stale" ? "stale" : inventoryStatus === "live" ? "live" : ""}
        navigation={<Navigation account={account} current={navViewFor(view)} disabled={enrolling} devicesSearch={devicesSearch} devices={hasData ? devices : null} alerts={alerts} help={help} collapsed={collapsed} />}
        collapsed={collapsed}
        onCollapse={(next) => setSidebar(next ? "collapsed" : "expanded")}
        navOpen={isNavOpen}
        onNav={setIsNavOpen}
        search={can("devices.view") && !enrolling ? <DeviceSearch store={devices} /> : null}
        tools={<>
          {can("sessions.connect") && <RemoteAppMenu />}
          <AccountMenu account={account} active={view === "account"} onSignOut={() => { resetInventory(); void signOut(); }} />
        </>}
      >
        {canView(account, "backups") && !enrolling && view !== "backups" && <BackupWarning authorizedFetch={authorizedFetch} to={VIEW_PATHS.backups} />}
        {instance?.address_set === false && !enrolling && view !== "server" && <AddressNotice mayChange={canView(account, "server")} />}
        <PageHeading title={title} view={view} slot={setHeaderSlot} origin={entry.parent} devicesSearch={devicesSearch} />
        {canView(account, view) && <SectionTabs account={account} view={view} />}
        <ViewerChoiceProvider userId={account.user.id} onBrowserLaunch={remote.dismissLaunch}>
          <ListPosition.Provider value={entry.place}>{canView(account, view) ? <Outlet /> : <NoAccessPanel />}</ListPosition.Provider>
        </ViewerChoiceProvider>
      </Frame>
    </WorkspaceContext.Provider>
  );
}

// Until the server has an address, links and Agents can't use it.
function AddressNotice({ mayChange }: { mayChange: boolean }) {
  return (
    <div className="notice-banner" role="status">
      <CircleAlert size={17} aria-hidden="true" />
      <span>This server has no address yet, so devices can&apos;t be enrolled. {mayChange ? <Link to={VIEW_PATHS.server}>Set its address</Link> : "Someone who may change the server's settings can set it, on the Server page."}</span>
    </div>
  );
}

// The sidebar's sections and entries, those the user may open. A section
// folds away with its heading, unless it holds the page that's open.
function Navigation({ account, current, disabled, devicesSearch, devices, alerts, help, collapsed }: {
  account: Account;
  current: View;
  disabled: boolean;
  devicesSearch: string;
  devices: DeviceStore | null;
  alerts: AlertFeed;
  help: HelpFeed;
  collapsed: boolean;
}) {
  const [folded, setFolded] = usePreference("nav-folded", (value) => parseNames(value).join(","));
  const foldedSections = new Set(parseNames(folded));
  const toggle = (section: NavSection) => {
    const next = new Set(foldedSections);
    if (next.has(section)) next.delete(section);
    else next.add(section);
    setFolded([...next].join(","));
  };
  return (
    <nav className="sidebar-nav" id="primary-nav" aria-label="Primary navigation">
      {NAV_SECTIONS.map(({ id, label, views }) => {
        const visible = views.filter((candidate) => canView(account, candidate));
        if (!visible.length) return null;
        const holdsCurrent = visible.includes(current);
        const open = !label || collapsed || holdsCurrent || !foldedSections.has(id);
        return (
          <div key={id} className="nav-section">
            {label && (
              <button type="button" className="nav-section-label" aria-expanded={open} disabled={holdsCurrent} onClick={() => toggle(id)}>
                <span>{label}</span>{open ? <ChevronDown size={13} aria-hidden="true" /> : <ChevronRight size={13} aria-hidden="true" />}
              </button>
            )}
            {open && (
              <ul>
                {visible.map((candidate) => (
                  <li key={candidate}>
                    <NavItem view={candidate} current={current} disabled={disabled} collapsed={collapsed} search={candidate === "devices" ? devicesSearch : ""}>
                      {candidate === "devices" && devices ? <DeviceCount devices={devices} /> : null}
                      {candidate === "alerts" ? <AlertCount feed={alerts} /> : null}
                      {candidate === "help-requests" ? <HelpCount feed={help} /> : null}
                    </NavItem>
                  </li>
                ))}
              </ul>
            )}
          </div>
        );
      })}
    </nav>
  );
}

// The navigation's counts follow the store and the feed themselves, so a
// device or alert event re-renders them, not the workspace.
function DeviceCount({ devices }: { devices: DeviceStore }) {
  return <em className="nav-count">{useDeviceCounts(devices).total}</em>;
}

function AlertCount({ feed }: { feed: AlertFeed }) {
  const counts = useAlertCounts(feed);
  if (!counts || counts.open <= 0) return null;
  return <em className={`nav-count alert-count ${topSeverity(counts) ?? ""}`} aria-label={`${counts.open} open`}>{counts.open}</em>;
}

function HelpCount({ feed }: { feed: HelpFeed }) {
  const count = waiting(useHelpQueue(feed).requests ?? []);
  if (!count) return null;
  return <em className="nav-count alert-count warning" aria-label={`${count} waiting`}>{count}</em>;
}

function Frame({ instanceName, status, statusState = "", navigation, collapsed = false, onCollapse, navOpen = false, onNav, search, tools, children }: {
  instanceName: string | undefined;
  status: string;
  statusState?: "" | "live" | "stale";
  navigation?: ReactNode;
  collapsed?: boolean;
  onCollapse?: (collapsed: boolean) => void;
  navOpen?: boolean;
  onNav?: (open: boolean) => void;
  search?: ReactNode;
  tools?: ReactNode;
  children: ReactNode;
}) {
  const name = instanceName ?? "MeshRMM";
  // Escape closes the small-screen menu.
  useEffect(() => {
    if (!navOpen) return;
    const onKeyDown = (event: KeyboardEvent) => { if (event.key === "Escape") onNav?.(false); };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [navOpen, onNav]);
  return (
    <div className={`app-shell${collapsed ? " sidebar-collapsed" : ""}${navOpen ? " nav-open" : ""}`}>
      <aside className="sidebar" aria-label="Sidebar">
        <div className="sidebar-brand">
          <Link to="/" className="brand" aria-label={`${name} home`} title={name}>
            <BrandMark />
            <span>{name}</span>
          </Link>
          {navigation && <button type="button" className="icon-button ghost nav-close" onClick={() => onNav?.(false)} aria-label="Close navigation"><X size={18} /></button>}
        </div>
        {navigation ?? <div className="sidebar-nav" aria-hidden="true"><span className="nav-skeleton" /><span className="nav-skeleton" /><span className="nav-skeleton" /></div>}
        {navigation && (
          <div className="sidebar-footer">
            <button type="button" className="sidebar-collapse" onClick={() => onCollapse?.(!collapsed)} aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"} title={collapsed ? "Expand sidebar" : "Collapse sidebar"}>
              {collapsed ? <PanelLeftOpen size={17} aria-hidden="true" /> : <PanelLeftClose size={17} aria-hidden="true" />}<span>Collapse</span>
            </button>
          </div>
        )}
      </aside>
      {navigation && navOpen && <div className="nav-scrim" aria-hidden="true" onClick={() => onNav?.(false)} />}
      <div className="app-main">
        <header className="topbar">
          {navigation && (
            <button className="icon-button ghost nav-toggle" onClick={() => onNav?.(!navOpen)} aria-label={navOpen ? "Close navigation" : "Open navigation"} aria-expanded={navOpen} aria-controls="primary-nav">
              <Menu size={19} />
            </button>
          )}
          <Link to="/" className="brand topbar-brand" aria-label={`${name} home`}>
            <BrandMark />
          </Link>
          {search}
          <div className="topbar-tools">
            <span className={`connection-status ${statusState}`} role="status" title={status}><i aria-hidden="true" /><span>{status}</span></span>
            {tools}
          </div>
        </header>
        <main className="page-wrap" id="main">{children}</main>
      </div>
    </div>
  );
}

// Three linked nodes: a mesh.
export function BrandMark() {
  return (
    <svg className="brand-mark" viewBox="0 0 24 24" width="24" height="24" aria-hidden="true">
      <path d="M6 17.5 12 6l6 11.5H6Z" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinejoin="round" />
      <circle cx="12" cy="6" r="3" fill="currentColor" />
      <circle cx="6" cy="17.5" r="3" fill="currentColor" />
      <circle cx="18" cy="17.5" r="3" fill="currentColor" />
    </svg>
  );
}

// The page's title and its own controls (HeaderActions), with a way back to
// the page it opened from.
function PageHeading({ title, view, slot, origin, devicesSearch = "" }: {
  title: string;
  view?: View;
  slot?: (element: HTMLElement | null) => void;
  origin?: { view: View; url: string };
  devicesSearch?: string;
}) {
  const navigate = useNavigate();
  const parent = view ? VIEWS[view].parent : undefined;
  const back = parent && origin ? origin.view : parent;
  const path = back ? origin?.url ?? (VIEW_PATHS[back] + (back === "devices" ? devicesSearch : "")) : null;
  return (
    <section className="page-heading">
      <div className="page-title">
        {back && path && (
          <Link className="page-parent" to={path} onClick={(event) => {
            if (!origin || event.button || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
            event.preventDefault();
            void navigate(-1);
          }}>{VIEWS[back].title}<ChevronRight size={13} aria-hidden="true" /></Link>
        )}
        <h1>{title}</h1>
      </div>
      {slot && <div className="heading-actions" ref={slot} />}
    </section>
  );
}

// The pages shown with this one, as tabs under the heading.
function SectionTabs({ account, view }: { account: Account; view: View }) {
  const tabs = groupViews(view).filter((candidate) => canView(account, candidate));
  if (tabs.length < 2) return null;
  return (
    <nav className="tabs section-tabs" aria-label={VIEWS[tabs[0]].title}>
      {tabs.map((candidate) => (
        <Link key={candidate} to={VIEW_PATHS[candidate]} aria-current={candidate === view ? "page" : undefined}>{tabLabel(candidate)}</Link>
      ))}
    </nav>
  );
}

// The viewer is needed to connect, so its download stays one click away.
function RemoteAppMenu() {
  const platform = useViewerPlatform();
  const { open, setOpen, container, trigger } = usePopover();
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className="tool-button" onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "remote-app-panel" : undefined} title="Get MeshRMM Remote">
        <MonitorDown size={16} aria-hidden="true" /><span className="tool-label">Remote app</span>
      </button>
      {open && (
        <section id="remote-app-panel" className="popover remote-app-panel" aria-labelledby="remote-app-title">
          <h2 id="remote-app-title">MeshRMM Remote</h2>
          <p>Install it on this computer to connect to devices.</p>
          <ViewerDownloadLinks platform={platform} />
        </section>
      )}
    </div>
  );
}

function AccountMenu({ account, active, onSignOut }: { account: Account; active: boolean; onSignOut: () => void }) {
  const { open, setOpen, container, trigger } = usePopover();
  const [theme, setTheme] = usePreference("theme", parseTheme);
  const chooseTheme = (next: ThemePreference) => {
    setTheme(next);
    applyTheme(next);
  };
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className={`avatar-button${active ? " active" : ""}`} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "account-menu" : undefined} aria-label={`Account: ${account.user.display_name}`}>
        {initials(account.user.display_name || account.user.email)}
      </button>
      {open && (
        <div id="account-menu" className="popover menu account-menu">
          <div className="account-menu-identity"><strong>{account.user.display_name}</strong><span>{account.user.email}</span></div>
          <Link to={VIEW_PATHS.account} onClick={() => setOpen(false)} aria-current={active ? "page" : undefined}><UserRound size={16} aria-hidden="true" />Your account</Link>
          <div className="menu-theme" role="group" aria-label="Theme">
            {THEME_PREFERENCES.map((option) => {
              const { label, icon: Icon } = THEME_LABELS[option];
              return <button key={option} type="button" aria-pressed={theme === option} onClick={() => chooseTheme(option)} title={`${label} theme`}><Icon size={14} aria-hidden="true" />{label}</button>;
            })}
          </div>
          <button type="button" onClick={onSignOut}><LogOut size={16} aria-hidden="true" />Sign out</button>
        </div>
      )}
    </div>
  );
}

function LoadingPanel() {
  return <p className="page-status" role="status"><LoaderCircle size={16} className="spin" /> Loading…</p>;
}

function UnavailablePanel({ message, retrying }: { message: string; retrying: boolean }) {
  const { retry } = useSession();
  return (
    <section className="notice-card">
      <h2>MeshRMM could not be loaded</h2>
      <p role="alert">{message}</p>
      <p>{retrying ? "Retrying automatically." : "Resolve the problem, then try again."}</p>
      <button className="secondary-button" onClick={retry}><RefreshCw size={16} /> Retry now</button>
    </section>
  );
}

function NoAccessPanel() {
  return (
    <section className="notice-card">
      <h2>You don&apos;t have access to this page</h2>
      <p>Ask an administrator if you need it.</p>
    </section>
  );
}

const PAUSED_COPY: Record<LockReason, { title: string; detail: (minutes: number | null) => string }> = {
  idle: {
    title: "Signed out for inactivity",
    detail: (minutes) => `This server signs out inactive browsers after ${minutes === null ? "a while" : formatIdleTimeout(minutes)}.`,
  },
  expired: { title: "Your session has ended", detail: () => "Sign in again to continue." },
  elsewhere: { title: "You signed out in another tab", detail: () => "Sign in again to continue here." },
};

function PausedCard({ reason, idleTimeoutMinutes }: { reason: LockReason; idleTimeoutMinutes: number | null }) {
  const location = useLocation();
  const copy = PAUSED_COPY[reason];
  return (
    <section className="notice-card session-paused-card">
      <h1>{copy.title}</h1>
      <p>{copy.detail(idleTimeoutMinutes)}</p>
      <Link className="primary-button" to={loginPath(`${location.pathname}${location.search}`)}><LogIn size={16} /> Sign in again</Link>
    </section>
  );
}

function initials(name: string) {
  const words = name.trim().split(/\s+/u).filter(Boolean);
  const letters = words.length > 1 ? [words[0], words[words.length - 1]] : [words[0] ?? ""];
  return letters.map((word) => Array.from(word)[0] ?? "").join("").toUpperCase() || "··";
}

// Navigation entries are links so they can open in a new tab. Unavailable
// entries stay disabled buttons. Collapsed to icons, the title names them.
function NavItem({ view, search = "", current, disabled, collapsed, children }: {
  view: View;
  collapsed: boolean;
  // Carries the Devices filters so returning to Devices restores them.
  search?: string;
  current: View;
  disabled: boolean;
  children?: ReactNode;
}) {
  const Icon = VIEW_ICONS[view];
  const className = `nav-item${view === current ? " active" : ""}`;
  const ariaCurrent = view === current ? "page" : undefined;
  const title = collapsed ? VIEWS[view].title : undefined;
  const content = <><Icon size={17} aria-hidden="true" /><span className="nav-label">{VIEWS[view].title}</span>{children}</>;
  if (disabled) {
    return <button type="button" className={className} aria-current={ariaCurrent} title={title} disabled>{content}</button>;
  }
  return <Link to={`${VIEW_PATHS[view]}${search}`} className={className} aria-current={ariaCurrent} title={title}>{content}</Link>;
}
