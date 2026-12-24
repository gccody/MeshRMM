-- The MeshRMM schema for SQLite. migrations/postgres holds the same schema for
-- PostgreSQL; every change must be made to both (tests/schema_parity.rs checks
-- that they define the same tables and columns).
--
-- Conventions shared by both backends:
-- * Times are Unix milliseconds in 64-bit integers.
-- * Identifiers are text (UUIDs or 64-character hex token hashes).
-- * Booleans are BOOLEAN in PostgreSQL and 0/1 integers here.
-- * One install serves one company, so no table has a tenant column.

-- Instance-wide settings and remote-session policy. Exactly one row.
CREATE TABLE settings (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  instance_name TEXT NOT NULL DEFAULT 'MeshRMM' CHECK (length(instance_name) BETWEEN 1 AND 120),
  dashboard_idle_timeout_minutes INTEGER NOT NULL DEFAULT 240
    CHECK (dashboard_idle_timeout_minutes BETWEEN 5 AND 1440),
  blackout_message TEXT NOT NULL DEFAULT 'This machine is under maintenance by {user_name}.',
  display_border INTEGER NOT NULL DEFAULT 1 CHECK (display_border IN (0, 1)),
  prevent_idle_lock INTEGER NOT NULL DEFAULT 1 CHECK (prevent_idle_lock IN (0, 1)),
  allow_idle_override INTEGER NOT NULL DEFAULT 1 CHECK (allow_idle_override IN (0, 1)),
  session_banner INTEGER NOT NULL DEFAULT 1 CHECK (session_banner IN (0, 1)),
  connection_notification INTEGER NOT NULL DEFAULT 1 CHECK (connection_notification IN (0, 1)),
  background_connection_notification INTEGER NOT NULL DEFAULT 0
    CHECK (background_connection_notification IN (0, 1)),
  connection_notification_message TEXT NOT NULL DEFAULT '{user_name} has connected to this computer.',
  idle_disconnect_minutes INTEGER CHECK (idle_disconnect_minutes IS NULL OR idle_disconnect_minutes > 0),
  allow_idle_disconnect_override INTEGER NOT NULL DEFAULT 1
    CHECK (allow_idle_disconnect_override IN (0, 1)),
  clear_clipboard_on_close INTEGER NOT NULL DEFAULT 1 CHECK (clear_clipboard_on_close IN (0, 1)),
  allow_clear_clipboard_override INTEGER NOT NULL DEFAULT 1
    CHECK (allow_clear_clipboard_override IN (0, 1)),
  connection_approval INTEGER NOT NULL DEFAULT 0 CHECK (connection_approval IN (0, 1)),
  connection_approval_message TEXT NOT NULL DEFAULT '{user_name} would like to connect.',
  connection_approval_timeout_seconds INTEGER NOT NULL DEFAULT 30
    CHECK (connection_approval_timeout_seconds BETWEEN 5 AND 300),
  connection_approval_lock_idle_seconds INTEGER NOT NULL DEFAULT 60
    CHECK (connection_approval_lock_idle_seconds BETWEEN 0 AND 3600),
  -- Whether a connection nobody answers is refused rather than accepted.
  connection_approval_refuse_unanswered INTEGER NOT NULL DEFAULT 0
    CHECK (connection_approval_refuse_unanswered IN (0, 1)),
  -- Technicians may fill stored credentials into Windows sign-in and UAC
  -- prompts in remote sessions (docs/credential-passthrough.md).
  credential_passthrough INTEGER NOT NULL DEFAULT 0 CHECK (credential_passthrough IN (0, 1)),
  -- Technicians may help computers that aren't enrolled, through a page and
  -- endpoints open to anyone (docs/quick-support.md).
  quick_support INTEGER NOT NULL DEFAULT 0 CHECK (quick_support IN (0, 1)),
  require_two_factor INTEGER NOT NULL DEFAULT 0 CHECK (require_two_factor IN (0, 1)),
  password_min_length INTEGER NOT NULL DEFAULT 12 CHECK (password_min_length BETWEEN 8 AND 128),
  session_lifetime_hours INTEGER NOT NULL DEFAULT 720 CHECK (session_lifetime_hours BETWEEN 1 AND 8760),
  -- How often online devices scan for operating system updates; 0 leaves
  -- scans to users and policies.
  update_scan_interval_hours INTEGER NOT NULL DEFAULT 24
    CHECK (update_scan_interval_hours BETWEEN 0 AND 168),
  -- Remote terminals with no input for this long are closed.
  terminal_idle_timeout_minutes INTEGER NOT NULL DEFAULT 30
    CHECK (terminal_idle_timeout_minutes BETWEEN 5 AND 480),
  -- The largest file the file browser downloads or uploads, in MiB.
  file_transfer_limit_mb INTEGER NOT NULL DEFAULT 4096
    CHECK (file_transfer_limit_mb BETWEEN 1 AND 1048576),
  -- Personal API tokens work, and how long a new one may last (NULL: no
  -- limit, so tokens may never expire).
  api_tokens_enabled INTEGER NOT NULL DEFAULT 1 CHECK (api_tokens_enabled IN (0, 1)),
  api_token_max_lifetime_days INTEGER DEFAULT 365
    CHECK (api_token_max_lifetime_days IS NULL OR api_token_max_lifetime_days BETWEEN 1 AND 3650),
  -- How new Agent releases reach devices (see agent_rollout.rs): 'everyone'
  -- offers each release to every device at once; 'staged' offers it to the
  -- devices whose rollout_bucket is below agent_rollout_percent, unless
  -- paused, and an administrator raises the percentage.
  agent_rollout_mode TEXT NOT NULL DEFAULT 'everyone' CHECK (agent_rollout_mode IN ('everyone', 'staged')),
  -- Where each new release starts in staged mode.
  agent_rollout_first_percent INTEGER NOT NULL DEFAULT 10
    CHECK (agent_rollout_first_percent BETWEEN 1 AND 100),
  -- The release the stage belongs to. A server that ships another release
  -- starts it again at the first percentage, not paused, when it starts.
  agent_rollout_version TEXT,
  agent_rollout_percent INTEGER NOT NULL DEFAULT 10 CHECK (agent_rollout_percent BETWEEN 1 AND 100),
  agent_rollout_paused INTEGER NOT NULL DEFAULT 0 CHECK (agent_rollout_paused IN (0, 1)),
  smtp_host TEXT,
  smtp_port INTEGER CHECK (smtp_port IS NULL OR smtp_port BETWEEN 1 AND 65535),
  smtp_security TEXT NOT NULL DEFAULT 'starttls' CHECK (smtp_security IN ('starttls', 'tls', 'none')),
  smtp_username TEXT,
  smtp_password_encrypted BLOB,
  smtp_from TEXT,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT
);

INSERT INTO settings (id, updated_at) VALUES (1, 0);

CREATE TABLE users (
  id TEXT NOT NULL PRIMARY KEY,
  -- Stored lowercased, so uniqueness ignores case.
  email TEXT NOT NULL UNIQUE CHECK (length(email) BETWEEN 3 AND 254),
  display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 120),
  -- Argon2id PHC string; NULL for accounts that only sign in through SSO.
  password_hash TEXT,
  password_changed_at INTEGER,
  disabled INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
  oidc_subject TEXT UNIQUE,
  scim_external_id TEXT UNIQUE,
  -- SCIM created or changed the account, so the identity provider manages it.
  scim_managed INTEGER NOT NULL DEFAULT 0 CHECK (scim_managed IN (0, 1)),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  last_sign_in_at INTEGER
);

-- SCIM lists users in the order they were created.
CREATE INDEX idx_users_created ON users (created_at, id);

CREATE TABLE user_totp (
  user_id TEXT NOT NULL PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
  -- Encrypted with the instance key.
  secret_encrypted BLOB NOT NULL,
  -- NULL until the user proves the authenticator works.
  confirmed_at INTEGER,
  -- The last accepted time step, so a code cannot be replayed.
  last_used_step INTEGER,
  created_at INTEGER NOT NULL
);

CREATE TABLE user_recovery_codes (
  id TEXT NOT NULL PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  code_hash TEXT NOT NULL CHECK (length(code_hash) = 64),
  used_at INTEGER,
  created_at INTEGER NOT NULL
);

CREATE INDEX idx_user_recovery_codes_user ON user_recovery_codes (user_id);

CREATE TABLE user_passkeys (
  id TEXT NOT NULL PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  credential_id BLOB NOT NULL UNIQUE,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
  -- The serialized WebAuthn credential, including its signature counter.
  passkey_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER
);

CREATE INDEX idx_user_passkeys_user ON user_passkeys (user_id);

CREATE TABLE user_sessions (
  id TEXT NOT NULL PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  auth_method TEXT NOT NULL CHECK (auth_method IN ('password', 'passkey', 'oidc')),
  created_at INTEGER NOT NULL,
  last_seen_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  -- When the user last completed a second factor or passkey, for step-up checks.
  verified_at INTEGER,
  ip TEXT,
  user_agent TEXT
);

CREATE INDEX idx_user_sessions_user ON user_sessions (user_id);
CREATE INDEX idx_user_sessions_expiry ON user_sessions (expires_at);

CREATE TABLE roles (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 80),
  description TEXT NOT NULL DEFAULT '' CHECK (length(description) <= 500),
  -- 'administrator' or 'technician' for the two roles every install starts with.
  builtin TEXT UNIQUE CHECK (builtin IS NULL OR builtin IN ('administrator', 'technician')),
  -- 1 when the role's permissions reach every company's devices, and
  -- devices in no company; 0 when they reach only the companies in
  -- role_companies. The Administrator role always reaches every company.
  all_companies INTEGER NOT NULL DEFAULT 1 CHECK (all_companies IN (0, 1)),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  CHECK (all_companies = 1 OR builtin IS NOT 'administrator')
);

CREATE TABLE role_permissions (
  role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
  permission TEXT NOT NULL,
  PRIMARY KEY (role_id, permission)
);

-- Every install starts with these two roles. The Administrator holds every
-- permission implicitly, so it has no role_permissions rows; the Technician
-- is an editable default.
INSERT INTO roles (id, name, description, builtin, created_at, updated_at) VALUES
  ('administrator', 'Administrator', 'Every permission, including users, roles and settings.', 'administrator', 0, 0),
  ('technician', 'Technician', 'Enrolls, connects to and wakes devices, tags devices, keeps their notes and puts them in maintenance, opens terminals, browses and manages their files, runs toolbox scripts and files, installs updates, deploys and updates applications, and responds to alerts and help requests.', 'technician', 0, 0);

INSERT INTO role_permissions (role_id, permission) VALUES
  ('technician', 'devices.view'),
  ('technician', 'devices.enroll'),
  ('technician', 'devices.wake'),
  ('technician', 'devices.edit'),
  ('technician', 'devices.maintenance'),
  ('technician', 'sessions.connect'),
  ('technician', 'sessions.control'),
  ('technician', 'sessions.clipboard_to_device'),
  ('technician', 'sessions.clipboard_from_device'),
  ('technician', 'sessions.files_to_device'),
  ('technician', 'sessions.files_from_device'),
  ('technician', 'sessions.connect_background'),
  ('technician', 'sessions.quick_support'),
  ('technician', 'terminal.connect'),
  ('technician', 'terminal.connect_system'),
  ('technician', 'files.browse'),
  ('technician', 'files.manage'),
  ('technician', 'files.system'),
  ('technician', 'tools.processes.view'),
  ('technician', 'tools.processes.manage'),
  ('technician', 'tools.services.view'),
  ('technician', 'tools.services.manage'),
  ('technician', 'tools.registry.view'),
  ('technician', 'tools.registry.manage'),
  ('technician', 'scripts.run'),
  ('technician', 'files.deliver'),
  ('technician', 'help_requests.view'),
  ('technician', 'help_requests.respond'),
  ('technician', 'help_requests.screenshots'),
  ('technician', 'alerts.view'),
  ('technician', 'alerts.respond'),
  ('technician', 'updates.view'),
  ('technician', 'updates.install'),
  ('technician', 'applications.view'),
  ('technician', 'applications.deploy');

CREATE TABLE user_roles (
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
  PRIMARY KEY (user_id, role_id)
);

CREATE INDEX idx_user_roles_role ON user_roles (role_id);

CREATE TABLE invitations (
  id TEXT NOT NULL PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  email TEXT NOT NULL CHECK (length(email) BETWEEN 3 AND 254),
  created_by_user_id TEXT,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  accepted_at INTEGER,
  revoked_at INTEGER
);

