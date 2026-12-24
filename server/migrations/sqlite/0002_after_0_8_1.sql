-- What changed after 0.8.1, the first release whose database later ones
-- migrate. migrations/postgres holds the same for PostgreSQL.

-- Whether a device's managed account is Windows's built-in Administrator,
-- which is the same account whatever it is renamed to. NULL: not known.
ALTER TABLE local_admin_devices ADD COLUMN builtin INTEGER CHECK (builtin IS NULL OR builtin IN (0, 1));

-- Known for the passwords set under a policy that still names the same
-- account: a policy's revision goes up when that changes.
UPDATE local_admin_devices
SET builtin = (
  SELECT agents.platform = 'windows' AND local_admin_policies.windows_account IS NULL
  FROM local_admin_policies, agents
  WHERE local_admin_policies.id = local_admin_devices.policy_id
    AND local_admin_policies.revision = local_admin_devices.policy_revision
    AND agents.id = local_admin_devices.device_id
)
WHERE account IS NOT NULL;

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

-- The API token that asked for the handoff, if one did: the session can do no
-- more than the token, and ends with it.
ALTER TABLE remote_handoffs ADD COLUMN api_token_id TEXT;

-- The API token a job was started with, which must still work when a device
-- starts its part. Not a foreign key: a revoked token's row is gone, and the
-- job must know it had one.
ALTER TABLE jobs ADD COLUMN api_token_id TEXT;

-- The device's company when the job was made (NULL for none). The job is for
-- the device there: one that moves before its part starts misses it.
ALTER TABLE job_devices ADD COLUMN company_id TEXT;

-- Parts yet to start take the company their device is in now, or they would
-- all be missed as moved.
UPDATE job_devices
SET company_id = (SELECT agents.company_id FROM agents WHERE agents.id = job_devices.device_id)
WHERE state IN ('queued', 'waiting');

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

CREATE INDEX idx_wake_relays_status ON wake_relays (status, wake_id);
