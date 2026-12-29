import { type ComponentType, type ReactNode, Suspense, lazy } from "react";
import { LoaderCircle } from "lucide-react";
import { ConfirmationProvider } from "../lib/confirmation";
import { Link, Route, Routes } from "react-router";
import { DevicesPanel } from "../features/agents/devices-panel";
import { InvitePage } from "../features/auth/invite-page";
import { LoginPage } from "../features/auth/login-page";
import { AuthCard, PublicLayout } from "../features/auth/public-layout";
import { ResetPage } from "../features/auth/reset-page";
import { SessionProvider, useDocumentTitle } from "../features/auth/session";
import { SetupPage } from "../features/auth/setup-page";
import { SupportPage } from "../features/quick-support/support-page";
import { ServerPage } from "../features/server/server-page";
import { TerminalPage } from "../features/terminal/terminal-page";
import { ToolsPage } from "../features/tools/tools-page";
import { RemotePage, SupportRemotePage } from "../features/remote/remote-page";
import { VIEWS, VIEW_LIST, type View } from "../features/workspace/views";
import { WorkspaceShell } from "../features/workspace/workspace-shell";
import { NOT_FOUND_TITLE } from "./pages";

// Only signed-in visitors load these pages. Keep the shell usable if a
// deployment replaces an asset while a tab is open. Never reload on the
// user's behalf, as that could discard work or end a session.
function deferred(load: () => Promise<ComponentType>) {
  const Page = lazy(async () => {
    try {
      return { default: await load() };
    } catch {
      return { default: PageUnavailable };
    }
  });
  return (
    <Suspense fallback={<div role="status" className="empty-state compact"><LoaderCircle className="spin" aria-hidden="true" /> Loading…</div>}>
      <Page />
    </Suspense>
  );
}

function PageUnavailable() {
  return (
    <div role="alert" className="empty-state compact">
      <strong>This page couldn’t load.</strong>
      <span>Check your connection. If the server was updated, reload to get the latest version.</span>
      <button type="button" className="secondary-button" onClick={() => window.location.reload()}>Reload page</button>
    </div>
  );
}

// Each workspace page's content; features/workspace/views.ts says where it
// lives, who may open it and where the sidebar lists it.
const PAGE_CONTENT: Record<View, ReactNode> = {
  devices: <DevicesPanel />,
  device: deferred(() => import("../features/metrics/device-page").then((page) => page.DevicePage)),
  terminal: <TerminalPage />,
  files: deferred(() => import("../features/files/files-page").then((page) => page.FilesPage)),
  tools: <ToolsPage />,
  remote: <RemotePage />,
  "support-remote": <SupportRemotePage />,
  "quick-support": deferred(() => import("../features/quick-support/quick-support-page").then((page) => page.QuickSupportPage)),
  companies: deferred(() => import("../features/companies/companies-panel").then((page) => page.CompaniesPanel)),
  company: deferred(() => import("../features/companies/company-page").then((page) => page.CompanyPage)),
  "custom-fields": deferred(() => import("../features/custom-fields/custom-fields-page").then((page) => page.CustomFieldsPage)),
  "local-admin-passwords": deferred(() => import("../features/local-admin-passwords/policies-page").then((page) => page.LocalAdminPoliciesPage)),
  tags: deferred(() => import("../features/tags/tags-page").then((page) => page.TagsPage)),
  maintenance: deferred(() => import("../features/maintenance/maintenance-page").then((page) => page.MaintenancePage)),
  deployment: deferred(() => import("../features/deployment/deployment-page").then((page) => page.DeploymentPage)),
  software: deferred(() => import("../features/system-info/software-page").then((page) => page.SoftwarePage)),
  security: deferred(() => import("../features/security/security-page").then((page) => page.SecurityPage)),
  updates: deferred(() => import("../features/updates/updates-page").then((page) => page.UpdatesPage)),
  "update-rules": deferred(() => import("../features/updates/update-rules-page").then((page) => page.UpdateRulesPage)),
  applications: deferred(() => import("../features/applications/applications-page").then((page) => page.ApplicationsPage)),
  toolbox: deferred(() => import("../features/toolbox/toolbox-panel").then((page) => page.ToolboxPanel)),
  jobs: deferred(() => import("../features/automation/jobs-page").then((page) => page.JobsPage)),
  job: deferred(() => import("../features/automation/job-page").then((page) => page.JobPage)),
  policies: deferred(() => import("../features/automation/policies-page").then((page) => page.PoliciesPage)),
  alerts: deferred(() => import("../features/alerts/alerts-page").then((page) => page.AlertsPage)),
  "alert-rules": deferred(() => import("../features/alerts/rules-page").then((page) => page.RulesPage)),
  "notification-channels": deferred(() => import("../features/alerts/channels-page").then((page) => page.ChannelsPage)),
  "help-requests": deferred(() => import("../features/help-requests/help-requests-page").then((page) => page.HelpRequestsPage)),
  tray: deferred(() => import("../features/tray/tray-page").then((page) => page.TrayPage)),
  reports: deferred(() => import("../features/reports/reports-page").then((page) => page.ReportsPage)),
  users: deferred(() => import("../features/users/users-panel").then((page) => page.UsersPanel)),
  roles: deferred(() => import("../features/roles/roles-panel").then((page) => page.RolesPanel)),
  authentication: deferred(() => import("../features/authentication/authentication-panel").then((page) => page.AuthenticationPanel)),
  settings: deferred(() => import("../features/settings/settings-page").then((page) => page.SettingsPanel)),
  server: <ServerPage />,
  backups: deferred(() => import("../features/backups/backups-page").then((page) => page.BackupsPage)),
  audit: deferred(() => import("../features/audit/audit-panel").then((page) => page.AuditPanel)),
  account: deferred(() => import("../features/account/account-panel").then((page) => page.AccountPanel)),
};

// The whole website. The browser renders it under the browser's router, and
// the build prerenders each page under a StaticRouter.
export function App() {
  return (
    <SessionProvider>
      <div className="app-root">
        <ConfirmationProvider>
          <Routes>
            <Route element={<WorkspaceShell />}>
              {VIEW_LIST.map((view) => VIEWS[view].path === "/"
                ? <Route key={view} index element={PAGE_CONTENT[view]} />
                : <Route key={view} path={VIEWS[view].path.slice(1)} element={PAGE_CONTENT[view]} />)}
            </Route>
            <Route element={<PublicLayout />}>
              <Route path="login" element={<LoginPage />} />
              <Route path="setup" element={<SetupPage />} />
              <Route path="invite" element={<InvitePage />} />
              <Route path="reset" element={<ResetPage />} />
              <Route path="support" element={<SupportPage />} />
              <Route path="*" element={<NotFoundPage />} />
            </Route>
          </Routes>
        </ConfirmationProvider>
      </div>
    </SessionProvider>
  );
}

function NotFoundPage() {
  useDocumentTitle(NOT_FOUND_TITLE);
  return (
    <AuthCard title={NOT_FOUND_TITLE}>
      <p>There&apos;s nothing at this address. Check the link, or start from the devices list.</p>
      <Link className="primary-button" to="/">Go to MeshRMM</Link>
    </AuthCard>
  );
}
