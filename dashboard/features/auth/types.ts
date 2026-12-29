// What the server says about itself and the signed-in account.
import type { RequestOptionsJSON } from "../../lib/webauthn";
import type { SecondFactorMethod } from "./sign-in";

// GET /v1/instance: what the website needs before anyone signs in.
export type Instance = {
  name: string;
  // No account exists yet; first-run setup creates the administrator.
  setup_required: boolean;
  // What first-run setup can choose, while it's required. The database can
  // be chosen unless the server's configuration sets it.
  setup: { database: "sqlite" | "postgres"; database_locked: boolean } | null;
  // Someone set the server's address. Until then nothing can enroll.
  address_set: boolean;
  sign_in: {
    password: boolean;
    // Whether "forgot password" can email a reset link.
    password_reset_email: boolean;
    // False when the server's public address can't host passkeys.
    passkey: boolean;
    // Single sign-on, with the name its button shows.
    sso: { name: string } | null;
  };
  password_min_length: number;
  // Whether the public /support page gives out the support program.
  quick_support: boolean;
};

export type Permission =
  | "devices.view"
  | "devices.edit"
  | "devices.enroll"
  | "devices.delete"
  | "devices.rotate_credentials"
  | "companies.manage"
  | "tags.manage"
  | "custom_fields.manage"
  | "custom_fields.reveal"
  | "recovery_keys.reveal"
  | "credentials.manage"
  | "credentials.use"
  | "local_admin_passwords.reveal"
  | "local_admin_passwords.manage"
  | "devices.wake"
  | "devices.maintenance"
  | "sessions.connect"
  | "sessions.control"
  | "sessions.clipboard_to_device"
  | "sessions.clipboard_from_device"
  | "sessions.files_to_device"
  | "sessions.files_from_device"
  | "sessions.connect_background"
  | "sessions.quick_support"
  | "sessions.close_any"
  | "terminal.connect"
  | "terminal.connect_system"
  | "scripts.run"
  | "scripts.manage_shared"
  | "files.deliver"
  | "files.browse"
  | "files.manage"
  | "files.system"
  | "files.manage_shared"
  | "tools.processes.view"
  | "tools.processes.manage"
  | "tools.services.view"
  | "tools.services.manage"
  | "tools.registry.view"
  | "tools.registry.manage"
  | "updates.view"
  | "updates.install"
  | "updates.block"
  | "applications.view"
  | "applications.deploy"
  | "applications.manage"
  | "jobs.run_wide"
  | "automation.manage"
  | "alerts.view"
  | "alerts.respond"
  | "alerts.manage"
  | "help_requests.view"
  | "help_requests.respond"
  | "help_requests.screenshots"
  | "tray.manage"
  | "reports.view"
  | "reports.manage"
  | "users.manage"
  | "roles.manage"
  | "settings.manage"
  | "server.manage"
  | "backups.manage"
  | "authentication.manage"
  | "api_tokens.manage"
  | "audit.view";

export type RoleRef = { id: string; name: string };

// GET /v1/account
export type Account = {
  user: {
    id: string;
    email: string;
    display_name: string;
    has_password: boolean;
    created_at: number;
    last_sign_in_at: number | null;
  };
  two_factor: {
    // With an authenticator app, a passkey or both.
    enabled: boolean;
    totp: boolean;
    passkeys: number;
    // The instance requires it of password sign-ins.
    required: boolean;
    // Nothing but account security works until it is set up.
    enrollment_required: boolean;
    recovery_codes_remaining: number;
  };
  roles: RoleRef[];
  permissions: Permission[];
  // Those of `permissions` held only in some companies: they don't apply
  // to other companies' devices or to devices in no company.
  limited_permissions: Permission[];
  is_administrator: boolean;
  session: { id: string; auth_method: AuthMethod; created_at: number; expires_at: number };
  // Sign the browser out after this long without activity.
  idle_timeout_minutes: number;
  // Device users approve each connection, so Connect asks for a reason.
  connection_approval: boolean;
};

// How a session was signed in; "oidc" is single sign-on.
export type AuthMethod = "password" | "passkey" | "oidc";

// The body of a response that signs the browser in. `methods` are the
// second factors the user has; `passkey` is the prompt for theirs.
export type SignInResult =
  | { status: "signed_in"; two_factor_enrollment_required: boolean }
  | { status: "second_factor_required"; challenge: string; methods: SecondFactorMethod[]; passkey?: RequestOptionsJSON };

export const can = (account: Pick<Account, "permissions"> | null | undefined, permission: Permission) =>
  Boolean(account?.permissions.includes(permission));

// Whether the account holds the permission in every company, as acting on
// every device at once needs.
export const canEverywhere = (account: Pick<Account, "permissions" | "limited_permissions"> | null | undefined, permission: Permission) =>
  can(account, permission) && !account?.limited_permissions?.includes(permission);

export const canAny = (account: Pick<Account, "permissions"> | null | undefined, permissions: readonly Permission[]) =>
  permissions.some((permission) => can(account, permission));