CREATE INDEX idx_invitations_expiry ON invitations (expires_at);

CREATE TABLE invitation_roles (
  invitation_id TEXT NOT NULL REFERENCES invitations (id) ON DELETE CASCADE,
  role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
  PRIMARY KEY (invitation_id, role_id)
);

CREATE TABLE password_resets (
  id TEXT NOT NULL PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  -- NULL when the user asked for the reset; otherwise the administrator.
  created_by_user_id TEXT,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  used_at INTEGER
);

CREATE INDEX idx_password_resets_expiry ON password_resets (expires_at);

-- The OIDC identity provider. At most one row.
CREATE TABLE oidc_provider (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 80),
  issuer_url TEXT NOT NULL,
  client_id TEXT NOT NULL,
  client_secret_encrypted BLOB,
  scopes TEXT NOT NULL DEFAULT 'openid email profile',
  -- Create an account on first sign-in for users the IdP vouches for.
  auto_provision INTEGER NOT NULL DEFAULT 0 CHECK (auto_provision IN (0, 1)),
  default_role_id TEXT REFERENCES roles (id) ON DELETE SET NULL,
  -- Link or create accounts by email only when the provider says the address
  -- is verified. Without that, whoever controls the provider's email claim
  -- could take over the matching account.
  require_verified_email INTEGER NOT NULL DEFAULT 1 CHECK (require_verified_email IN (0, 1)),
  -- The claim listing the user's groups; oidc_group_roles maps them to roles.
  groups_claim TEXT,
  updated_at INTEGER NOT NULL
);

-- Members of an SSO group (named in the groups claim) hold these roles.
CREATE TABLE oidc_group_roles (
  group_name TEXT NOT NULL CHECK (length(group_name) BETWEEN 1 AND 256),
  role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
  PRIMARY KEY (group_name, role_id)
);

-- The groups the user's last SSO sign-in reported.
CREATE TABLE user_oidc_groups (
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  group_name TEXT NOT NULL,
  PRIMARY KEY (user_id, group_name)
);

CREATE INDEX idx_user_oidc_groups_group ON user_oidc_groups (group_name);

CREATE TABLE scim_tokens (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  created_by_user_id TEXT,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER,
  revoked_at INTEGER
);

-- Personal API tokens: bearer credentials a user makes for scripts and
-- integrations. A token acts as its user, limited to its permissions.
CREATE TABLE api_tokens (
  id TEXT NOT NULL PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  -- A JSON array of the permissions the token is limited to; NULL for all
  -- of its user's.
  permissions_json TEXT,
  created_at INTEGER NOT NULL,
  -- NULL never expires.
  expires_at INTEGER,
  last_used_at INTEGER,
  last_used_ip TEXT
);

CREATE INDEX idx_api_tokens_user ON api_tokens (user_id);
CREATE INDEX idx_api_tokens_expiry ON api_tokens (expires_at);

