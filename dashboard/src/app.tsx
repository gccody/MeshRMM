import type { ReactNode } from "react";
import { Link, Route, Routes } from "react-router";
import { AccountPanel } from "../features/account/account-panel";
import { DevicesPanel } from "../features/agents/devices-panel";
import { AlertsPage } from "../features/alerts/alerts-page";
import { ChannelsPage } from "../features/alerts/channels-page";
import { RulesPage } from "../features/alerts/rules-page";
import { ApplicationsPage } from "../features/applications/applications-page";
import { JobPage } from "../features/automation/job-page";
import { JobsPage } from "../features/automation/jobs-page";
import { PoliciesPage } from "../features/automation/policies-page";
import { BackupsPage } from "../features/backups/backups-page";
import { DevicePage } from "../features/metrics/device-page";
import { CompaniesPanel } from "../features/companies/companies-panel";
import { CompanyPage } from "../features/companies/company-page";
import { CustomFieldsPage } from "../features/custom-fields/custom-fields-page";
import { LocalAdminPoliciesPage } from "../features/local-admin-passwords/policies-page";
import { TagsPage } from "../features/tags/tags-page";
import { MaintenancePage } from "../features/maintenance/maintenance-page";
import { DeploymentPage } from "../features/deployment/deployment-page";
import { AuditPanel } from "../features/audit/audit-panel";
import { AuthenticationPanel } from "../features/authentication/authentication-panel";
import { HelpRequestsPage } from "../features/help-requests/help-requests-page";
import { InvitePage } from "../features/auth/invite-page";
import { LoginPage } from "../features/auth/login-page";
import { AuthCard, PublicLayout } from "../features/auth/public-layout";
import { ResetPage } from "../features/auth/reset-page";
import { SessionProvider, useDocumentTitle } from "../features/auth/session";
import { SetupPage } from "../features/auth/setup-page";
import { QuickSupportPage } from "../features/quick-support/quick-support-page";
import { SupportPage } from "../features/quick-support/support-page";
import { ReportsPage } from "../features/reports/reports-page";
import { RolesPanel } from "../features/roles/roles-panel";
import { ServerPage } from "../features/server/server-page";
import { SettingsPanel } from "../features/settings/settings-page";
import { SecurityPage } from "../features/security/security-page";
import { SoftwarePage } from "../features/system-info/software-page";
import { TerminalPage } from "../features/terminal/terminal-page";
import { FilesPage } from "../features/files/files-page";
import { ToolsPage } from "../features/tools/tools-page";
import { RemotePage, SupportRemotePage } from "../features/remote/remote-page";
import { TrayPage } from "../features/tray/tray-page";
import { ToolboxPanel } from "../features/toolbox/toolbox-panel";
import { UpdateRulesPage } from "../features/updates/update-rules-page";
import { UpdatesPage } from "../features/updates/updates-page";
import { UsersPanel } from "../features/users/users-panel";
import { VIEWS, VIEW_LIST, type View } from "../features/workspace/views";
import { WorkspaceShell } from "../features/workspace/workspace-shell";
import { NOT_FOUND_TITLE } from "./pages";

// Each workspace page's content; features/workspace/views.ts says where it
// lives, who may open it and where the sidebar lists it.
const PAGE_CONTENT: Record<View, ReactNode> = {
  devices: <DevicesPanel />,
  device: <DevicePage />,
  terminal: <TerminalPage />,
  files: <FilesPage />,
  tools: <ToolsPage />,
  remote: <RemotePage />,
  "support-remote": <SupportRemotePage />,
  "quick-support": <QuickSupportPage />,
  companies: <CompaniesPanel />,
  company: <CompanyPage />,
  "custom-fields": <CustomFieldsPage />,
  "local-admin-passwords": <LocalAdminPoliciesPage />,
  tags: <TagsPage />,
  maintenance: <MaintenancePage />,
  deployment: <DeploymentPage />,
  software: <SoftwarePage />,
  security: <SecurityPage />,
  updates: <UpdatesPage />,
  "update-rules": <UpdateRulesPage />,
  applications: <ApplicationsPage />,
  toolbox: <ToolboxPanel />,
  jobs: <JobsPage />,
  job: <JobPage />,
  policies: <PoliciesPage />,
  alerts: <AlertsPage />,
  "alert-rules": <RulesPage />,
  "notification-channels": <ChannelsPage />,
  "help-requests": <HelpRequestsPage />,
  tray: <TrayPage />,
  reports: <ReportsPage />,
  users: <UsersPanel />,
  roles: <RolesPanel />,
  authentication: <AuthenticationPanel />,
  settings: <SettingsPanel />,
  server: <ServerPage />,
  backups: <BackupsPage />,
  audit: <AuditPanel />,
  account: <AccountPanel />,
};

// The whole website. The browser renders it under the browser's router, and
// the build prerenders each page under a StaticRouter.
export function App() {
  return (
    <SessionProvider>
      <div className="app-root">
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
