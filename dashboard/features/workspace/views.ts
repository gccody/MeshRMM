// The workspace's pages, in one registry: each page's path, title, who may
// open it, and how it sits among the others. The shell, the routes and the
// prerendered pages all read it, so a new page is one entry here, its
// content in src/app.tsx and, if the sidebar lists it, its place in
// NAV_SECTIONS.
// Imports carry the .ts extension so node:test can load this module directly.
import { type Account, type Permission, canAny } from "../auth/types.ts";

export type View = "devices" | "device" | "companies" | "company" | "custom-fields" | "local-admin-passwords" | "tags" | "maintenance" | "deployment" | "software" | "security" | "updates" | "update-rules" | "applications" | "toolbox" | "alerts" | "alert-rules" | "help-requests" | "tray" | "reports" | "notification-channels" | "users" | "roles" | "authentication" | "settings" | "server" | "backups" | "audit" | "account" | "jobs" | "job" | "policies" | "terminal" | "files" | "tools" | "remote" | "support-remote" | "quick-support";

// The sidebar's sections, top to bottom.
export type NavSection = "main" | "manage" | "automate" | "configure" | "admin";

type ViewSpec = {
  path: string;
  // The page's heading, window title and sidebar entry.
  title: string;
  // A user sees the page when they hold any of these; none is open to all.
  access: readonly Permission[];
  // The page it opens from, whose sidebar entry it lights up.
  parent?: View;
  // Pages shown together, as tabs under their heading: each names the first.
  group?: View;
  // The page's tab in its group, when it differs from its title.
  tab?: string;
};

// Jobs show to those who start them, policies' managers and auditors.
const JOB_ACCESS: readonly Permission[] = ["scripts.run", "files.deliver", "updates.view", "updates.install", "applications.view", "applications.deploy", "automation.manage", "audit.view"];

// In the order a user lands on them: their home is the first they may see.
export const VIEWS: Record<View, ViewSpec> = {
  devices: { path: "/", title: "Devices", access: ["devices.view"] },
  device: { path: "/device", title: "Device", access: ["devices.view"], parent: "devices" },
  companies: { path: "/companies", title: "Companies", access: ["devices.view"] },
  company: { path: "/company", title: "Company", access: ["devices.view"], parent: "companies" },
  "custom-fields": { path: "/custom-fields", title: "Custom fields", access: ["custom_fields.manage"] },
  "local-admin-passwords": { path: "/local-admin-passwords", title: "Local admin passwords", access: ["local_admin_passwords.manage", "local_admin_passwords.reveal"] },
  tags: { path: "/tags", title: "Tags", access: ["devices.view"] },
  maintenance: { path: "/maintenance", title: "Maintenance", access: ["devices.view"] },
  deployment: { path: "/deployment", title: "Deployment tokens", access: ["devices.enroll"] },
  software: { path: "/software", title: "Software", access: ["devices.view"] },
  security: { path: "/security", title: "Security", access: ["devices.view"] },
  updates: { path: "/updates", title: "Updates", access: ["updates.view"], group: "updates", tab: "Devices" },
  "update-rules": { path: "/update-rules", title: "Update rules", access: ["updates.block"], group: "updates", tab: "Rules" },
  applications: { path: "/applications", title: "Applications", access: ["applications.view"] },
  toolbox: { path: "/toolbox", title: "Toolbox", access: ["scripts.run", "scripts.manage_shared", "files.deliver", "files.manage_shared"] },
  alerts: { path: "/alerts", title: "Alerts", access: ["alerts.view"], group: "alerts" },
  "alert-rules": { path: "/alert-rules", title: "Alert rules", access: ["alerts.view"], group: "alerts", tab: "Rules" },
  "notification-channels": { path: "/notification-channels", title: "Notification channels", access: ["alerts.manage"], group: "alerts", tab: "Channels" },
  "help-requests": { path: "/help-requests", title: "Help requests", access: ["help_requests.view"] },
  tray: { path: "/tray", title: "Tray and self-service", access: ["tray.manage"] },
  reports: { path: "/reports", title: "Reports", access: ["reports.view"] },
  users: { path: "/users", title: "Users", access: ["users.manage"] },
  roles: { path: "/roles", title: "Roles", access: ["roles.manage"] },
  authentication: { path: "/authentication", title: "Authentication", access: ["authentication.manage", "api_tokens.manage"] },
  settings: { path: "/settings", title: "Settings", access: ["settings.manage"] },
  server: { path: "/server", title: "Server", access: ["server.manage"] },
  backups: { path: "/backups", title: "Backups", access: ["backups.manage"] },
  audit: { path: "/audit", title: "Audit log", access: ["audit.view"] },
  // After the audit log, so its readers (who see jobs too) still land on it.
  jobs: { path: "/jobs", title: "Jobs", access: JOB_ACCESS },
  job: { path: "/job", title: "Job", access: JOB_ACCESS, parent: "jobs" },
  policies: { path: "/policies", title: "Policies", access: ["automation.manage"] },
  "quick-support": { path: "/quick-support", title: "Quick Support", access: ["sessions.quick_support", "sessions.close_any"] },
  account: { path: "/account", title: "Your account", access: [] },
  // Last, so nobody lands on them: they need a device.
  terminal: { path: "/terminal", title: "Terminal", access: ["terminal.connect", "terminal.connect_system"], parent: "devices" },
  files: { path: "/files", title: "Files", access: ["files.browse"], parent: "devices" },
  tools: { path: "/tools", title: "Remote tools", access: ["tools.processes.view", "tools.services.view", "tools.registry.view"], parent: "devices" },
  remote: { path: "/remote", title: "Remote session", access: ["sessions.connect", "sessions.connect_background"], parent: "devices" },
  "support-remote": { path: "/support-remote", title: "Remote session", access: ["sessions.quick_support"], parent: "quick-support" },
};

