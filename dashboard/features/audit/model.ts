// Audit events and how the website words them. Imports carry the .ts
// extension so node:test can load this module directly.

export type AuditEvent = {
  id: string;
  actor_user_id: string | null;
  // Who did it, as recorded then: an email, "anonymous", "command line", or
  // an identity provider such as "SCIM (Okta)" or "SSO (Okta)", which has
  // no user ID.
  actor_label: string;
  action: string;
  target_type: string;
  target_id: string;
  metadata: Record<string, unknown>;
  ip: string | null;
  // The personal API token the user acted with, rather than the website.
  api_token: { id: string; name: string } | null;
  created_at: number;
};

export type AuditPage = { events: AuditEvent[]; next?: string };

// A file or syslog collector the server sends the audit log to.
export type AuditOutput = {
  name: string;
  destination: string;
  // Events it doesn't have yet.
  pending: number;
  last_delivered_at: number | null;
  // Both null while deliveries succeed.
  failing_since: number | null;
  error: string | null;
};

export function outputState(output: Pick<AuditOutput, "pending" | "error">) {
  if (output.error !== null) return { label: "Failing", badge: "severity-critical" };
  if (output.pending > 0) return { label: "Sending", badge: "badge-muted" };
  return { label: "Up to date", badge: "badge-good" };
}

// The filter's choices: action prefixes, which the server matches when they
// end in a dot.
export const AUDIT_CATEGORIES: readonly { prefix: string; label: string }[] = [
  { prefix: "", label: "Everything" },
  { prefix: "auth.", label: "Sign-ins" },
  { prefix: "account.", label: "Account security" },
  { prefix: "api_token.", label: "API tokens" },
  { prefix: "user.", label: "Users" },
  { prefix: "invitation.", label: "Invitations" },
  { prefix: "role.", label: "Roles" },
  { prefix: "settings.", label: "Settings" },
  { prefix: "server.", label: "Server" },
  { prefix: "backup.", label: "Backups" },
  { prefix: "backup_settings.", label: "Backup settings" },
  { prefix: "scim.", label: "Directory sync" },
  { prefix: "agent.", label: "Devices" },
  { prefix: "agent_installer.", label: "Enrollment" },
  { prefix: "deployment_token.", label: "Deployment tokens" },
  { prefix: "tag.", label: "Tags" },
  { prefix: "credential.", label: "Stored credentials" },
  { prefix: "local_admin_password.", label: "Local admin passwords" },
  { prefix: "local_admin_policy.", label: "Local admin password policies" },
  { prefix: "update_rule.", label: "Update rules" },
  { prefix: "remote.", label: "Remote sessions" },
  { prefix: "quick_support.", label: "Quick Support" },
  { prefix: "terminal.", label: "Terminals" },
  { prefix: "script.", label: "Script runs" },
  { prefix: "file.", label: "File deliveries" },
  { prefix: "files.", label: "Device files" },
  { prefix: "toolbox.", label: "Toolbox library" },
  { prefix: "alert.", label: "Alerts" },
  { prefix: "alert_rule.", label: "Alert rules" },
  { prefix: "monitor.", label: "Monitors" },
  { prefix: "notification_channel.", label: "Notification channels" },
  { prefix: "help_request.", label: "Help requests" },
  { prefix: "tray_settings.", label: "Tray settings" },
  { prefix: "self_service_item.", label: "Self-service items" },
  { prefix: "report.", label: "Reports" },
  { prefix: "report_schedule.", label: "Report schedules" },
];