CREATE TABLE scim_groups (
  id TEXT NOT NULL PRIMARY KEY,
  display_name TEXT NOT NULL UNIQUE CHECK (length(display_name) BETWEEN 1 AND 256),
  -- display_name lowercased by the server, which SCIM filters compare it by.
  display_name_key TEXT NOT NULL,
  external_id TEXT UNIQUE,
  -- Members of the group hold this role while they stay in it.
  role_id TEXT REFERENCES roles (id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE INDEX idx_scim_groups_display_name_key ON scim_groups (display_name_key);

CREATE TABLE scim_group_members (
  group_id TEXT NOT NULL REFERENCES scim_groups (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  PRIMARY KEY (group_id, user_id)
);

CREATE INDEX idx_scim_group_members_user ON scim_group_members (user_id);

-- The roles each user holds: assigned to them, or through an identity
-- provider's group (a SCIM group, or a group in the SSO groups claim).
CREATE VIEW effective_user_roles AS
  SELECT user_id, role_id FROM user_roles
  UNION
  SELECT m.user_id, g.role_id
    FROM scim_group_members AS m JOIN scim_groups AS g ON g.id = m.group_id
    WHERE g.role_id IS NOT NULL
  UNION
  SELECT u.user_id, r.role_id
    FROM user_oidc_groups AS u JOIN oidc_group_roles AS r ON r.group_name = u.group_name;

CREATE TABLE audit_events (
  id TEXT NOT NULL PRIMARY KEY,
  -- NULL when the server, SCIM, or an unauthenticated request acted.
  actor_user_id TEXT,
  actor_label TEXT NOT NULL,
  action TEXT NOT NULL,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  metadata_json TEXT NOT NULL DEFAULT '{}',
  ip TEXT,
  -- The personal API token the user acted with, if any. The name is kept so
  -- the event stays readable after the token is revoked.
  api_token_id TEXT,
  api_token_name TEXT,
  created_at INTEGER NOT NULL,
  -- The event's place in the exports, counted from 1 without gaps. NULL until
  -- the exporter numbers it, which it does only once the event is committed:
  -- transactions don't commit in the order of their events' IDs, so a
  -- position among the IDs would skip those that commit late.
  sequence INTEGER
);

CREATE INDEX idx_audit_events_created ON audit_events (created_at);
CREATE INDEX idx_audit_events_actor ON audit_events (actor_user_id, created_at);
CREATE INDEX idx_audit_events_sequence ON audit_events (sequence, created_at, id);

-- How far each output of the audit log (audit_export in server.toml) has got.
-- Audit events are never purged. Anything that starts to must keep those an
-- output has yet to deliver.
CREATE TABLE audit_exports (
  -- The output's name in server.toml.
  name TEXT NOT NULL PRIMARY KEY,
  -- The sequence of the last event it delivered.
  sequence INTEGER NOT NULL,
  delivered_at INTEGER NOT NULL
);

-- The companies devices are sorted into, such as an MSP's customers.
CREATE TABLE companies (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 120),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

-- The companies a role limited to some companies (all_companies = 0)
-- reaches. A deleted company leaves the roles that reached it.
CREATE TABLE role_companies (
  role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (role_id, company_id)
);

CREATE INDEX idx_role_companies_company ON role_companies (company_id);

CREATE TABLE agents (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
  -- The operating system the Agent reported when it enrolled.
  platform TEXT NOT NULL CHECK (platform IN ('windows', 'macos', 'linux')),
  auth_token_hash TEXT NOT NULL CHECK (length(auth_token_hash) = 64),
  -- A rotated credential the Agent has not used yet; using it promotes it.
  pending_auth_token_hash TEXT CHECK (pending_auth_token_hash IS NULL OR length(pending_auth_token_hash) = 64),
  -- The same credential encrypted with the instance key, so it can be sent
  -- again until the Agent uses it. Cleared with the hash.
  pending_auth_token_encrypted BLOB,
  created_by_user_id TEXT,
  -- NULL while the device belongs to no company.
  company_id TEXT REFERENCES companies (id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  deletion_requested_at INTEGER,
  -- The device's place in a staged Agent rollout, 0 to 99, from a hash of
  -- its ID (agent_rollout::bucket). Enrollment sets it.
  rollout_bucket INTEGER NOT NULL DEFAULT 0 CHECK (rollout_bucket BETWEEN 0 AND 99),
  -- The Agent version the device reported at its last update check.
  agent_version TEXT
);

CREATE INDEX idx_agents_name ON agents (name);
CREATE INDEX idx_agents_company ON agents (company_id);

-- Free-form labels for grouping devices besides their company. Names are
-- unique ignoring case, which the server checks.
CREATE TABLE tags (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 60),
  color TEXT NOT NULL CHECK (color IN ('gray', 'red', 'orange', 'amber', 'green', 'teal', 'blue', 'purple', 'pink')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE device_tags (
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (device_id, tag_id)
);

CREATE INDEX idx_device_tags_tag ON device_tags (tag_id);

-- Each version of each device's notes; the highest revision is the current
-- one. Saving inserts revision + 1, so of two edits of the same version
-- only the first is saved. Older versions past the last 20 are deleted.
CREATE TABLE device_notes (
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  revision INTEGER NOT NULL CHECK (revision > 0),
  body TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT,
  PRIMARY KEY (device_id, revision)
);

-- Custom fields an administrator defines for devices, companies or both,
-- such as "Contract tier" or "Backup vendor" (see docs/custom-fields.md).
-- A field's key and type never change once it is made.
CREATE TABLE custom_fields (
  id TEXT NOT NULL PRIMARY KEY,
  -- The stable slug scripts and the API know the field by.
  field_key TEXT NOT NULL UNIQUE CHECK (length(field_key) BETWEEN 1 AND 64),
  label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 80),
  description TEXT NOT NULL DEFAULT '' CHECK (length(description) <= 500),
  field_type TEXT NOT NULL CHECK (field_type IN ('text', 'multiline', 'number', 'checkbox', 'date', 'dropdown', 'multi_select', 'url', 'secret')),
  -- A dropdown's or multi-select's options, as a JSON array of strings.
  options TEXT NOT NULL DEFAULT '[]',
  applies_to_devices INTEGER NOT NULL CHECK (applies_to_devices IN (0, 1)),
  applies_to_companies INTEGER NOT NULL CHECK (applies_to_companies IN (0, 1)),
  -- Fields are shown in this order, lowest first.
  position INTEGER NOT NULL,
  -- What toolbox scripts may do with the field: 'none', 'read' or 'read_write'.
  script_access TEXT NOT NULL CHECK (script_access IN ('none', 'read', 'read_write')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  CHECK (applies_to_devices = 1 OR applies_to_companies = 1)
);

-- Devices' and companies' values of custom fields. A value is text in the
-- field type's canonical form (see custom_fields::FieldType); a secret
-- field's is in value_encrypted instead, sealed with the instance key.
-- A change records the user who made it, or the script run that did.
CREATE TABLE device_field_values (
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  field_id TEXT NOT NULL REFERENCES custom_fields (id) ON DELETE CASCADE,
  value TEXT,
  value_encrypted BLOB,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT,
  -- The run whose script set it, and the script's name, kept after the
  -- run is purged.
  updated_by_run_id TEXT,
  updated_by_script TEXT,
  PRIMARY KEY (device_id, field_id),
  CHECK ((value IS NULL) <> (value_encrypted IS NULL))
);

CREATE INDEX idx_device_field_values_field ON device_field_values (field_id);

CREATE TABLE company_field_values (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  field_id TEXT NOT NULL REFERENCES custom_fields (id) ON DELETE CASCADE,
  value TEXT,
  value_encrypted BLOB,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT,
  updated_by_run_id TEXT,
  updated_by_script TEXT,
  PRIMARY KEY (company_id, field_id),
  CHECK ((value IS NULL) <> (value_encrypted IS NULL))
);

CREATE INDEX idx_company_field_values_field ON company_field_values (field_id);

-- Usernames and passwords technicians fill into Windows sign-in and UAC
-- prompts in remote sessions without seeing the passwords
-- (docs/credential-passthrough.md). Each is a company's, offered on all of
-- its devices, or one device's own.
CREATE TABLE stored_credentials (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  device_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
  -- The name in lowercase, unique among its owner's credentials.
  name_key TEXT NOT NULL,
  username TEXT NOT NULL,
  -- AES-256-GCM with the instance key, bound to the credential's ID
  -- (credential:<id>).
  password_encrypted BLOB NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT REFERENCES users (id) ON DELETE SET NULL,
  CHECK ((company_id IS NULL) <> (device_id IS NULL))
);

CREATE UNIQUE INDEX idx_stored_credentials_company_name ON stored_credentials (company_id, name_key);
CREATE UNIQUE INDEX idx_stored_credentials_device_name ON stored_credentials (device_id, name_key);

-- Each device's latest security posture (docs/security-posture.md), as its
-- Agent last reported it, without the recovery keys, which have a table of
-- their own.
CREATE TABLE device_security (
  device_id TEXT NOT NULL PRIMARY KEY REFERENCES agents (id) ON DELETE CASCADE,
  -- When the Agent checked, by the device's clock, and when the server
  -- received it, by its own: the posture has been this since then.
  collected_at INTEGER NOT NULL,
  received_at INTEGER NOT NULL,
  -- SHA-256 of the posture as received, recovery keys included and the time
  -- it was checked left out, so a report that changed nothing writes nothing.
  hash TEXT NOT NULL CHECK (length(hash) = 64),
  -- What the security page filters and counts by; NULL where the Agent
  -- couldn't tell.
  antivirus TEXT CHECK (antivirus IN ('protected', 'unprotected')),
  -- The oldest definitions of the antivirus products that protect it.
  definitions_updated_at INTEGER,
  firewall TEXT CHECK (firewall IN ('on', 'off')),
  encryption TEXT CHECK (encryption IN ('encrypted', 'unencrypted')),
  secure_boot INTEGER CHECK (secure_boot IN (0, 1)),
  details TEXT NOT NULL
);

CREATE INDEX idx_device_security_antivirus ON device_security (antivirus);
CREATE INDEX idx_device_security_firewall ON device_security (firewall);
CREATE INDEX idx_device_security_encryption ON device_security (encryption);

-- The recovery keys devices reported, such as BitLocker recovery passwords.
-- A key the device no longer reports is kept, with when it stopped, since a
-- backup of the volume may still need it.
CREATE TABLE device_recovery_keys (
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  -- The key's own ID, such as its BitLocker protector GUID, or that of the
  -- LUKS recovery key the Agent made and escrowed.
  key_id TEXT NOT NULL,
  volume TEXT NOT NULL,
  -- AES-256-GCM with the instance key, bound to the device and the key's ID
  -- (recovery-key:<device_id>:<key_id>).
  key_encrypted BLOB NOT NULL,
  first_reported_at INTEGER NOT NULL,
  -- When the device stopped reporting it; NULL while it does.
  removed_at INTEGER,
  PRIMARY KEY (device_id, key_id)
);

-- Local administrator password policies (docs/local-admin-passwords.md):
-- which devices have a managed local administrator account, and how its
-- password is made and rotated. A device covered by several takes the
-- enabled one first in position order.
CREATE TABLE local_admin_policies (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 120),
  position INTEGER NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  -- Every device, the companies in local_admin_policy_companies, or the
  -- devices with any or all (tag_match) of the tags in
  -- local_admin_policy_tags. Resolved each time it is used.
  target TEXT NOT NULL CHECK (target IN ('companies', 'tags', 'all')),
  tag_match TEXT NOT NULL DEFAULT 'any' CHECK (tag_match IN ('any', 'all')),
  -- NULL: Windows's built-in Administrator (RID 500), whatever its name.
  windows_account TEXT,
  -- NULL: the policy manages no macOS or Linux account.
  unix_account TEXT,
  -- Create a missing account as an administrator; enable a disabled one.
  create_account INTEGER NOT NULL CHECK (create_account IN (0, 1)),
  enable_account INTEGER NOT NULL CHECK (enable_account IN (0, 1)),
  password_length INTEGER NOT NULL CHECK (password_length BETWEEN 14 AND 64),
  character_set TEXT NOT NULL CHECK (character_set IN ('complex', 'alphanumeric', 'readable')),
  rotation_days INTEGER NOT NULL CHECK (rotation_days BETWEEN 1 AND 365),
  -- Rotate this long after a reveal or a fill; NULL not to.
  rotate_after_reveal_hours INTEGER CHECK (rotate_after_reveal_hours IS NULL OR rotate_after_reveal_hours BETWEEN 1 AND 168),
  -- Bumped when what it sets on devices changes (the accounts, creating,
  -- enabling, the password's length or characters), which rotates the
  -- devices it covers.
  revision INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT REFERENCES users (id) ON DELETE SET NULL
);

CREATE TABLE local_admin_policy_companies (
  policy_id TEXT NOT NULL REFERENCES local_admin_policies (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (policy_id, company_id)
);

CREATE TABLE local_admin_policy_tags (
  policy_id TEXT NOT NULL REFERENCES local_admin_policies (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  PRIMARY KEY (policy_id, tag_id)
);

-- Each device's managed local administrator password: the one confirmed in
-- force, and one sent to the Agent and not yet confirmed. Both are
-- AES-256-GCM with the instance key, bound to the device and the rotation
-- that made them (local-admin-password:<device id>:<rotation id>). While
-- pending_state is 'unknown' the Agent may have set the pending password,
-- so both are kept until it confirms one.
CREATE TABLE local_admin_devices (
  device_id TEXT NOT NULL PRIMARY KEY REFERENCES agents (id) ON DELETE CASCADE,
  -- The account's name on the device, as its Agent reported it.
  account TEXT,
  -- Whether that is Windows's built-in Administrator, which is the same
  -- account whatever it is renamed to.
  builtin INTEGER CHECK (builtin IS NULL OR builtin IN (0, 1)),
  password_encrypted BLOB,
  password_rotation_id TEXT,
  password_set_at INTEGER,
  -- The policy and its revision the password was set under.
  policy_id TEXT,
  policy_revision INTEGER,
  pending_rotation_id TEXT,
  pending_password_encrypted BLOB,
  -- 'sent': sent and not answered yet. 'unknown': an attempt was never
  -- answered, so the password may be in force; a failure no longer
  -- discards it, and the same password is sent again.
  pending_state TEXT CHECK (pending_state IS NULL OR pending_state IN ('sent', 'unknown')),
  pending_sent_at INTEGER,
  -- What was asked, so it can be asked again whatever the policies become:
  -- the account (NULL for Windows's built-in Administrator), creating and
  -- enabling it, and the policy and revision it was made under.
  pending_account TEXT,
  pending_create INTEGER CHECK (pending_create IS NULL OR pending_create IN (0, 1)),
  pending_enable INTEGER CHECK (pending_enable IS NULL OR pending_enable IN (0, 1)),
  pending_policy_id TEXT,
  pending_policy_revision INTEGER,
  -- Whether a reveal or fill showed it, so it is rotated after confirming.
  pending_revealed INTEGER CHECK (pending_revealed IS NULL OR pending_revealed IN (0, 1)),
  -- A rotation someone asked for, not yet sent.
  requested_at INTEGER,
  requested_by_user_id TEXT REFERENCES users (id) ON DELETE SET NULL,
  -- When a reveal or a fill asked for a rotation after it.
  rotate_after_reveal_at INTEGER,
  -- Attempts in a row that failed or were never answered, and when to try
  -- again.
  failures INTEGER NOT NULL DEFAULT 0,
  retry_at INTEGER,
  last_error TEXT,
  updated_at INTEGER NOT NULL
);

-- Each rotation: when, why and how it ended. Never a password.
CREATE TABLE local_admin_rotations (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  reason TEXT NOT NULL CHECK (reason IN ('initial', 'schedule', 'manual', 'after_reveal', 'policy_change')),
  requested_by_user_id TEXT REFERENCES users (id) ON DELETE SET NULL,
  policy_id TEXT,
  -- The account asked for (NULL for Windows's built-in Administrator),
  -- then the name the Agent reported.
  account TEXT,
  outcome TEXT NOT NULL CHECK (outcome IN ('sent', 'unknown', 'set', 'failed')),
  error TEXT,
  attempts INTEGER NOT NULL,
  started_at INTEGER NOT NULL,
  finished_at INTEGER
);

CREATE INDEX idx_local_admin_rotations_device ON local_admin_rotations (device_id, started_at);

-- The last password of each account a device's policy managed before another:
-- it stays in force there, since nothing changes it any more. Kept until the
-- account is managed again or someone dismisses it.
CREATE TABLE local_admin_former_accounts (
  -- The rotation that set it, which its encryption is bound to.
  rotation_id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  account TEXT NOT NULL,
  builtin INTEGER NOT NULL CHECK (builtin IN (0, 1)),
  password_encrypted BLOB NOT NULL,
  password_set_at INTEGER NOT NULL,
  -- When another account's password took its place.
  replaced_at INTEGER NOT NULL
);

CREATE INDEX idx_local_admin_former_accounts_device ON local_admin_former_accounts (device_id, replaced_at);

-- Each device's resource usage, one row per minute its Agent reported in.
-- Rates and loads are averages over the minute's samples; storage is the
-- minute's last sample, summed across the device's volumes.
CREATE TABLE device_metrics (
  device_id TEXT NOT NULL,
  -- The minute's start, in Unix milliseconds.
  minute INTEGER NOT NULL,
  -- The milliseconds its readings cover, which weight its averages.
  covered_ms INTEGER NOT NULL CHECK (covered_ms > 0),
  cpu_percent REAL NOT NULL,
  cpu_percent_max REAL NOT NULL,
  memory_used_bytes INTEGER NOT NULL,
  memory_total_bytes INTEGER NOT NULL,
  network_received_bytes_per_second INTEGER NOT NULL,
  network_sent_bytes_per_second INTEGER NOT NULL,
  storage_used_bytes INTEGER NOT NULL,
  storage_total_bytes INTEGER NOT NULL,
  PRIMARY KEY (device_id, minute)
);

CREATE INDEX idx_device_metrics_minute ON device_metrics (minute);

-- The latest hardware and software snapshot each device's Agent sent. What
-- the website and the API search on are columns; the rest of the snapshot,
-- except its applications, is the Agent's JSON in `details`.
CREATE TABLE device_system_info (
  device_id TEXT NOT NULL PRIMARY KEY,
  -- When the Agent collected it, by the device's clock, and when the server
  -- received it, by its own.
  collected_at INTEGER NOT NULL,
  received_at INTEGER NOT NULL,
  -- The address the Agent's control connection last came from.
  public_ip TEXT,
  os_id TEXT NOT NULL,
  os_name TEXT NOT NULL,
  os_version TEXT NOT NULL,
  os_build TEXT,
  architecture TEXT NOT NULL,
  manufacturer TEXT,
  model TEXT,
  serial_number TEXT,
  hostname TEXT NOT NULL,
  -- Identifies the applications list (meshrmm_protocol_types::applications_hash),
  -- so an unchanged one isn't rewritten or sent. NULL for none: a snapshot
  -- that named a list the server didn't hold.
  applications_hash TEXT,
  -- How many rows the device has in device_applications, written with them,
  -- so a page of devices shows its count without grouping every list.
  application_count INTEGER NOT NULL,
  details TEXT NOT NULL
);

-- The IP addresses on each device's network adapters, from its snapshot.
CREATE TABLE device_ip_addresses (
  device_id TEXT NOT NULL,
  adapter TEXT NOT NULL,
  address TEXT NOT NULL,
  prefix_length INTEGER NOT NULL CHECK (prefix_length BETWEEN 0 AND 128),
  mac_address TEXT,
  -- The adapter's kind: Wake-on-LAN relays broadcast from hardware adapters'
  -- subnets in preference to virtual ones'.
  kind TEXT NOT NULL CHECK (kind IN ('ethernet', 'wireless', 'virtual', 'other')),
  -- For an IPv4 address, the first address of its subnet as a number, so the
  -- devices that could relay Wake-on-LAN packets onto a subnet are found by
  -- index. NULL for an IPv6 address.
  network INTEGER CHECK (network IS NULL OR network BETWEEN 0 AND 4294967295),
  PRIMARY KEY (device_id, adapter, address)
);

CREATE INDEX idx_device_ip_addresses_address ON device_ip_addresses (address);
-- The addresses on a subnet, in the order a wake's lookup pages through them.
CREATE INDEX idx_device_ip_addresses_network
  ON device_ip_addresses (network, prefix_length, device_id, adapter, address);

-- The applications and packages installed on each device, from its snapshot.
CREATE TABLE device_applications (
  device_id TEXT NOT NULL,
  name TEXT NOT NULL,
  version TEXT,
  publisher TEXT,
  architecture TEXT,
  installed_at INTEGER,
  -- The account a per-user source installed it for, such as a Flatpak in a
  -- home folder.
  user_name TEXT,
  source TEXT NOT NULL CHECK (source IN ('windows', 'windows_user', 'windows_store', 'macos_app', 'dpkg', 'rpm', 'pacman', 'flatpak', 'flatpak_user', 'snap'))
);

CREATE INDEX idx_device_applications_device ON device_applications (device_id);
CREATE INDEX idx_device_applications_name ON device_applications (name);

-- How many devices have each application, changed in the transaction that
-- changes a device's rows in device_applications, so the fleet's software is
-- read from here instead of grouping every device's list. A name's devices
-- have any version of it. A row whose count reaches 0 is removed.
CREATE TABLE software_names (
  name TEXT NOT NULL PRIMARY KEY,
  devices INTEGER NOT NULL
);

-- The applications on the most devices first.
CREATE INDEX idx_software_names_devices ON software_names (devices DESC, name);

-- How many devices have each version of an application from each publisher,
-- kept the same way. '' stands for no version or no publisher, which a
-- snapshot never holds as text.
CREATE TABLE software_versions (
  name TEXT NOT NULL,
  version TEXT NOT NULL,
  publisher TEXT NOT NULL,
  devices INTEGER NOT NULL,
  PRIMARY KEY (name, version, publisher)
);

-- Applications installed, removed or updated between a device's snapshots.
CREATE TABLE device_application_changes (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL,
  -- When the server received the snapshot that showed the change.
  observed_at INTEGER NOT NULL,
  change TEXT NOT NULL CHECK (change IN ('installed', 'removed', 'updated')),
  name TEXT NOT NULL,
  version TEXT,
  -- The version an update replaced.
  previous_version TEXT,
  source TEXT NOT NULL
);

CREATE INDEX idx_device_application_changes_device ON device_application_changes (device_id, observed_at);
CREATE INDEX idx_device_application_changes_observed ON device_application_changes (observed_at);

CREATE TABLE agent_install_tokens (
  id TEXT NOT NULL PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  created_by_user_id TEXT NOT NULL,
  platform TEXT NOT NULL CHECK (platform IN ('windows-x64', 'windows-arm64', 'macos', 'linux')),
  -- The company the device it enrolls joins.
  company_id TEXT REFERENCES companies (id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  used_at INTEGER,
  -- Kept after redemption so an interrupted install can redeem again.
  device_id TEXT,
  computer_name TEXT,
  redemption_key_hash TEXT
);

CREATE INDEX idx_agent_install_tokens_expiry ON agent_install_tokens (expires_at);

-- Reusable enrollment credentials for mass deployment: every device that
-- redeems one joins its company. Only the token's hash is kept.
CREATE TABLE deployment_tokens (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
  token_hash TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  created_by_user_id TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  -- NULL for no limit.
  max_uses INTEGER CHECK (max_uses IS NULL OR max_uses > 0),
  uses INTEGER NOT NULL DEFAULT 0 CHECK (uses >= 0),
  last_used_at INTEGER,
  revoked_at INTEGER
);

CREATE INDEX idx_deployment_tokens_expiry ON deployment_tokens (expires_at);
CREATE INDEX idx_deployment_tokens_company ON deployment_tokens (company_id);

-- The devices a deployment token enrolled, kept as long as an interrupted
-- install may redeem it again for the same device.
CREATE TABLE deployment_token_enrollments (
  token_id TEXT NOT NULL REFERENCES deployment_tokens (id) ON DELETE CASCADE,
  redemption_key_hash TEXT NOT NULL CHECK (length(redemption_key_hash) = 64),
  computer_name TEXT NOT NULL,
  device_id TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  recoverable_until INTEGER NOT NULL,
  PRIMARY KEY (token_id, redemption_key_hash)
);

CREATE INDEX idx_deployment_token_enrollments_recoverable ON deployment_token_enrollments (recoverable_until);

-- Quick Support: a technician's open support sessions with computers that
-- aren't enrolled (docs/quick-support.md). A row waits for its code to be
-- used until `expires_at`; using it clears the code, gives the computer (the
-- guest) its credential and moves `expires_at` to the longest a support
-- session may last. A row goes when its support session ends; the audit log
-- keeps that it happened. What the guest reports about itself is unverified.
CREATE TABLE quick_support_sessions (
  id TEXT NOT NULL PRIMARY KEY,
  code_hash TEXT UNIQUE CHECK (length(code_hash) = 64),
  created_by_user_id TEXT NOT NULL,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  joined_at INTEGER,
  guest_token_hash TEXT CHECK (length(guest_token_hash) = 64),
  check_number TEXT,
  platform TEXT CHECK (platform IN ('windows-x64', 'windows-arm64', 'macos', 'linux')),
  computer_name TEXT,
  user_name TEXT,
  system TEXT,
  ip TEXT,
  elevated INTEGER NOT NULL DEFAULT 0 CHECK (elevated IN (0, 1)),
  -- The user's answer to the offer to enroll the computer.
  enrollment TEXT CHECK (enrollment IN ('offered', 'accepted', 'declined')),
  CHECK ((code_hash IS NULL) = (guest_token_hash IS NOT NULL)),
  CHECK ((joined_at IS NULL) = (guest_token_hash IS NULL))
);

CREATE INDEX idx_quick_support_sessions_company ON quick_support_sessions (company_id);

-- A handoff is for a device or for a support session's guest.
CREATE TABLE remote_handoffs (
  token_hash TEXT NOT NULL PRIMARY KEY CHECK (length(token_hash) = 64),
  device_id TEXT,
  quick_support_id TEXT,
  user_id TEXT NOT NULL,
  start_in_background INTEGER NOT NULL DEFAULT 0 CHECK (start_in_background IN (0, 1)),
  reason TEXT NOT NULL DEFAULT '',
  -- The help request the technician claimed and connects from.
  help_request_id TEXT,
  -- The API token that asked for it, if one did: the session can do no more
  -- than the token, and ends with it.
  api_token_id TEXT,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  used_at INTEGER,
  CHECK ((device_id IS NULL) <> (quick_support_id IS NULL))
);

CREATE INDEX idx_remote_handoffs_expiry ON remote_handoffs (expires_at);

-- Live remote sessions, persisted so a viewer and Agent can resume one after
-- the server restarts. Each is with a device or with a support session's
-- guest, which has at most one; `expires_at` is its idle deadline, which
-- activity moves forward. The record holds the session's signaling tokens, so
-- it is sealed with the instance key.
CREATE TABLE remote_sessions (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT UNIQUE,
  quick_support_id TEXT UNIQUE,
  user_id TEXT NOT NULL,
  record_encrypted BLOB NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  CHECK ((device_id IS NULL) <> (quick_support_id IS NULL))
);

CREATE INDEX idx_remote_sessions_user ON remote_sessions (user_id);
CREATE INDEX idx_remote_sessions_expiry ON remote_sessions (expires_at);

CREATE TABLE toolbox_scripts (
  id TEXT NOT NULL PRIMARY KEY,
  owner_user_id TEXT NOT NULL,
  shared INTEGER NOT NULL DEFAULT 0 CHECK (shared IN (0, 1)),
  folder TEXT NOT NULL DEFAULT '' CHECK (length(CAST(folder AS BLOB)) <= 255),
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
  description TEXT NOT NULL DEFAULT '' CHECK (length(CAST(description AS BLOB)) <= 1000),
  language TEXT NOT NULL CHECK (language IN ('powershell', 'cmd', 'shell')),
  body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) BETWEEN 1 AND 131072),
  timeout_seconds INTEGER NOT NULL DEFAULT 300 CHECK (timeout_seconds BETWEEN 10 AND 3600),
  -- The parameters a run asks for, as a JSON array (docs/toolbox.md#parameters).
  parameters TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT NOT NULL
);

CREATE INDEX idx_toolbox_scripts_owner ON toolbox_scripts (owner_user_id, shared);

CREATE TABLE toolbox_files (
  id TEXT NOT NULL PRIMARY KEY,
  owner_user_id TEXT NOT NULL,
  shared INTEGER NOT NULL DEFAULT 0 CHECK (shared IN (0, 1)),
  folder TEXT NOT NULL DEFAULT '' CHECK (length(CAST(folder AS BLOB)) <= 255),
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 255),
  size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
  sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT NOT NULL
);

CREATE INDEX idx_toolbox_files_owner ON toolbox_files (owner_user_id, shared);

CREATE TABLE script_runs (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL,
  script_id TEXT NOT NULL,
  script_name TEXT NOT NULL,
  language TEXT NOT NULL CHECK (language IN ('powershell', 'cmd', 'shell')),
  requested_by_user_id TEXT NOT NULL,
  -- 'job' for a device's run of a job (jobs.id in job_id).
  source TEXT NOT NULL CHECK (source IN ('dashboard', 'session', 'job', 'remediation', 'self_service')),
  job_id TEXT,
  -- For 'self_service': the device's user who ran it from the tray.
  device_user TEXT,
  run_as TEXT NOT NULL CHECK (run_as IN ('system', 'user')),
  timeout_seconds INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'completed', 'failed', 'timed_out', 'lost')),
  ran_as TEXT,
  exit_code INTEGER,
  stdout TEXT NOT NULL DEFAULT '',
  stderr TEXT NOT NULL DEFAULT '',
  output_truncated INTEGER NOT NULL DEFAULT 0 CHECK (output_truncated IN (0, 1)),
  error TEXT,
  created_at INTEGER NOT NULL,
  completed_at INTEGER
);

CREATE INDEX idx_script_runs_device ON script_runs (device_id, created_at);
CREATE INDEX idx_script_runs_requester ON script_runs (requested_by_user_id, created_at);
CREATE INDEX idx_script_runs_created ON script_runs (created_at);
CREATE INDEX idx_script_runs_job ON script_runs (job_id, device_id);
-- The dispatcher counts each device's pending runs and the alert engine
-- looks for lost ones, every pass.
CREATE INDEX idx_script_runs_status ON script_runs (status, device_id);

CREATE TABLE file_deliveries (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL,
  file_id TEXT NOT NULL,
  file_name TEXT NOT NULL,
  size_bytes INTEGER NOT NULL,
  requested_by_user_id TEXT NOT NULL,
  destination TEXT NOT NULL CHECK (destination IN ('user', 'public')),
  -- The job this delivery is a device's part of, if any.
  job_id TEXT,
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'delivered', 'failed')),
  path TEXT,
  error TEXT,
  created_at INTEGER NOT NULL,
  completed_at INTEGER
);

CREATE INDEX idx_file_deliveries_device ON file_deliveries (device_id, created_at);
CREATE INDEX idx_file_deliveries_created ON file_deliveries (created_at);
CREATE INDEX idx_file_deliveries_job ON file_deliveries (job_id, device_id);
-- The dispatcher counts each device's pending deliveries every pass.
CREATE INDEX idx_file_deliveries_status ON file_deliveries (status, device_id);

-- Where notifications go: email to chosen users and everyone holding chosen
-- roles, a webhook, or a chat or push service. Alert rules and automation
-- policies name the channels they notify.
CREATE TABLE notification_channels (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 80),
  kind TEXT NOT NULL CHECK (kind IN ('email', 'webhook', 'slack', 'discord', 'teams', 'ntfy', 'pushover', 'telegram')),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  -- Where a webhook, Slack, Discord, Teams or ntfy channel posts.
  url TEXT,
  -- A webhook's signing secret, an ntfy access token, a Pushover application
  -- token or a Telegram bot token, sealed with the instance key.
  secret_encrypted BLOB,
  -- A Pushover user or group key, or a Telegram chat ID.
  recipient TEXT,
  -- How the last delivery went: NULL error when it succeeded.
  last_delivery_at INTEGER,
  last_delivery_error TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE notification_channel_users (
  channel_id TEXT NOT NULL REFERENCES notification_channels (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  PRIMARY KEY (channel_id, user_id)
);

CREATE TABLE notification_channel_roles (
  channel_id TEXT NOT NULL REFERENCES notification_channels (id) ON DELETE CASCADE,
  role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
  PRIMARY KEY (channel_id, role_id)
);

-- What raises alerts. `threshold` is a percentage, or gigabytes for a disk
-- space rule in 'gb'; `duration_minutes` is how long a device must be offline
-- or a load sustained; `days` how long updates or a restart must be pending,
-- and `update_category` which updates count ('any' or a category).
CREATE TABLE alert_rules (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 120),
  severity TEXT NOT NULL CHECK (severity IN ('info', 'warning', 'critical')),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  condition TEXT NOT NULL CHECK (condition IN ('device_offline', 'disk_space', 'cpu', 'memory', 'script_failed', 'updates_pending', 'update_install_failed', 'reboot_pending', 'app_install_failed', 'app_updates_pending', 'service', 'process', 'event_log', 'ping', 'tcp_port', 'http', 'certificate', 'script_check', 'antivirus_off', 'antivirus_outdated', 'disk_unencrypted', 'firewall_off')),
  threshold REAL,
  threshold_unit TEXT CHECK (threshold_unit IS NULL OR threshold_unit IN ('percent', 'gb')),
  duration_minutes INTEGER,
  -- For script_failed: a script that exits with a code other than 0 failed too.
  nonzero_exit_fails INTEGER NOT NULL DEFAULT 0 CHECK (nonzero_exit_fails IN (0, 1)),
  update_category TEXT CHECK (update_category IS NULL OR update_category IN ('any', 'security', 'critical', 'definition', 'driver', 'feature_pack', 'service_pack', 'update_rollup', 'upgrade', 'tool', 'other')),
  days INTEGER CHECK (days IS NULL OR days BETWEEN 1 AND 365),
  -- Every device, the companies in alert_rule_companies, or the devices with
  -- any or all (tag_match) of the tags in alert_rule_tags.
  target TEXT NOT NULL DEFAULT 'all' CHECK (target IN ('all', 'companies', 'tags')),
  tag_match TEXT NOT NULL DEFAULT 'any' CHECK (tag_match IN ('any', 'all')),
  notify_on_resolve INTEGER NOT NULL DEFAULT 0 CHECK (notify_on_resolve IN (0, 1)),
  -- Monitors (the conditions from 'service' to 'script_check'): the check the
  -- Agent runs, as JSON, how often and for how long at most, and how many
  -- failures in a row raise an alert. See docs/monitors.md.
  monitor_check TEXT,
  monitor_interval_seconds INTEGER,
  monitor_timeout_seconds INTEGER,
  monitor_failures INTEGER,
  -- The toolbox script a script_check runs.
  check_script_id TEXT,
  -- Self-healing: what the server has done when the rule raises an alert,
  -- with the access of the user who last saved the rule, at most how many
  -- times and how many minutes apart.
  remediation_action TEXT CHECK (remediation_action IS NULL OR remediation_action IN ('restart_service', 'end_process', 'script')),
  remediation_script_id TEXT,
  remediation_run_as TEXT CHECK (remediation_run_as IS NULL OR remediation_run_as IN ('system', 'user')),
  -- The values it gives the script's parameters, as a JSON object; never
  -- secrets. A script check's are in monitor_check.
  remediation_parameters TEXT,
  remediation_attempts INTEGER,
  remediation_retry_minutes INTEGER,
  -- 'raised': channels hear of each alert at once; 'remediation_failed':
  -- only once self-healing has given up on it.
  notify_when TEXT NOT NULL DEFAULT 'raised' CHECK (notify_when IN ('raised', 'remediation_failed')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  -- Who last saved the rule; self-healing and script checks run with their access.
  updated_by_user_id TEXT
);

CREATE TABLE alert_rule_companies (
  rule_id TEXT NOT NULL REFERENCES alert_rules (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (rule_id, company_id)
);

CREATE TABLE alert_rule_tags (
  rule_id TEXT NOT NULL REFERENCES alert_rules (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  PRIMARY KEY (rule_id, tag_id)
);

CREATE TABLE alert_rule_channels (
  rule_id TEXT NOT NULL REFERENCES alert_rules (id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES notification_channels (id) ON DELETE CASCADE,
  PRIMARY KEY (rule_id, channel_id)
);

-- Alerts rules raised. A rule has at most one unresolved alert per device and
-- subject (the volume of a disk space alert; '' otherwise). Resolved alerts
-- are kept for a while, then purged.
CREATE TABLE alerts (
  id TEXT NOT NULL PRIMARY KEY,
  rule_id TEXT NOT NULL REFERENCES alert_rules (id) ON DELETE CASCADE,
  device_id TEXT NOT NULL,
  subject TEXT NOT NULL DEFAULT '',
  state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'acknowledged', 'resolved')),
  -- What a script check's latest exit code stands for; NULL for the rule's
  -- own severity, as every other alert has.
  severity TEXT CHECK (severity IS NULL OR severity IN ('info', 'warning', 'critical')),
  -- What tripped the rule: a percentage, gigabytes or minutes, and in words.
  value REAL,
  detail TEXT NOT NULL,
  -- The latest failed run of a script_failed alert, and how many failed.
  script_run_id TEXT,
  -- The failed install of an update_install_failed alert.
  update_run_id TEXT,
  -- A monitor's output: a script check's, or the events that matched.
  output TEXT NOT NULL DEFAULT '',
  -- Whether the rule's channels were told it was raised. A rule that notifies
  -- only when self-healing fails tells them later, or never.
  notified INTEGER NOT NULL DEFAULT 0 CHECK (notified IN (0, 1)),
  -- Self-healing: 'waiting' for the next attempt, or for the verdict, at
  -- next_remediation_at; 'running' an attempt; 'failed' (it gave up); or
  -- 'succeeded' (the condition passed after an attempt). NULL without any.
  remediation_state TEXT CHECK (remediation_state IS NULL OR remediation_state IN ('waiting', 'running', 'failed', 'succeeded')),
  remediation_attempts INTEGER NOT NULL DEFAULT 0,
  next_remediation_at INTEGER,
  occurrences INTEGER NOT NULL DEFAULT 1,
  raised_at INTEGER NOT NULL,
  last_occurred_at INTEGER NOT NULL,
  acknowledged_at INTEGER,
  acknowledged_by_user_id TEXT,
  acknowledged_by_label TEXT,
  resolved_at INTEGER,
  -- NULL user when the server resolved it.
  resolved_by_user_id TEXT,
  resolved_by_label TEXT,
  -- 'cleared': the condition passed; 'manual': a user resolved it;
  -- 'not_applicable': the rule was turned off or no longer covers the device;
  -- 'remediated': the condition passed after self-healing acted.
  resolution TEXT CHECK (resolution IS NULL OR resolution IN ('cleared', 'manual', 'not_applicable', 'remediated'))
);

CREATE UNIQUE INDEX idx_alerts_unresolved ON alerts (rule_id, device_id, subject) WHERE state <> 'resolved';
CREATE INDEX idx_alerts_device ON alerts (device_id, raised_at);
CREATE INDEX idx_alerts_raised ON alerts (raised_at);
CREATE INDEX idx_alerts_resolved ON alerts (resolved_at);
-- Self-healing looks for alerts whose next attempt is due every evaluation.
CREATE INDEX idx_alerts_remediation ON alerts (remediation_state, next_remediation_at);

-- A script run or file delivery on many devices at once. The job keeps what
-- it sends, so every device gets the same script even if the library
-- changes while it waits for offline devices. See docs/automation.md.
CREATE TABLE jobs (
  id TEXT NOT NULL PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('script', 'file', 'update_scan', 'update_install', 'wake', 'app_install', 'app_update', 'app_uninstall')),
  -- The toolbox script or file, and its name when the job started. Update
  -- jobs have an empty item_id and say what they do in item_name.
  item_id TEXT NOT NULL,
  item_name TEXT NOT NULL,
  -- Scripts: the interpreter, body, timeout and account.
  language TEXT CHECK (language IS NULL OR language IN ('powershell', 'cmd', 'shell')),
  body TEXT,
  timeout_seconds INTEGER,
  run_as TEXT CHECK (run_as IS NULL OR run_as IN ('system', 'user')),
  -- Scripts: their parameter values, checked and with defaults, as a JSON
  -- array encrypted with the instance key, since secrets are among them.
  parameters_encrypted BLOB,
  -- Files: the folder they go to.
  destination TEXT CHECK (destination IS NULL OR destination IN ('user', 'public')),
  -- Update installs: the categories installed (comma-separated; NULL for
  -- every pending update), and when the computer restarts afterwards.
  update_categories TEXT,
  reboot TEXT CHECK (reboot IS NULL OR reboot IN ('never', 'if_required', 'always')),
  reboot_delay_minutes INTEGER,
  -- How often the signed-in user may put the restart off, and by how long.
  reboot_postpones INTEGER NOT NULL DEFAULT 0,
  reboot_postpone_minutes INTEGER NOT NULL DEFAULT 0,
  -- Update installs: how many days an update must have been out before it is
  -- installed, and the same for security and critical updates.
  approval_days INTEGER NOT NULL DEFAULT 0,
  security_approval_days INTEGER NOT NULL DEFAULT 0,
  -- Which devices it was started on, and that in words, such as "Acme, Globex".
  -- 'outdated': the devices where chosen packages, or any, were outdated.
  target TEXT NOT NULL CHECK (target IN ('devices', 'companies', 'tags', 'all', 'outdated')),
  target_label TEXT NOT NULL,
  -- Offline devices are skipped, or waited for until expires_at.
  offline TEXT NOT NULL CHECK (offline IN ('skip', 'wait')),
  expires_at INTEGER NOT NULL,
  -- Who started it: a user, or the user whose access a policy runs with.
  requested_by_user_id TEXT NOT NULL,
  -- The API token they started it with, which must still work when a device
  -- starts its part. Not a foreign key: a revoked token's row is gone, and
  -- the job must know it had one.
  api_token_id TEXT,
  -- The policy that started it, and its name then.
  policy_id TEXT,
  policy_name TEXT,
  -- Started by its policy's schedule or a device's enrollment, not by a
  -- person: devices in maintenance are skipped (maintenance_windows).
  scheduled INTEGER NOT NULL DEFAULT 0 CHECK (scheduled IN (0, 1)),
  -- Update installs: each device is in maintenance while it installs.
  maintenance_during_install INTEGER NOT NULL DEFAULT 0 CHECK (maintenance_during_install IN (0, 1)),
  created_at INTEGER NOT NULL,
  -- Its devices are still being written, a batch per transaction. Until it
  -- is cleared, in the transaction that records the job's start, nothing
  -- starts, queues, counts or shows the job; one whose creation stopped (its
  -- server stopped, or a write failed) is removed.
  creating INTEGER NOT NULL DEFAULT 0 CHECK (creating IN (0, 1)),
  -- When the last device finished, ran out of time or was cancelled.
  finished_at INTEGER
);

CREATE INDEX idx_jobs_created ON jobs (created_at);
CREATE INDEX idx_jobs_policy ON jobs (policy_id, created_at);
CREATE INDEX idx_jobs_finished ON jobs (finished_at);
CREATE INDEX idx_jobs_creating ON jobs (id) WHERE creating;

-- Each device a job covers. 'queued': online, its run starts soon;
-- 'waiting': offline, it runs when the device connects; 'started': its run or
-- delivery has the job's ID; 'skipped': the device has no interpreter for the
-- script; 'missed': it was offline and the job didn't wait for it, or it
-- didn't connect in time; 'cancelled'.
CREATE TABLE job_devices (
  job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
  device_id TEXT NOT NULL,
  -- The device's company when the job was made (NULL for none). The job is
  -- for the device there: one that moves before its part starts misses it.
  company_id TEXT,
  state TEXT NOT NULL CHECK (state IN ('queued', 'waiting', 'started', 'skipped', 'missed', 'cancelled')),
  -- Why it was skipped or missed.
  detail TEXT,
  -- Once started: how its run, delivery, update run, application run or
  -- wake ended, written in the same transaction as each change of the run's
  -- status, or NULL while its report is due, by report_by; past that it has
  -- no result. So a device's outcome and a job's counts are read from this
  -- table alone.
  result TEXT CHECK (result IS NULL OR result IN ('succeeded', 'failed', 'timed_out', 'no_result', 'skipped')),
  report_by INTEGER,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (job_id, device_id)
);

CREATE INDEX idx_job_devices_state ON job_devices (state, device_id);
-- A job's devices by state: its counts read this index alone, and the
-- dispatcher takes a job's next queued devices from it in device ID order.
CREATE INDEX idx_job_devices_job ON job_devices (job_id, state, device_id, result, report_by);
-- A job's devices that reported, by result, in device ID order, for a page
-- of those that succeeded, failed or timed out. Only those with a result,
-- so a job's counts and the dispatcher keep to idx_job_devices_job.
CREATE INDEX idx_job_devices_result ON job_devices (job_id, state, result, device_id) WHERE result IS NOT NULL;

-- Scripts and update scans and installs the server runs by itself: on a
-- schedule, or on each device that enrolls. Each time it fires it starts a job.
CREATE TABLE automation_policies (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 120),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  -- 'script' runs a shared toolbox script as run_as; 'update_scan' scans
  -- for operating system updates; 'update_install' installs the pending
  -- updates in update_categories (comma-separated; NULL for all), then
  -- restarts as reboot says.
  -- 'maintenance' puts its devices in maintenance for maintenance_minutes.
  action TEXT NOT NULL DEFAULT 'script' CHECK (action IN ('script', 'update_scan', 'update_install', 'wake', 'app_install', 'app_update', 'maintenance')),
  script_id TEXT,
  run_as TEXT CHECK (run_as IS NULL OR run_as IN ('system', 'user')),
  -- The values it gives the script's parameters, as a JSON object; never
  -- secrets, which policies keep in secret custom fields.
  script_parameters TEXT,
  update_categories TEXT,
  reboot TEXT CHECK (reboot IS NULL OR reboot IN ('never', 'if_required', 'always')),
  reboot_delay_minutes INTEGER,
  -- How often the signed-in user may put the restart off, and by how long.
  reboot_postpones INTEGER NOT NULL DEFAULT 0,
  reboot_postpone_minutes INTEGER NOT NULL DEFAULT 0,
  -- Update installs: how many days an update must have been out before it is
  -- installed, and the same for security and critical updates.
  approval_days INTEGER NOT NULL DEFAULT 0,
  security_approval_days INTEGER NOT NULL DEFAULT 0,
  -- Update installs: each device is in maintenance while it installs.
  maintenance_during_install INTEGER NOT NULL DEFAULT 0 CHECK (maintenance_during_install IN (0, 1)),
  -- Maintenance: how long each window lasts, its reason (empty for the
  -- policy's name) and what automation it lets run.
  maintenance_minutes INTEGER,
  maintenance_reason TEXT,
  maintenance_automation TEXT CHECK (maintenance_automation IS NULL OR maintenance_automation IN ('skip', 'scans', 'run')),
  -- Every device, the companies in automation_policy_companies, the devices
  -- in automation_policy_devices, or the devices with any or all
  -- (tag_match) of the tags in automation_policy_tags. Resolved each time
  -- it fires.
  target TEXT NOT NULL CHECK (target IN ('devices', 'companies', 'tags', 'all')),
  tag_match TEXT NOT NULL DEFAULT 'any' CHECK (tag_match IN ('any', 'all')),
  -- 'interval' every interval_minutes; 'daily' at time_of_day; 'weekly' at
  -- time_of_day on weekdays (a bit per day, Monday = 1 to Sunday = 64);
  -- 'once' at run_at; all in time_zone. 'enroll' when a device enrolls.
  trigger_type TEXT NOT NULL CHECK (trigger_type IN ('interval', 'daily', 'weekly', 'once', 'enroll')),
  interval_minutes INTEGER,
  time_of_day TEXT,
  weekdays INTEGER,
  run_at TEXT,
  time_zone TEXT,
  -- Offline devices are skipped, or caught up when they connect within
  -- catch_up_hours (and before the policy fires again).
  offline TEXT NOT NULL CHECK (offline IN ('skip', 'wait')),
  catch_up_hours INTEGER NOT NULL,
  -- Whose access it runs with: the user who last saved it.
  owner_user_id TEXT NOT NULL,
  -- When it fires next; NULL when it's off, fires on enrollment, or has
  -- nothing left to do. Interval schedules count from interval_anchor_at.
  next_run_at INTEGER,
  interval_anchor_at INTEGER,
  last_run_at INTEGER,
  last_job_id TEXT,
  -- Why it last didn't fire when it was due, and when.
  last_problem TEXT,
  last_problem_at INTEGER,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE INDEX idx_automation_policies_next ON automation_policies (next_run_at);

CREATE TABLE automation_policy_companies (
  policy_id TEXT NOT NULL REFERENCES automation_policies (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (policy_id, company_id)
);

CREATE TABLE automation_policy_devices (
  policy_id TEXT NOT NULL REFERENCES automation_policies (id) ON DELETE CASCADE,
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  PRIMARY KEY (policy_id, device_id)
);

CREATE TABLE automation_policy_tags (
  policy_id TEXT NOT NULL REFERENCES automation_policies (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  PRIMARY KEY (policy_id, tag_id)
);

-- Channels told when one of the policy's jobs finishes with failures.
CREATE TABLE automation_policy_channels (
  policy_id TEXT NOT NULL REFERENCES automation_policies (id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES notification_channels (id) ON DELETE CASCADE,
  PRIMARY KEY (policy_id, channel_id)
);

-- The enrollment policies a new device has yet to run, written with the
-- device. Each is removed in the transaction that starts the policy's job on
-- it, so each runs once whenever the server stops.
CREATE TABLE automation_enrollments (
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  policy_id TEXT NOT NULL REFERENCES automation_policies (id) ON DELETE CASCADE,
  enrolled_at INTEGER NOT NULL,
  PRIMARY KEY (device_id, policy_id)
);

CREATE INDEX idx_automation_enrollments_policy ON automation_enrollments (policy_id);

-- Each device's latest update scan. See docs/patch-management.md.
CREATE TABLE device_update_status (
  device_id TEXT NOT NULL PRIMARY KEY,
  -- The update service or package manager; NULL until a scan names one, or
  -- when the device has none the Agent supports (supported = 0).
  manager TEXT CHECK (manager IS NULL OR manager IN ('windows_update', 'softwareupdate', 'apt', 'dnf', 'yum', 'zypper', 'pacman')),
  supported INTEGER NOT NULL DEFAULT 1 CHECK (supported IN (0, 1)),
  -- The last scan that worked, by the device's clock.
  scanned_at INTEGER,
  -- When the last scan report arrived, worked or not, and why it failed.
  received_at INTEGER,
  scan_error TEXT,
  reboot_pending INTEGER NOT NULL DEFAULT 0 CHECK (reboot_pending IN (0, 1)),
  -- When a scan first said the device must restart.
  reboot_pending_since INTEGER,
  -- Identifies the pending updates stored from the last scan that worked, so
  -- an unchanged list isn't rewritten. NULL before one is stored.
  pending_hash TEXT,
  -- What device_pending_updates holds for the device, written with it, so
  -- the Updates page counts, filters and orders the fleet without reading
  -- every pending update: how many, how many are security and critical
  -- updates, and when a scan first listed the oldest, all without the
  -- blocked ones, and how many are blocked.
  pending_count INTEGER NOT NULL DEFAULT 0,
  security_count INTEGER NOT NULL DEFAULT 0,
  critical_count INTEGER NOT NULL DEFAULT 0,
  oldest_pending_at INTEGER,
  blocked_count INTEGER NOT NULL DEFAULT 0,
  -- The device's latest install in update_runs, written with it when it
  -- starts, finishes, is lost or discarded, so the Updates page shows and
  -- counts failed installs without reading the runs. NULL before the first.
  last_install_id TEXT,
  last_install_status TEXT CHECK (last_install_status IS NULL OR last_install_status IN ('pending', 'succeeded', 'partial', 'failed', 'lost')),
  last_install_created_at INTEGER,
  last_install_completed_at INTEGER,
  last_install_installed INTEGER NOT NULL DEFAULT 0,
  last_install_failed INTEGER NOT NULL DEFAULT 0
);

-- The updates each device's latest scan found pending. first_seen_at is
-- when a scan first listed the update, kept across scans.
CREATE TABLE device_pending_updates (
  device_id TEXT NOT NULL,
  update_id TEXT NOT NULL,
  title TEXT NOT NULL,
  kb TEXT,
  version TEXT,
  current_version TEXT,
  category TEXT NOT NULL CHECK (category IN ('security', 'critical', 'definition', 'driver', 'feature_pack', 'service_pack', 'update_rollup', 'upgrade', 'tool', 'other')),
  severity TEXT CHECK (severity IS NULL OR severity IN ('critical', 'important', 'moderate', 'low')),
  size_bytes INTEGER,
  reboot_required INTEGER NOT NULL DEFAULT 0 CHECK (reboot_required IN (0, 1)),
  released_at INTEGER,
  source TEXT,
  -- The packages a patch updates (zypper), as a JSON array of names and
  -- versions; NULL when the update is one package.
  packages TEXT,
  first_seen_at INTEGER NOT NULL,
  -- A rule in update_rules blocks it on this device.
  blocked INTEGER NOT NULL DEFAULT 0 CHECK (blocked IN (0, 1)),
  PRIMARY KEY (device_id, update_id)
);

CREATE INDEX idx_device_pending_updates_category ON device_pending_updates (category, device_id);

-- When any device first reported a version of an update that gives no usable
-- release date, so policies that wait count from then. '' is no version.
-- last_seen_at, about when one last did, is up to a month behind.
CREATE TABLE seen_updates (
  manager TEXT NOT NULL,
  update_id TEXT NOT NULL,
  version TEXT NOT NULL,
  first_seen_at INTEGER NOT NULL,
  last_seen_at INTEGER NOT NULL,
  PRIMARY KEY (manager, update_id, version)
);

CREATE INDEX idx_seen_updates_last_seen ON seen_updates (last_seen_at);

-- Updates that are never installed on the devices in scope ('block'), and
-- those policies that wait install at once ('approve').
CREATE TABLE update_rules (
  id TEXT NOT NULL PRIMARY KEY,
  action TEXT NOT NULL CHECK (action IN ('block', 'approve')),
  -- Matches a Windows KB number, a Linux package (at pattern_version, or any
  -- version) or an update's ID or title. '*' stands for any text.
  match_kind TEXT NOT NULL CHECK (match_kind IN ('kb', 'package', 'update')),
  pattern TEXT NOT NULL CHECK (length(pattern) BETWEEN 1 AND 300),
  pattern_version TEXT,
  -- Why.
  note TEXT NOT NULL,
  -- Every device, the companies in update_rule_companies, or the devices
  -- with any or all (tag_match) of the tags in update_rule_tags.
  target TEXT NOT NULL CHECK (target IN ('companies', 'tags', 'all')),
  tag_match TEXT NOT NULL DEFAULT 'any' CHECK (tag_match IN ('any', 'all')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT REFERENCES users (id) ON DELETE SET NULL
);

CREATE TABLE update_rule_companies (
  rule_id TEXT NOT NULL REFERENCES update_rules (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (rule_id, company_id)
);

CREATE TABLE update_rule_tags (
  rule_id TEXT NOT NULL REFERENCES update_rules (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  PRIMARY KEY (rule_id, tag_id)
);

-- Scans and installs the server asked a device for: by a user, or as a
-- device's part of a job (job_id). Installs are the device's update history.
CREATE TABLE update_runs (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('scan', 'install')),
  -- Who asked: a user, or the user whose access a policy runs with, and the
  -- policy's name then.
  requested_by_user_id TEXT NOT NULL,
  policy_name TEXT,
  job_id TEXT,
  -- Installs: the chosen updates (a JSON array of IDs) or categories
  -- (comma-separated), neither for every pending update, and the restart.
  update_ids TEXT,
  update_categories TEXT,
  reboot TEXT CHECK (reboot IS NULL OR reboot IN ('never', 'if_required', 'always')),
  reboot_delay_minutes INTEGER,
  -- How many times the signed-in user may put the restart off, by how long
  -- each time, and how often they have.
  reboot_postpones INTEGER NOT NULL DEFAULT 0,
  reboot_postpone_minutes INTEGER NOT NULL DEFAULT 0,
  reboot_postponed INTEGER NOT NULL DEFAULT 0,
  -- A technician chose to install blocked updates too.
  include_blocked INTEGER NOT NULL DEFAULT 0 CHECK (include_blocked IN (0, 1)),
  -- 'lost': the Agent never reported.
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'succeeded', 'partial', 'failed', 'lost')),
  progress TEXT,
  progress_percent INTEGER,
  error TEXT,
  installed INTEGER NOT NULL DEFAULT 0,
  failed INTEGER NOT NULL DEFAULT 0,
  -- Pending updates it left out: blocked, or not out long enough.
  held INTEGER NOT NULL DEFAULT 0,
  reboot_required INTEGER NOT NULL DEFAULT 0 CHECK (reboot_required IN (0, 1)),
  -- When the Agent set the computer to restart, by its clock, or why it
  -- couldn't.
  reboot_scheduled_at INTEGER,
  reboot_error TEXT,
  created_at INTEGER NOT NULL,
  completed_at INTEGER
);

CREATE INDEX idx_update_runs_device ON update_runs (device_id, created_at);
CREATE INDEX idx_update_runs_created ON update_runs (created_at);
CREATE INDEX idx_update_runs_job ON update_runs (job_id, device_id);
CREATE INDEX idx_update_runs_status ON update_runs (status, device_id);

-- How each update of an install went.
CREATE TABLE update_run_items (
  run_id TEXT NOT NULL REFERENCES update_runs (id) ON DELETE CASCADE,
  update_id TEXT NOT NULL,
  title TEXT NOT NULL,
  kb TEXT,
  category TEXT NOT NULL CHECK (category IN ('security', 'critical', 'definition', 'driver', 'feature_pack', 'service_pack', 'update_rollup', 'upgrade', 'tool', 'other')),
  -- 'held': left out, as error says.
  outcome TEXT NOT NULL CHECK (outcome IN ('installed', 'failed', 'held')),
  error TEXT,
  PRIMARY KEY (run_id, update_id)
);

-- Wake-on-LAN: each asks online devices on an offline device's network (the
-- relays) to broadcast magic packets for it, by a user or as the device's
-- part of a job (job_id).
CREATE TABLE wake_requests (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL,
  requested_by_user_id TEXT NOT NULL,
  job_id TEXT,
  -- 'sending': relays haven't all reported; 'sent': at least one sent the
  -- packets; 'failed': none did; 'no_relay': there was none, or nothing to
  -- wake the device with, as detail says.
  status TEXT NOT NULL CHECK (status IN ('sending', 'sent', 'failed', 'no_relay')),
  detail TEXT,
  -- The hardware addresses woken, comma-separated.
  mac_addresses TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  -- When the device's Agent connected within a few minutes of the packets.
  online_at INTEGER
);

CREATE INDEX idx_wake_requests_device ON wake_requests (device_id, created_at);
CREATE INDEX idx_wake_requests_created ON wake_requests (created_at);
CREATE INDEX idx_wake_requests_job ON wake_requests (job_id, device_id);

-- The relays of each wake request, one per subnet each shares with the
-- device, and what each reported.
CREATE TABLE wake_relays (
  wake_id TEXT NOT NULL REFERENCES wake_requests (id) ON DELETE CASCADE,
  relay_device_id TEXT NOT NULL,
  relay_name TEXT NOT NULL,
  broadcast TEXT NOT NULL,
  prefix_length INTEGER NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending', 'sent', 'failed')),
  -- The relay's address it sent from.
  source_address TEXT,
  error TEXT,
  reported_at INTEGER,
  PRIMARY KEY (wake_id, relay_device_id, broadcast)
);
CREATE INDEX idx_wake_relays_status ON wake_relays (status, wake_id);

-- Third-party applications: the library, what devices' package managers
-- have installed and outdated, and the installs, updates and uninstalls
-- asked of devices. See docs/application-deployment.md.

-- The application library. Names are unique ignoring case, which the server
-- checks. A pinned version is installed where the package manager can
-- choose one, and its packages are never updated.
CREATE TABLE applications (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
  description TEXT NOT NULL DEFAULT '' CHECK (length(CAST(description AS BLOB)) <= 1000),
  pinned_version TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT NOT NULL
);

-- Each application's ways to install, in order of preference on each
-- platform: a package manager's package, or a shared toolbox file run as a
-- custom installer with its silent arguments, uninstall command and
-- detection rule (JSON).
CREATE TABLE application_sources (
  application_id TEXT NOT NULL REFERENCES applications (id) ON DELETE CASCADE,
  position INTEGER NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('winget', 'chocolatey', 'homebrew', 'homebrew_cask', 'flatpak', 'snap', 'custom')),
  platform TEXT NOT NULL CHECK (platform IN ('windows', 'macos', 'linux')),
  -- Empty for a custom installer.
  package_id TEXT NOT NULL,
  file_id TEXT,
  install_arguments TEXT,
  uninstall_command TEXT,
  detection TEXT,
  PRIMARY KEY (application_id, position)
);

CREATE INDEX idx_application_sources_package ON application_sources (source, package_id);
CREATE INDEX idx_application_sources_file ON application_sources (file_id);

-- Each device's latest application scan: the package managers it has (JSON),
-- when it scanned by its clock, and when the report arrived.
CREATE TABLE device_application_status (
  device_id TEXT NOT NULL PRIMARY KEY,
  managers TEXT NOT NULL,
  scanned_at INTEGER NOT NULL,
  received_at INTEGER NOT NULL,
  -- Identifies the packages the scan stored, so unchanged ones aren't
  -- rewritten.
  packages_hash TEXT NOT NULL
);

-- The packages each device's latest scan found installed, with the newer
-- version the manager offers. outdated_since is when a scan first found it
-- outdated, kept across scans while it stays so. package_key is the ID as
-- the package's manager compares it: lowercase for those that ignore case
-- (winget, Chocolatey, Homebrew), so `Git.Git` and `git.git` are one
-- package.
CREATE TABLE device_packages (
  device_id TEXT NOT NULL,
  source TEXT NOT NULL,
  package_id TEXT NOT NULL,
  package_key TEXT NOT NULL,
  name TEXT NOT NULL,
  version TEXT,
  available_version TEXT,
  outdated_since INTEGER,
  PRIMARY KEY (device_id, source, package_id)
);

CREATE INDEX idx_device_packages_package ON device_packages (source, package_id);
CREATE INDEX idx_device_packages_outdated ON device_packages (outdated_since);
-- The devices with a package outdated, in device ID order: a page of one
-- package's devices, and the devices a job on an outdated package covers.
CREATE INDEX idx_device_packages_outdated_key ON device_packages (source, package_key, device_id)
  WHERE outdated_since IS NOT NULL;

-- How many devices have each package outdated, changed in the transaction
-- that changes a device's rows in device_packages, so the fleet's outdated
-- packages are read from here instead of grouping every device's packages.
-- Keyed as device_packages' package_key; package_id and name are as the
-- first device to have it outdated listed them, and available_version the
-- newest version a scan offered. A row whose count reaches 0 is removed.
CREATE TABLE outdated_packages (
  source TEXT NOT NULL,
  package_key TEXT NOT NULL,
  package_id TEXT NOT NULL,
  name TEXT NOT NULL,
  available_version TEXT,
  devices INTEGER NOT NULL,
  PRIMARY KEY (source, package_key)
);

-- The packages outdated on the most devices first.
CREATE INDEX idx_outdated_packages_devices ON outdated_packages (devices DESC, name, source, package_key);

-- Scans, installs, updates and uninstalls the server asked a device for: by
-- a user, or as a device's part of a job (job_id). `request` is the JSON
-- the Agent was sent; `summary` says what it does in words.
CREATE TABLE application_runs (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL,
  action TEXT NOT NULL CHECK (action IN ('scan', 'install', 'update', 'uninstall')),
  summary TEXT NOT NULL,
  request TEXT,
  requested_by_user_id TEXT NOT NULL,
  -- The device's user who ran it from the tray, if one did; it then has
  -- the access of requested_by_user_id, the self-service item's owner.
  device_user TEXT,
  policy_name TEXT,
  job_id TEXT,
  -- 'lost': the Agent never reported. 'skipped': none of its applications
  -- was for the device.
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'succeeded', 'partial', 'failed', 'skipped', 'lost')),
  progress TEXT,
  error TEXT,
  succeeded INTEGER NOT NULL DEFAULT 0,
  unchanged INTEGER NOT NULL DEFAULT 0,
  skipped INTEGER NOT NULL DEFAULT 0,
  failed INTEGER NOT NULL DEFAULT 0,
  reboot_required INTEGER NOT NULL DEFAULT 0 CHECK (reboot_required IN (0, 1)),
  created_at INTEGER NOT NULL,
  completed_at INTEGER
);

CREATE INDEX idx_application_runs_device ON application_runs (device_id, created_at);
CREATE INDEX idx_application_runs_created ON application_runs (created_at);
CREATE INDEX idx_application_runs_job ON application_runs (job_id, device_id);
CREATE INDEX idx_application_runs_status ON application_runs (status, device_id);
CREATE INDEX idx_application_runs_completed ON application_runs (completed_at);
-- A device does one scan and one install, update or uninstall at a time; two
-- requests at once can't both start one.
CREATE UNIQUE INDEX idx_application_runs_one_pending ON application_runs (device_id, (action = 'scan')) WHERE status = 'pending';

-- How each application of a run went, with the end of its output.
CREATE TABLE application_run_items (
  run_id TEXT NOT NULL REFERENCES application_runs (id) ON DELETE CASCADE,
  position INTEGER NOT NULL,
  name TEXT NOT NULL,
  source TEXT,
  package_id TEXT,
  outcome TEXT NOT NULL CHECK (outcome IN ('succeeded', 'unchanged', 'skipped', 'failed')),
  version TEXT,
  exit_code INTEGER,
  error TEXT,
  output TEXT NOT NULL,
  reboot_required INTEGER NOT NULL DEFAULT 0 CHECK (reboot_required IN (0, 1)),
  PRIMARY KEY (run_id, position)
);

-- What an application job installs, updates or uninstalls (JSON), kept with
-- the job so every device gets the same even if the library changes.
CREATE TABLE application_jobs (
  job_id TEXT NOT NULL PRIMARY KEY REFERENCES jobs (id) ON DELETE CASCADE,
  spec TEXT NOT NULL
);

-- What an application policy installs or updates (JSON): library
-- applications by ID, resolved each time it fires.
CREATE TABLE application_policies (
  policy_id TEXT NOT NULL PRIMARY KEY REFERENCES automation_policies (id) ON DELETE CASCADE,
  spec TEXT NOT NULL
);

-- Monitors and self-healing. See docs/monitors.md.

-- The latest result of each monitor on each device, as its Agent reported it.
CREATE TABLE monitor_states (
  rule_id TEXT NOT NULL REFERENCES alert_rules (id) ON DELETE CASCADE,
  device_id TEXT NOT NULL,
  -- By the device's clock, but never after received_at.
  checked_at INTEGER NOT NULL,
  received_at INTEGER NOT NULL,
  passing INTEGER NOT NULL CHECK (passing IN (0, 1)),
  -- What a script check's exit code stands for; NULL when it passed, or
  -- failed with the rule's own severity.
  severity TEXT CHECK (severity IS NULL OR severity IN ('info', 'warning', 'critical')),
  -- Failed checks in a row, counting the latest.
  failures INTEGER NOT NULL,
  value REAL,
  detail TEXT NOT NULL,
  output TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (rule_id, device_id)
);

CREATE INDEX idx_monitor_states_device ON monitor_states (device_id);

-- Each self-healing attempt on an alert, and how it went.
CREATE TABLE alert_remediations (
  id TEXT NOT NULL PRIMARY KEY,
  alert_id TEXT NOT NULL REFERENCES alerts (id) ON DELETE CASCADE,
  attempt INTEGER NOT NULL,
  action TEXT NOT NULL CHECK (action IN ('restart_service', 'end_process', 'script')),
  -- What it acted on: the service, the process, or the script's name.
  target TEXT NOT NULL,
  run_as TEXT CHECK (run_as IS NULL OR run_as IN ('system', 'user')),
  script_run_id TEXT,
  -- 'running'; 'succeeded' or 'failed' as the device reported; 'lost' when it
  -- never reported; 'skipped' when it couldn't start, as detail says.
  status TEXT NOT NULL CHECK (status IN ('running', 'succeeded', 'failed', 'lost', 'skipped')),
  exit_code INTEGER,
  detail TEXT NOT NULL DEFAULT '',
  output TEXT NOT NULL DEFAULT '',
  -- The user whose access it ran with.
  requested_by_user_id TEXT,
  started_at INTEGER NOT NULL,
  finished_at INTEGER
);

CREATE INDEX idx_alert_remediations_alert ON alert_remediations (alert_id, attempt);
CREATE INDEX idx_alert_remediations_run ON alert_remediations (script_run_id);
-- Self-healing looks for running attempts, with and without a script run,
-- every evaluation.
CREATE INDEX idx_alert_remediations_status ON alert_remediations (status, script_run_id);

-- Reports: documents built from what the server holds, on demand or on a
-- schedule. See docs/reports.md.

-- Reports the server makes by itself: a template on a scope for a period
-- that ends when it fires, daily at time_of_day, weekly on weekday (Monday =
-- 1 to Sunday = 7) or monthly on day_of_month, in time_zone. Each one it
-- makes is emailed to its users and addresses when email is set up.
CREATE TABLE report_schedules (
  id TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 120),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  template TEXT NOT NULL CHECK (template IN ('executive_summary', 'patch_compliance', 'hardware_inventory', 'software_inventory', 'alerts')),
  -- Every device, the companies in report_schedule_companies, or the devices
  -- with any or all (tag_match) of the tags in report_schedule_tags.
  target TEXT NOT NULL CHECK (target IN ('all', 'companies', 'tags')),
  tag_match TEXT NOT NULL DEFAULT 'any' CHECK (tag_match IN ('any', 'all')),
  period TEXT NOT NULL CHECK (period IN ('last_7_days', 'last_30_days', 'previous_month')),
  -- The executive summary's "not seen in" days.
  stale_days INTEGER NOT NULL DEFAULT 30 CHECK (stale_days BETWEEN 1 AND 365),
  frequency TEXT NOT NULL CHECK (frequency IN ('daily', 'weekly', 'monthly')),
  time_of_day TEXT NOT NULL,
  weekday INTEGER CHECK (weekday IS NULL OR weekday BETWEEN 1 AND 7),
  day_of_month INTEGER CHECK (day_of_month IS NULL OR day_of_month BETWEEN 1 AND 28),
  time_zone TEXT NOT NULL,
  -- Recipients who aren't users: a JSON array of email addresses.
  emails TEXT NOT NULL DEFAULT '[]',
  -- Whose access it runs with: the user who last saved it.
  owner_user_id TEXT NOT NULL,
  -- When it fires next; NULL while it's off.
  next_run_at INTEGER,
  last_run_at INTEGER,
  last_report_id TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE INDEX idx_report_schedules_next ON report_schedules (next_run_at);

CREATE TABLE report_schedule_companies (
  schedule_id TEXT NOT NULL REFERENCES report_schedules (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (schedule_id, company_id)
);

CREATE TABLE report_schedule_tags (
  schedule_id TEXT NOT NULL REFERENCES report_schedules (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  PRIMARY KEY (schedule_id, tag_id)
);

-- Users a schedule's reports are emailed to.
CREATE TABLE report_schedule_users (
  schedule_id TEXT NOT NULL REFERENCES report_schedules (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  PRIMARY KEY (schedule_id, user_id)
);

-- Each report asked for: by a user ('manual'), by a schedule firing
-- ('schedule') or by a user running a schedule now ('run_now'). It is
-- 'queued' until the server's report task takes it, 'running' while it
-- reads, then 'succeeded', with its document in the data directory, or
-- 'failed', as error says. Kept until expires_at.
CREATE TABLE reports (
  id TEXT NOT NULL PRIMARY KEY,
  template TEXT NOT NULL CHECK (template IN ('executive_summary', 'patch_compliance', 'hardware_inventory', 'software_inventory', 'alerts')),
  status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
  error TEXT,
  trigger TEXT NOT NULL CHECK (trigger IN ('manual', 'schedule', 'run_now')),
  -- The schedule, and its name then; the report outlives it.
  schedule_id TEXT,
  schedule_name TEXT,
  -- Whose access it was made with, and who or what asked, in words.
  requested_by_user_id TEXT,
  requested_by_label TEXT NOT NULL,
  -- The devices it covers as chosen (JSON: target, company_ids, tag_ids,
  -- tag_match), and in words.
  scope TEXT NOT NULL,
  scope_label TEXT NOT NULL,
  -- The period, its bounds (the end excluded) and the zone it was judged in.
  period TEXT NOT NULL CHECK (period IN ('last_7_days', 'last_30_days', 'previous_month', 'custom')),
  period_start INTEGER NOT NULL,
  period_end INTEGER NOT NULL,
  time_zone TEXT NOT NULL,
  stale_days INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  started_at INTEGER,
  finished_at INTEGER,
  expires_at INTEGER NOT NULL,
  -- The stored document's size.
  size_bytes INTEGER,
  -- Emailing a schedule's report: 'pending' until it is sent, then 'sent',
  -- 'failed' (as delivery_detail says) or 'not_configured' when email isn't
  -- set up. NULL when there is nobody to send it to.
  delivery TEXT CHECK (delivery IS NULL OR delivery IN ('pending', 'sent', 'failed', 'not_configured')),
  delivery_detail TEXT
);

CREATE INDEX idx_reports_created ON reports (created_at);
CREATE INDEX idx_reports_expires ON reports (expires_at);
CREATE INDEX idx_reports_status ON reports (status, created_at);
CREATE INDEX idx_reports_delivery ON reports (delivery);
-- A user's own reports, newest first: what a user whose reports.view reaches
-- only some companies lists.
CREATE INDEX idx_reports_requester ON reports (requested_by_user_id, created_at);

-- When the server backs itself up and how long backups are kept. Where they
-- go, and the passphrase that encrypts them, are in server.toml's [backups],
-- out of the website's reach; without it nothing runs. See
-- docs/self-hosting.md, "Backups".
CREATE TABLE backup_settings (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  frequency TEXT NOT NULL DEFAULT 'daily' CHECK (frequency IN ('daily', 'weekly', 'monthly')),
  time_of_day TEXT NOT NULL DEFAULT '03:00',
  weekday INTEGER CHECK (weekday IS NULL OR weekday BETWEEN 1 AND 7),
  day_of_month INTEGER CHECK (day_of_month IS NULL OR day_of_month BETWEEN 1 AND 28),
  time_zone TEXT NOT NULL DEFAULT 'UTC',
  retention_days INTEGER NOT NULL DEFAULT 30 CHECK (retention_days BETWEEN 1 AND 3650),
  -- Since when backups have been due, which says when one is overdue if none
  -- was ever made; NULL while the schedule is off or [backups] isn't set.
  active_since INTEGER,
  next_run_at INTEGER,
  -- When the administrators were told that backups are overdue.
  stale_notified_at INTEGER,
  updated_at INTEGER NOT NULL
);

INSERT INTO backup_settings (id, updated_at) VALUES (1, 0);

-- Who is told when backups fail or are overdue: these channels, or every
-- administrator by email when there are none.
CREATE TABLE backup_channels (
  channel_id TEXT NOT NULL PRIMARY KEY REFERENCES notification_channels (id) ON DELETE CASCADE
);

-- Finished backups, kept for a while. One in progress has no row, so a
-- restored database doesn't list its own backup as unfinished.
CREATE TABLE backup_runs (
  id TEXT NOT NULL PRIMARY KEY,
  trigger TEXT NOT NULL CHECK (trigger IN ('schedule', 'manual', 'cli')),
  -- Who or what asked for it, in words.
  requested_by TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('succeeded', 'failed')),
  -- The file's name and size; a failed one has them if it reached one of
  -- its destinations.
  name TEXT,
  size_bytes INTEGER,
  error TEXT,
  started_at INTEGER NOT NULL,
  finished_at INTEGER NOT NULL
);

CREATE INDEX idx_backup_runs_finished ON backup_runs (finished_at);

-- Maintenance windows: a device in one raises no alerts, and its scheduled
-- automation skips it as automation says ('skip' everything, 'scans' all
-- but update scans, 'run' nothing). It is in force from starts_at until
-- ends_at, or until someone ends it while ends_at is NULL. Ending one early,
-- or before it starts, sets ends_at to then and names who did (ended_by), so
-- a window that ends before it starts never was in force. See
-- docs/maintenance-windows.md.
CREATE TABLE maintenance_windows (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  starts_at INTEGER NOT NULL,
  ends_at INTEGER,
  reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 500),
  automation TEXT NOT NULL CHECK (automation IN ('skip', 'scans', 'run')),
  -- Who set it: a user, or the policy (with its owner as the user).
  created_by_user_id TEXT,
  created_by TEXT NOT NULL,
  policy_id TEXT REFERENCES automation_policies (id) ON DELETE SET NULL,
  policy_name TEXT,
  -- The update install it covers; it ends when the install reports.
  update_run_id TEXT,
  ended_by_user_id TEXT,
  ended_by TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE INDEX idx_maintenance_windows_device ON maintenance_windows (device_id, starts_at);
-- The windows not over yet, which the server keeps in memory, and those
-- old enough to purge.
CREATE INDEX idx_maintenance_windows_ends ON maintenance_windows (ends_at);
CREATE INDEX idx_maintenance_windows_policy ON maintenance_windows (policy_id, created_at);
CREATE INDEX idx_maintenance_windows_install ON maintenance_windows (update_run_id) WHERE update_run_id IS NOT NULL AND ended_by IS NULL;

-- What the tray shows a company's users, besides self-service items: whether
-- they may ask for help and add a screenshot, whether it shows the device's
-- name and address, and links, a JSON array of {label, url}. The row without
-- a company is the default; a company's row replaces all of it. See
-- docs/request-help.md.
CREATE TABLE tray_settings (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT UNIQUE REFERENCES companies (id) ON DELETE CASCADE,
  help_requests INTEGER NOT NULL CHECK (help_requests IN (0, 1)),
  screenshots INTEGER NOT NULL CHECK (screenshots IN (0, 1)),
  show_device INTEGER NOT NULL CHECK (show_device IN (0, 1)),
  links TEXT NOT NULL DEFAULT '[]',
  updated_at INTEGER NOT NULL,
  updated_by_user_id TEXT,
  CHECK ((id = 'default') = (company_id IS NULL))
);

INSERT INTO tray_settings (id, help_requests, screenshots, show_device, updated_at) VALUES ('default', 1, 1, 1, 0);

-- The channels that hear of a new help request.
CREATE TABLE tray_settings_channels (
  settings_id TEXT NOT NULL REFERENCES tray_settings (id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES notification_channels (id) ON DELETE CASCADE,
  PRIMARY KEY (settings_id, channel_id)
);

-- What users of managed computers asked for help with from the tray. The
-- Agent makes the ID. Kept for a year after it is made.
CREATE TABLE help_requests (
  id TEXT NOT NULL PRIMARY KEY,
  device_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  -- The account's SID or numeric user ID, and its name.
  user_key TEXT NOT NULL,
  user_name TEXT NOT NULL,
  message TEXT NOT NULL CHECK (length(message) BETWEEN 1 AND 2000),
  -- 'claimed': a technician (claimed_by_user_id) works on it. 'closed': one
  -- finished it. 'cancelled': its user took it back.
  status TEXT NOT NULL CHECK (status IN ('open', 'claimed', 'closed', 'cancelled')),
  -- When its user asked, by which the approval it gives runs out, and when
  -- the server got it, which is later when the device was offline.
  asked_at INTEGER NOT NULL,
  received_at INTEGER NOT NULL,
  claimed_by_user_id TEXT,
  claimed_at INTEGER,
  closed_by_user_id TEXT,
  ended_at INTEGER,
  CHECK (status <> 'claimed' OR claimed_by_user_id IS NOT NULL)
);

CREATE INDEX idx_help_requests_device ON help_requests (device_id, received_at);
CREATE INDEX idx_help_requests_status ON help_requests (status, received_at);
CREATE INDEX idx_help_requests_received ON help_requests (received_at);

-- The screenshot sent with a request: a JPEG sealed with the instance key,
-- bound to the request (help-request-screenshot:<id>). Deleted at
-- expires_at: 30 days after it came, or 7 after the request ended.
CREATE TABLE help_request_screenshots (
  request_id TEXT NOT NULL PRIMARY KEY REFERENCES help_requests (id) ON DELETE CASCADE,
  jpeg_encrypted BLOB NOT NULL,
  expires_at INTEGER NOT NULL
);

CREATE INDEX idx_help_request_screenshots_expires ON help_request_screenshots (expires_at);

-- The shared scripts and library applications users may run from the tray.
-- They run with the access of the owner, who saved the item last.
CREATE TABLE self_service_items (
  id TEXT NOT NULL PRIMARY KEY,
  -- What users read.
  name TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 60),
  description TEXT NOT NULL DEFAULT '' CHECK (length(description) <= 300),
  enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
  kind TEXT NOT NULL CHECK (kind IN ('script', 'application')),
  script_id TEXT,
  run_as TEXT CHECK (run_as IS NULL OR run_as IN ('system', 'user')),
  -- The values it gives the script's parameters, as a JSON object; never
  -- secrets, which are kept in secret custom fields.
  script_parameters TEXT,
  application_id TEXT,
  -- Every device, the companies in self_service_item_companies, or the
  -- devices with any or all (tag_match) of the tags in
  -- self_service_item_tags. Resolved each time it is used.
  target TEXT NOT NULL CHECK (target IN ('companies', 'tags', 'all')),
  tag_match TEXT NOT NULL DEFAULT 'any' CHECK (tag_match IN ('any', 'all')),
  owner_user_id TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  CHECK ((kind = 'script') = (script_id IS NOT NULL AND run_as IS NOT NULL)),
  CHECK ((kind = 'application') = (application_id IS NOT NULL))
);

CREATE TABLE self_service_item_companies (
  item_id TEXT NOT NULL REFERENCES self_service_items (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (item_id, company_id)
);

CREATE TABLE self_service_item_tags (
  item_id TEXT NOT NULL REFERENCES self_service_items (id) ON DELETE CASCADE,
  tag_id TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
  PRIMARY KEY (item_id, tag_id)
);