export const VIEW_LIST = Object.keys(VIEWS) as View[];

export const VIEW_PATHS = Object.fromEntries(VIEW_LIST.map((view) => [view, VIEWS[view].path])) as Record<View, string>;

// The sidebar, top to bottom: its sections and the pages each lists. A page
// that isn't listed opens from its parent or as a tab of its group.
export const NAV_SECTIONS: readonly { id: NavSection; label: string | null; views: readonly View[] }[] = [
  { id: "main", label: null, views: ["devices", "alerts", "help-requests", "companies", "quick-support"] },
  { id: "manage", label: "Manage", views: ["updates", "applications", "software", "security", "local-admin-passwords"] },
  { id: "automate", label: "Automation", views: ["toolbox", "jobs", "policies", "reports"] },
  { id: "configure", label: "Configure", views: ["tags", "maintenance", "custom-fields", "tray", "deployment"] },
  { id: "admin", label: "Administration", views: ["users", "roles", "authentication", "settings", "server", "backups", "audit"] },
];

export function canView(account: Pick<Account, "permissions" | "is_administrator"> | null, view: View) {
  if (!account) return false;
  const required = VIEWS[view].access;
  // Only administrators manage single sign-on, directory sync and email, on
  // the Authentication page.
  if (view === "authentication" && account.is_administrator) return true;
  return required.length === 0 || canAny(account, required);
}

// Where a user lands: Devices if they may see it, else their first page.
export function homeView(account: Pick<Account, "permissions" | "is_administrator"> | null): View {
  return VIEW_LIST.find((view) => canView(account, view)) ?? "account";
}

// The sidebar entry a page lights up: its own, its group's, or its parent's.
export function navViewFor(view: View): View {
  const spec = VIEWS[view];
  return spec.parent ?? spec.group ?? view;
}

// The pages shown as tabs with this one, in order, or none.
export function groupViews(view: View): View[] {
  const group = VIEWS[view].group;
  return group ? VIEW_LIST.filter((candidate) => VIEWS[candidate].group === group) : [];
}

export const tabLabel = (view: View) => VIEWS[view].tab ?? VIEWS[view].title;

export function viewForPath(pathname: string | null | undefined): View | null {
  const path = (pathname ?? "/").replace(/\/+$/, "") || "/";
  return VIEW_LIST.find((view) => VIEWS[view].path === path) ?? null;
}