const ACTION_LABELS: Record<string, string> = {
  "setup.complete": "Set up the server",
  "auth.sign_in": "Signed in",
  "auth.sign_in_failed": "Failed to sign in",
  "auth.sign_out": "Signed out",
  "account.update": "Changed their name",
  "account.password_change": "Changed their password",
  "account.two_factor_enable": "Turned on two-factor authentication",
  "account.two_factor_disable": "Turned off two-factor authentication",
  "account.recovery_codes_replace": "Replaced their recovery codes",
  "account.passkey_add": "Added a passkey",
  "account.passkey_rename": "Renamed a passkey",
  "account.passkey_remove": "Removed a passkey",
  "account.session_end": "Signed out a session",
  "api_token.create": "Made an API token",
  "api_token.revoke": "Revoked an API token",
  "user.create": "Created a user",
  "user.update": "Changed a user",
  "user.delete": "Deleted a user",
  "user.sign_out": "Signed a user out everywhere",
  "user.two_factor_reset": "Reset a user's two-factor authentication",
  "user.password_reset_create": "Made a password reset link",
  "user.password_reset_request": "Requested a password reset",
  "user.password_reset_complete": "Reset their password",
  "user.sso_link": "Linked an account to its SSO identity",
  "user.sso_unlink": "Unlinked a user's SSO identity",
  "user.provision": "Created an account at first sign-in",
  "invitation.create": "Invited a user",
  "invitation.renew": "Renewed an invitation",
  "invitation.revoke": "Revoked an invitation",
  "invitation.accept": "Accepted an invitation",
  "role.create": "Created a role",
  "role.update": "Changed a role",
  "role.delete": "Deleted a role",
  "settings.update": "Changed settings",
  "settings.agent_rollout_update": "Changed how Agent updates roll out",
  "settings.authentication_update": "Changed the sign-in policy",
  "settings.smtp_update": "Changed email settings",
  "settings.smtp_delete": "Turned off email",
  "settings.sso_update": "Changed single sign-on",
  "settings.sso_delete": "Removed single sign-on",
  "scim.token_create": "Made a SCIM token",
  "scim.token_revoke": "Revoked a SCIM token",
  "scim.group_role_update": "Changed the role a SCIM group grants",
  "scim.user_adopt": "Took over an account through SCIM",
  "scim.user_create": "Created a user through SCIM",
  "scim.user_update": "Changed a user through SCIM",
  "scim.user_delete": "Deleted a user through SCIM",
  "scim.group_create": "Added a SCIM group",
  "scim.group_update": "Changed a SCIM group",
  "scim.group_delete": "Deleted a SCIM group",
  "agent_installer.issue": "Created an Agent installer",
  "agent_installer.redeem": "Enrolled a device",
  "deployment_token.create": "Made a deployment token",
  "deployment_token.revoke": "Revoked a deployment token",
  "deployment_token.redeem": "Enrolled a device with a deployment token",
  "agent.delete": "Deleted a device",
  "agent.rotate_credential": "Rotated a device's credential",
  "agent.move": "Moved a device to another company",
  "agent.wake": "Woke a device",
  "agent.tag": "Changed a device's tags",
  "agent.notes": "Edited a device's notes",
  "custom_field.create": "Created a custom field",
  "custom_field.update": "Changed a custom field",
  "custom_field.delete": "Deleted a custom field",
  "custom_field.reorder": "Reordered the custom fields",
  "custom_field.set": "Changed a custom field's value",
  "custom_field.reveal": "Revealed a secret custom field",
  "recovery_key.reveal": "Revealed a disk recovery key",
  "credential.create": "Added a stored credential",
  "credential.update": "Changed a stored credential",
  "credential.delete": "Deleted a stored credential",
  "credential.fill": "Filled a stored credential into a Windows prompt",
  "local_admin_password.reveal": "Revealed a local admin password",
  "local_admin_password.rotate": "Asked for a new local admin password",
  "local_admin_password.dismiss": "Dismissed the last password of an account no longer managed",
  "local_admin_policy.create": "Created a local admin password policy",
  "local_admin_policy.update": "Changed a local admin password policy",
  "local_admin_policy.delete": "Deleted a local admin password policy",
  "local_admin_policy.reorder": "Reordered the local admin password policies",
  "update.scan": "Had a device look for updates",
  "update.install": "Installed updates on a device",
  "update_rule.create": "Added an update rule",
  "update_rule.update": "Changed an update rule",
  "update_rule.delete": "Deleted an update rule",
  "tag.create": "Created a tag",
  "tag.update": "Changed a tag",
  "tag.delete": "Deleted a tag",
  "company.create": "Created a company",
  "company.rename": "Renamed a company",
  "company.delete": "Deleted a company",
  "remote.handoff_create": "Started connecting to a device",
  "remote.session_create": "Started a remote session",
  "remote.session_close": "Closed a remote session",
  "quick_support.create": "Gave a support code",
  "quick_support.join": "Joined a support session with its code",
  "quick_support.session_answer": "Answered a technician's request to connect",
  "quick_support.elevate": "Allowed administrator access",
  "quick_support.enrollment_offer": "Offered to keep a computer managed",
  "quick_support.enrollment_answer": "Answered the offer to keep the computer managed",
  "quick_support.end": "Ended a support session",
  "terminal.open": "Opened a terminal",
  "terminal.close": "Closed a terminal",
  "script.run": "Ran a script",
  "file.deliver": "Sent a file to a device",
  "files.download": "Downloaded from a device",
  "files.upload": "Uploaded a file to a device",
  "files.create_folder": "Created a folder on a device",
  "files.rename": "Renamed a file on a device",
  "files.move": "Moved files on a device",
  "files.delete": "Deleted files on a device",
  "process.end": "Ended processes on a device",
  "service.start": "Started a service on a device",
  "service.stop": "Stopped a service on a device",
  "service.restart": "Restarted a service on a device",
  "service.set_startup": "Changed how a service starts on a device",
  "toolbox.script_create": "Added a script",
  "toolbox.script_update": "Changed a script",
  "toolbox.script_delete": "Deleted a script",
  "toolbox.file_upload": "Uploaded a file",
  "toolbox.file_update": "Changed a file",
  "toolbox.file_delete": "Deleted a file",
  "alert.acknowledge": "Acknowledged an alert",
  "alert.resolve": "Resolved an alert",
  "alert.remediate": "Tried to fix an alert automatically",
  "monitor.check": "Had a device check its monitors",
  "alert_rule.create": "Created an alert rule",
  "alert_rule.update": "Changed an alert rule",
  "alert_rule.delete": "Deleted an alert rule",
  "notification_channel.create": "Added a notification channel",
  "notification_channel.update": "Changed a notification channel",
  "notification_channel.delete": "Deleted a notification channel",
  "notification_channel.test": "Tested a notification channel",
  "help_request.create": "Asked for help",
  "help_request.cancel": "Took back a help request",
  "help_request.claim": "Claimed a help request",
  "help_request.release": "Put back a help request",
  "help_request.close": "Closed a help request",
  "help_request.screenshot_view": "Looked at a help request's screenshot",
  "tray_settings.update": "Changed what the tray shows",
  "tray_settings.delete": "Gave a company the default tray again",
  "self_service_item.create": "Offered a self-service item",
  "self_service_item.update": "Changed a self-service item",
  "self_service_item.delete": "Withdrew a self-service item",
  "report.generate": "Generated a report",
  "report.delete": "Deleted a report",
  "report_schedule.create": "Created a report schedule",
  "report_schedule.update": "Changed a report schedule",
  "report_schedule.delete": "Deleted a report schedule",
  "server.update": "Changed how the server runs",
  "backup.create": "Backed up the server",
  "backup.fail": "Failed to back up the server",
  "backup.restore": "Restored the server from a backup",
  "backup_settings.update": "Changed the backup settings",
};

// "Signed in", or the action itself for one this website doesn't know.
export function actionLabel(action: string) {
  return ACTION_LABELS[action] ?? action;
}

const SIGN_IN_METHODS: Record<string, string> = {
  password: "with a password",
  passkey: "with a passkey",
  oidc: "with SSO",
};

const SIGN_IN_FAILURES: Record<string, string> = {
  password: "wrong password",
  totp: "wrong authenticator code",
  recovery_code: "wrong recovery code",
  passkey: "passkey not accepted",
  account_disabled: "account disabled",
};

// The action, with how a sign-in happened or why it failed when the event
// says: "Signed in with a passkey", "Failed to sign in: account disabled".
export function eventLabel(event: Pick<AuditEvent, "action" | "metadata">) {
  const label = actionLabel(event.action);
  const { method, reason, source } = event.metadata;
  if (event.action === "auth.sign_in" && typeof method === "string" && SIGN_IN_METHODS[method]) return `${label} ${SIGN_IN_METHODS[method]}`;
  if (event.action === "auth.sign_in_failed" && typeof reason === "string" && SIGN_IN_FAILURES[reason]) return `${label}: ${SIGN_IN_FAILURES[reason]}`;
  if (event.action === "user.provision" && source === "sso") return `${label} with SSO`;
  if ((event.action === "custom_field.set" || event.action === "custom_field.reveal") && typeof event.metadata.label === "string") {
    const cleared = event.action === "custom_field.set" && event.metadata.cleared === true;
    return event.action === "custom_field.reveal" ? `${label}: ${event.metadata.label}` : cleared ? `Cleared “${event.metadata.label}”` : `Set “${event.metadata.label}”`;
  }
  // The volume whose key it was; never the key.
  if (event.action === "recovery_key.reveal" && typeof event.metadata.volume === "string") return `${label}: ${event.metadata.volume}`;
  // Stored credentials: the audit log keeps their name and whether the
  // password changed, never the password.
  if (event.action.startsWith("credential.") && typeof event.metadata.name === "string") {
    const passwordChanged = event.action === "credential.update" && event.metadata.password_changed === true;
    return `${label}: ${event.metadata.name}${passwordChanged ? ", with a new password" : ""}`;
  }
  // A reveal shows the unconfirmed new password too while the device may
  // have either; the audit log keeps which, never a password.
  if (event.action === "local_admin_password.reveal" && event.metadata.in_doubt === true) return `${label}, and its unconfirmed new one`;
  if (event.action === "local_admin_policy.update" && event.metadata.rotates_devices === true) return `${label}, giving its devices new passwords`;
  if (event.action === "update.install" && event.metadata.include_blocked === true) return `${label}, blocked ones too`;
  if ((event.action === "quick_support.session_answer" || event.action === "quick_support.enrollment_answer") && typeof event.metadata.accepted === "boolean") {
    return `${label}: ${event.metadata.accepted ? "accepted" : "refused"}`;
  }
  if (event.action === "quick_support.end" && typeof event.metadata.reason === "string") return `${label}: ${event.metadata.reason}`;
  if (event.action === "agent.tag") {
    const names = (value: unknown) => (Array.isArray(value) ? value.filter((name): name is string => typeof name === "string") : []);
    const parts = [
      names(event.metadata.added).length ? `added ${names(event.metadata.added).join(", ")}` : "",
      names(event.metadata.removed).length ? `removed ${names(event.metadata.removed).join(", ")}` : "",
    ].filter(Boolean);
    return parts.length ? `${label}: ${parts.join("; ")}` : label;
  }
  // The audit log keeps the notes' length, never their text.
  if (event.action === "agent.notes" && typeof event.metadata.length === "number") {
    return event.metadata.length === 0 ? `${label}: cleared them` : `${label}: ${event.metadata.length.toLocaleString()} characters`;
  }
  return label;
}

const TARGET_LABELS: Record<string, string> = {
  user: "User",
  role: "Role",
  invitation: "Invitation",
  agent: "Device",
  agent_installer: "Installer",
  deployment_token: "Deployment token",
  quick_support: "Support session",
  company: "Company",
  tag: "Tag",
  custom_field: "Custom field",
  local_admin_policy: "Local admin password policy",
  update_rule: "Update rule",
  toolbox_script: "Script",
  toolbox_file: "File",
  scim_group: "SCIM group",
  scim_token: "SCIM token",
  api_token: "API token",
  settings: "Settings",
  alert: "Alert",
  alert_rule: "Alert rule",
  notification_channel: "Notification channel",
  help_request: "Help request",
  tray_settings: "Tray settings",
  self_service_item: "Self-service item",
  report: "Report",
  report_schedule: "Report schedule",
  backup: "Backup",
};

// `deviceNames` names devices still in the inventory, rather than their IDs.
export function targetLabel(event: Pick<AuditEvent, "actor_user_id" | "target_type" | "target_id" | "metadata"> & Partial<Pick<AuditEvent, "action">>, deviceNames?: { get(id: string): string | undefined }) {
  const kind = TARGET_LABELS[event.target_type] ?? event.target_type;
  if (event.target_type === "settings") return kind;
  // A stored credential's events are on its device or company, and their
  // `name` is the credential's; `owner_name` names the device or company it
  // belongs to (a fill's is on the device it filled, with no `owner_name`).
  if (event.action?.startsWith("credential.")) {
    const { owner_name: ownerName } = event.metadata;
    const detail = (event.target_type === "agent" && deviceNames?.get(event.target_id))
      || (event.action !== "credential.fill" && typeof ownerName === "string" && ownerName)
      || event.target_id;
    return `${kind}: ${detail}`;
  }
  if (event.action === "local_admin_policy.reorder") return "Local admin password policies";
  // Sign-ins and account changes name the user who acted.
  if (event.target_type === "user" && event.target_id === event.actor_user_id) return "Own account";
  const { name, email, display_name: displayName } = event.metadata;
  const detail = typeof name === "string" ? name
    : typeof email === "string" ? email
    : typeof displayName === "string" ? displayName
    : (event.target_type === "agent" && deviceNames?.get(event.target_id))
      || (event.target_type === "agent" && typeof event.metadata.device_name === "string" && event.metadata.device_name)
      || event.target_id;
  return `${kind}: ${detail}`;
}
