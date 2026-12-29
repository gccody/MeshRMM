# The MeshRMM API

The website is built on the same HTTP API that scripts and integrations
use: everything under `https://<your server>/v1`. This page covers what an
integrator needs: authenticating with an API token, errors, lists, and the
main flows with `curl`. The feature pages hold every route and field:
[devices](devices.md), [hardware and software](hardware-and-software.md#api),
[security posture](security-posture.md#api),
[automation](automation.md#api), [patch management](patch-management.md#api),
[alerts](alerts.md#api), [monitors and self-healing](monitors.md#api),
[reports](reports.md#api),
[Wake-on-LAN](wake-on-lan.md#api),
[maintenance windows](maintenance-windows.md#api) and
[the toolbox](toolbox.md).

The API is not versioned beyond `/v1` yet, and MeshRMM is still in heavy
development, so fields and routes may change between releases.

## API tokens

A personal API token acts as the user who made it. Make one on **Your
account → API tokens → New API token**: give it a name that says what will
use it, choose when it expires, and either let it do everything you can or
choose the permissions it needs. Making one takes your password, since a
token outlasts the session it is made in; without a password (you sign in
only through single sign-on), it takes a sign-in in the last 10 minutes. The
website shows the token once; the server keeps only its SHA-256 hash.

Tokens look like `mrmm_pat_` followed by 64 hex digits, so secret scanners
(GitHub's, gitleaks, trufflehog) can match `mrmm_pat_[0-9a-f]{64}` and catch
one committed by mistake.

Send it in the `Authorization` header:

```sh
export MESHRMM=https://rmm.example.com
export MESHRMM_TOKEN=mrmm_pat_…
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/api-tokens/current"
```

```json
{
  "token": {
    "id": "6f1c…",
    "name": "PSA ticket sync",
    "user": { "id": "0b9e…", "email": "ada@example.com", "display_name": "Ada" },
    "permissions": ["devices.view", "alerts.view", "alerts.respond"],
    "created_at": 1761100000000,
    "expires_at": 1763692000000,
    "last_used_at": 1761100300000,
    "last_used_ip": "203.0.113.7"
  },
  "permissions": ["devices.view", "alerts.view", "alerts.respond"]
}
```

`GET /v1/api-tokens/current` is the place to check a new integration's setup:
the top-level `permissions` are what the token may do right now.

### What a token may do

A token may do what its permissions allow **and** what its user's roles
grant at the moment of the request. Take a permission away from a role and
every token of its members loses it at once; disable or delete a user and
their tokens stop working. The same goes for jobs a token started: their
devices still waiting when it is revoked, expires or loses the permission
are [not run](automation.md#checked-again-before-it-runs). A token limited to some permissions is never
treated as the Administrator role, even if its user holds it, so signing
out an administrator needs an unlimited token of an administrator. A
token reaches the companies its user's roles reach, each permission in
the companies of the roles that grant it ([Users and
roles](users-and-roles.md#company-scope)).

Some routes refuse tokens whatever their permissions (`403
api_token_not_allowed`), so that a leaked token can't create credentials
or access that outlast it or take over an account, and revoking it is
enough:

- signing in and out, and everything under `/v1/account` (profile,
  password, two-factor authentication, passkeys, sessions);
- making API tokens (`POST /v1/api-tokens`). Listing tokens and revoking
  any but the token itself need `api_tokens.manage`, its user's own tokens
  included, so a token limited to other permissions can't find or revoke
  them;
- the sign-in policy and API token settings (`/v1/settings/authentication`),
  single sign-on and SCIM settings;
- email settings (`/v1/settings/smtp`, reading and testing them included),
  since email carries every invitation and password reset link;
- inviting people, and renewing or revoking invitations
  (`/v1/invitations`); listing them works;
- password reset links, two-factor resets and unlinking single sign-on
  (`/v1/users/{id}/unlink-sso`) for other users;
- changing and deleting users (`PATCH` and `DELETE /v1/users/{id}`):
  renaming, disabling or enabling them, or replacing their roles. A deleted
  user may come back through single sign-on, enabled. Listing and reading
  users and signing them out (`POST /v1/users/{id}/sign-out`) work;
- creating, changing and deleting roles (`POST /v1/roles`, `PATCH` and
  `DELETE /v1/roles/{id}`); listing roles and permissions works;
- making and revoking [deployment tokens](devices.md#deployment-tokens)
  (`POST /v1/deployment-tokens`, `DELETE /v1/deployment-tokens/{id}`), which
  enroll devices until they expire; listing them works;
- the website's event socket (`/v1/events`), terminals, and starting remote
  sessions (`/v1/remote/handoffs`), which belong to a person at a browser;
- revealing a device's [local administrator
  password](local-admin-passwords.md#permissions)
  (`POST /v1/agents/{id}/local-admin-password/reveal`), so a token kept in
  a script can't read every one. Its status and rotating it work.

The [file browser](files.md#how-it-works)'s routes, downloads and uploads
included, take tokens, so a script can fetch a device's logs or put a file
on it.

SCIM has its own tokens, made under **Authentication → Directory sync**; a
personal API token doesn't work at `/scim/v2`, and a SCIM token doesn't work
at `/v1`.

### Lifetimes and the server's policy

Under **Authentication → API tokens**, holders of `authentication.manage`
can turn API tokens off (every token is refused with `401
api_tokens_disabled` until they're turned on again; making new ones is
refused too) and set the longest lifetime a token may have, 365 days unless
changed. Lowering it shortens existing tokens that would last longer. Only
without a limit can users make tokens that never expire.

### Revoking

A user revokes their own tokens on their account page, and a token can
always revoke itself (`DELETE /v1/api-tokens/{id}`). Holders of `api_tokens.manage`
see every user's tokens under **Authentication → API tokens** and revoke any
of them. A revoked token stops working at once. A remote session started with
a token is held to what the token may do, and ends when the token is revoked.

A completed password reset revokes all of the user's tokens, as whoever asked
for it may have lost the account to someone else. So does single sign-on or
SCIM [taking the account
over](users-and-roles.md#when-the-identity-provider-takes-over-an-account).
Changing your own password on the account page keeps them. Expired tokens stay listed
for 30 days so their users see why a script stopped, then disappear.

The list shows when each token was made and last used, from which address,
when it expires and what it may do. Last use is recorded at most once a
minute.

### Audit

Making and revoking tokens is recorded (`api_token.create`,
`api_token.revoke`). Everything done with a token is recorded as its user,
naming the token too: the audit page shows "API token “name”" under the
user, `GET /v1/audit` gives each event an `api_token` (`{id, name}` or
`null`), and `GET /v1/audit?api_token_id=<id>` lists what one token did.

To collect the whole audit log, have the server send it to a file or syslog
rather than poll the API: see [audit log export](audit-log-export.md).
`GET /v1/audit/exports` says how that is going (`audit.view`).

### Routes

| Route | |
|---|---|
| `GET /v1/api-tokens` | The caller's tokens, the server's `policy` (`enabled`, `max_lifetime_days`) and the `permissions` a new token may be limited to. `?user_id=` for another user's and `?all=true` for everyone's (`api_tokens.manage`). With an API token, `api_tokens.manage` is needed for any of them. |
| `POST /v1/api-tokens` | Website only. `{name, expires_in_days, permissions, password}`: `expires_in_days` is required, `null` for never (only without a lifetime limit); `permissions` `null` or missing for all of the user's; `password` is the user's own, `400 password_required` without it if they have one, and `403 recent_sign_in_required` if they have none and signed in more than 10 minutes ago. `201` with the token and its `secret`, the only time it is shown. `400 lifetime_too_long`, `403 permission_escalation`, `403 api_tokens_disabled`, `409 too_many_tokens` (50 per user). |
| `DELETE /v1/api-tokens/{id}` | Revokes the caller's token, or anyone's with `api_tokens.manage`. An API token revokes itself, and any other token only with `api_tokens.manage`. |
| `GET /v1/api-tokens/current` | The token the request carries and what it may do now. `400 not_an_api_token` from the website. |

## Requests and errors

- Bodies are JSON (`Content-Type: application/json`); responses are JSON
  with `Cache-Control: no-store`.
- Times are Unix milliseconds. IDs are opaque strings.
- Requests with a token need no CSRF header. (The website's cookie requests
  must carry `X-MeshRMM-Request` and the server's `Origin` on every change;
  that still holds for them.)
- An error is the HTTP status and `{"error": "<message>", "code": "<code>"}`.
  The message is for people; act on the status and `code`, which is there
  when the status alone doesn't say enough.

| Status | Means |
|---|---|
| 400 | The request is invalid: a missing or wrong field, `invalid request: …` for JSON that doesn't fit, or a code such as `no_devices` |
| 401 | Not authenticated: `invalid_token` (unknown or revoked), `token_expired`, `user_disabled`, `api_tokens_disabled`, or `unauthenticated` with no credential at all |
| 403 | Authenticated but not allowed: `permission_denied` (the message names the permission), `api_token_not_allowed`, `permission_escalation` |
| 404 | No such thing, or one the caller can't see |
| 409 | The state forbids it: `device_offline`, `device_online`, `install_running` and the like |
| 429 | `rate_limited`; wait the seconds in `Retry-After` |

Unknown tokens count against the client's address like failed sign-ins: 30
in 15 minutes, after which unknown tokens from that address (an IPv6 /64)
get `429` until the oldest failure is 15 minutes old. Valid tokens from it
keep working, so one misconfigured script doesn't stop the other
integrations behind the same address. Behind a reverse
proxy, set `tls.trusted_proxies` so the server sees clients' addresses
rather than the proxy's (see
[self-hosting](self-hosting.md#behind-a-reverse-proxy-proxy)). A revoked
token counts, as the server no longer knows it; an expired one, a disabled
user's, or any token while tokens are turned off doesn't. One-time tokens
(invitation, password reset and setup links, installer authorizations) and
Quick Support codes are counted before the request's body is read, and the
routes that need no sign-in refuse a body over 64 KiB (`413`).

## Lists

Lists come in one of four shapes, each documented with its route:

- **Everything at once**, small enough not to page: devices
  (`/v1/agents`), tags, companies, rules, channels, policies, the toolbox.
- **The newest, up to `limit`**: jobs, script runs, update runs, alerts,
  application changes and wake requests take `limit` (each with its default
  and maximum, such as 50 and 200 for jobs) and return the newest first.
  Alerts add `truncated: true` when more matched; narrow the filters to see
  the rest.
- **Pages with an offset**: the fleet's updates (`/v1/updates/devices`),
  the device search (`/v1/system-info`) and the software searches
  (`/v1/software`, `/v1/software/devices`) take `limit` and `offset` and say
  how many match in `matching`; ask from the next offset until you have
  that many.
- **Pages with a cursor**: the audit log returns `{events, next}`; pass
  `next` as `before` for the next page, until `next` is missing.

Filters are query parameters and combine with AND.

## Examples

These use `$MESHRMM` and `$MESHRMM_TOKEN` from above, and
[`jq`](https://jqlang.org) to pick out fields.

### Devices

```sh
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents" |
  jq '.agents[] | {id, name, platform, connected, company_id, tag_ids, os: .system.os}'
```

`GET /v1/agents` (`devices.view`) returns every enrolled device with
whether its Agent is `connected`, its company, tags and a summary of its
hardware (`system`: operating system, model, serial number, IP addresses),
plus `companies` and `tags` to resolve their IDs. A device's ID
is the `id` other routes take as `{id}` and `device_ids`.

### Enrollment

| Route | |
|---|---|
| `POST /v1/agent-installers` | `devices.enroll`. Send `{platform, company_id}`. The response includes `server`, `install_token` and `expires_at_unix_ms` for the installer, plus `issued_at_unix_ms` and the reserved `device_id` to follow in the device list. The authorization works for one computer within 30 minutes. The device appears only after redemption. |
| `GET /v1/deployment-tokens` | `devices.enroll`. Every [deployment token](devices.md#deployment-tokens), newest first: `id`, `name`, `company_id`, `company_name`, `created_by` (`{id, email}`, `email` `null` once the user is deleted), `created_at`, `expires_at`, `max_uses` (`null` for no limit), `uses`, `last_used_at`, `revoked_at` and `state` (`active`, `expired`, `revoked` or `exhausted`). Never the secret. Revoked and expired tokens stay listed until 30 days after they expire. |
| `POST /v1/deployment-tokens` | Website only, `devices.enroll`. `{name, company_id, expires_in_days, max_uses}`: `name` 1 to 80 characters; `company_id` required; `expires_in_days` 1 to 365, 30 when missing; `max_uses` 1 to 1,000,000, missing or `null` for no limit. `201` with `token` (as listed) and `bootstrap` (`{server, install_token, expires_at_unix_ms}`, what the installers embed), the only time the secret is shown. `404` for an unknown company. |
| `DELETE /v1/deployment-tokens/{id}` | Website only, `devices.enroll`. Revokes the token; `204` again for one already revoked. |
| `POST /v1/agent-installers/redeem` | For the Agent's installer, with the installer authorization or deployment token as its bearer token. Every refusal is `401 installer_rejected`, whichever it was and whyever, and counts against the same per-address limit as other one-time tokens (`429` past it). |

### System information

```sh
DEVICE=<device id>
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/system-info" |
  jq '{os: .os.name, version: .os.version, model: .hardware.model, serial: .hardware.serial_number}'
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/applications" | jq length
# Which devices have Firefox, in which versions:
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/software?q=firefox" | jq
```

`404 not_collected` means the device hasn't sent its first snapshot yet.
`POST /v1/agents/{id}/system-info/refresh` asks an online device for a new
one, which its Agent posts to `POST /v1/agents/{id}/system-info` with its own
credential; that route takes no API token. `GET /v1/system-info`, `/v1/software` and `/v1/software/devices` answer
a page at a time, with how many match.

### Scripts and jobs

A job runs a toolbox script (or sends a file, or scans for or installs
updates) on chosen devices, companies, tagged devices or every device.
Scripts come from the toolbox: the caller's own and shared ones.

```sh
# Find a script, or add one (scripts.run; shared ones need scripts.manage_shared).
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/toolbox" |
  jq '.scripts[] | {id, name, language}'
SCRIPT=$(curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "Uptime", "language": "shell", "body": "uname -sr; uptime", "timeout_seconds": 60}' \
  "$MESHRMM/v1/toolbox/scripts" | jq -r .id)

# Run it on a Mac and a Linux server as root; skip any that are offline.
JOB=$(curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d "{\"script_id\": \"$SCRIPT\", \"run_as\": \"system\", \"target\": \"devices\",
       \"device_ids\": [\"$MAC\", \"$LINUX\"], \"offline\": \"skip\"}" \
  "$MESHRMM/v1/jobs" | jq -r .id)

# Poll until finished_at_unix_ms is set, then read each device's output.
# Devices come 100 at a time; for more, add &after=<the last device_id>.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/jobs/$JOB" |
  jq '{finished_at_unix_ms, counts}'
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/jobs/$JOB/devices" |
  jq '{matching, devices: [.devices[] | {device_name, outcome, detail, exit_code, run_id}]}'
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/script-runs/<run id>" |
  jq '{status, exit_code, stdout, stderr}'
```

```json
{
  "finished_at_unix_ms": 1761100058964,
  "counts": { "total": 2, "succeeded": 2, "failed": 0, "skipped": 0, "…": 0 }
}
{
  "matching": 2,
  "devices": [
    { "device_name": "Ada’s MacBook Air", "outcome": "succeeded", "detail": null, "exit_code": 0, "run_id": "50b9…" },
    { "device_name": "ubuntu-server", "outcome": "succeeded", "detail": null, "exit_code": 0, "run_id": "7759…" }
  ]
}
```

A script's `language` is `powershell` or `cmd` for Windows and `shell` (zsh
on macOS, bash on Linux) for the others. A job skips devices without its
interpreter (`"outcome": "skipped"`, `"detail": "Windows has no Shell
(zsh/bash) interpreter"`), so run one job per language for a mixed fleet. Targeting whole companies, tags or every device
needs `jobs.run_wide` as well. The [automation](automation.md) page covers
outcomes, offline devices, cancelling and scheduled policies.

### Alerts

```sh
# Open and acknowledged alerts, newest first.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/alerts?state=active" |
  jq '.alerts[] | {id, severity, rule_name, device_name, detail, state}'
# Acknowledge one, then resolve it (alerts.respond).
curl -fsS -X POST -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/alerts/<alert id>/acknowledge" | jq .state
curl -fsS -X POST -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/alerts/<alert id>/resolve" | jq .state
# What a device's monitors last found, and an alert's self-healing attempts.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/<device id>/monitors" |
  jq '.[] | {rule_name, passing: .state.passing, detail: .state.detail}'
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/alerts/<alert id>/remediations" |
  jq '.[] | {attempt, action, status, exit_code, detail}'
```

### Tags

```sh
TAG=$(curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "Servers", "color": "blue"}' "$MESHRMM/v1/tags" | jq -r .id)    # tags.manage
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d "{\"device_ids\": [\"$DEVICE\"], \"add\": [\"$TAG\"], \"remove\": []}" \
  "$MESHRMM/v1/device-tags"                                                   # devices.edit
```

Jobs, policies, alert rules and the software and update lists take
`tag_ids` (with `tag_match` `any` or `all`) or `tag=` to work on tagged
devices.

### Custom fields

```sh
# A field for devices and companies, which scripts may read.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"key": "contract_tier", "label": "Contract tier", "type": "dropdown",
       "options": ["Bronze", "Silver", "Gold"], "applies_to": "both", "script_access": "read"}' \
  "$MESHRMM/v1/custom-fields"                                                 # custom_fields.manage
# A company's value, which its devices take, and one device's own.
curl -fsS -X PUT -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"value": "Gold"}' "$MESHRMM/v1/companies/$COMPANY/custom-fields/contract_tier"   # companies.manage
curl -fsS -X PUT -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"value": "Silver"}' "$MESHRMM/v1/agents/$DEVICE/custom-fields/contract_tier"     # devices.edit
# A device's fields, and the devices on Gold.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/custom-fields" |
  jq '.fields[] | {key: .field.key, value, source}'
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" \
  "$MESHRMM/v1/custom-fields/contract_tier/devices?op=equals&value=Gold" | jq .device_ids
```

A field is `{id, key, label, description, type, options, applies_to,
script_access, position, created_at, updated_at}`: `type` is `text`,
`multiline`, `number`, `checkbox`, `date`, `dropdown`, `multi_select`,
`url` or `secret`; `applies_to` `devices`, `companies` or `both`;
`script_access` `none`, `read` or `read_write`. Routes take a field by its
ID or its key. A value is JSON of its field's type: a string, a number,
`true` or `false`, `"YYYY-MM-DD"`, an option, a list of options for a
multi-select; `null` (or an empty string or list) clears it. See
[custom fields](custom-fields.md).

| Route | |
|---|---|
| `GET /v1/custom-fields` | `devices.view`. `{fields}`, in display order. |
| `POST /v1/custom-fields` | `custom_fields.manage`. `{key, label, description?, type, options?, applies_to, script_access?}`; `201` with the field. `409 key_taken`, `409 too_many_fields` (200). |
| `PUT /v1/custom-fields/{field}` | `custom_fields.manage`. `{label, description?, options?, applies_to, script_access}`; the key and type stay. Values of devices or companies it no longer applies to, and options no longer offered, are removed. |
| `DELETE /v1/custom-fields/{field}` | `custom_fields.manage`. Deletes it and its values; `204`. |
| `PUT /v1/custom-fields/order` | `custom_fields.manage`. `{ids}`, every field's ID once (`400 invalid_order`); `{fields}` in the new order. |
| `GET /v1/agents/{id}/custom-fields` | `devices.view`. `{fields}`: each field that applies to devices, as `{field, value, set, source, inherited_from, updated_at, updated_by}`. `source` is `device` or `company` (inherited, with `inherited_from: {id, name}`), or `null` without a value; `updated_by` is `{kind: "user", user_id, name}` or `{kind: "script", run_id, script_name}`. A secret's `value` is always `null`; `set` says whether it has one. |
| `PUT /v1/agents/{id}/custom-fields/{field}` | `devices.edit`. `{value}`; the device's fields as above. `400 invalid_value`. |
| `POST /v1/agents/{id}/custom-fields/{field}/reveal` | `custom_fields.reveal`. A secret's value, the device's own or its company's: `{value, source}`. Recorded in the audit log. `400 not_secret`, `404 no_value`. |
| `GET`, `PUT /v1/companies/{id}/custom-fields[/{field}]`, `POST …/{field}/reveal` | The same for a company's fields that apply to companies; setting needs `companies.manage`. |
| `POST /v1/device-custom-fields` | `devices.edit`. `{field, device_ids, value}`: sets or clears one field on 1 to 1,000 devices (`400 invalid_devices`); `{changed}`. |
| `GET /v1/custom-fields/{field}/devices?op=&value=` | `devices.view`. The devices whose value, their own or their company's, matches: `op` is `equals`, `contains`, `empty` or `not_empty` (`400 invalid_filter` for one the type doesn't take: a secret only takes `empty` and `not_empty`). `{field_id, device_ids, matching}`. |

### Stored credentials

```sh
# A credential every Acme device is offered for credential passthrough.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "Domain admin", "username": "ACME\\admin", "password": "…"}' \
  "$MESHRMM/v1/companies/$COMPANY/credentials"                              # credentials.manage
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/credentials" |
  jq '.credentials[] | {name, username, owner}'
```

A credential is `{id, name, username, owner, company_id, device_id,
created_at, updated_at, updated_by}`, never its password. Listing needs
`credentials.manage` or `credentials.use`, changing `credentials.manage`,
from a role that reaches the owner's company. See
[credential passthrough](credential-passthrough.md#api) for the routes.

### Local administrator passwords

```sh
# Every Acme device gets its own password for a "meshadmin" account on
# macOS and Linux and the built-in Administrator on Windows.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "Acme", "target": "companies", "company_ids": ["'"$COMPANY"'"],
       "unix_account": "meshadmin", "create_account": true, "rotate_after_reveal_hours": 8}' \
  "$MESHRMM/v1/local-admin-passwords/policies"                              # local_admin_passwords.manage
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/local-admin-password" |
  jq '{managed, account, set_at, next_rotation_at, pending}'
curl -fsS -X POST -H "Authorization: Bearer $MESHRMM_TOKEN" \
  "$MESHRMM/v1/agents/$DEVICE/local-admin-password/rotate"                  # reveal or manage
```

A device's status never holds a password, and tokens can't reveal one: that
takes the website. See [local administrator
passwords](local-admin-passwords.md#api) for the routes.

### Updates

```sh
# Pending updates on one device, and a fresh scan.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/updates" |
  jq '{pending: .status.pending, security: .status.security, reboot_pending: .status.reboot_pending,
       updates: [.updates[] | {id, title, category, severity}]}'
curl -fsS -X POST -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/updates/scan"
# Install the security updates, restarting only if needed.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"categories": ["security"], "reboot": "if_required", "reboot_delay_minutes": 15}' \
  "$MESHRMM/v1/agents/$DEVICE/updates/install"
```

An update an [update rule](patch-management.md#update-rules) blocks on the
device is left out, or refused by ID, unless the body has
`"include_blocked": true`.

`GET /v1/updates/devices` pages the devices' summaries, most urgent first,
with filters and the fleet's totals; a job with
`"updates": {"action": "install", …}` installs on many.

### Settings

| Route | |
|---|---|
| `GET /v1/settings` | `settings.manage`. The server's name, the website's idle sign-out and the defaults of remote sessions, terminals, files and update scans. |
| `PATCH /v1/settings` | `settings.manage`. Any of the same fields; one left out stays as it is. `expected` may name fields with the values you last read: if one has changed since, to something else than the request sets, nothing is saved and the answer is `409 settings_changed`. Answers like `GET`; recorded as `settings.update`. |

### Agent rollout

```sh
# Where the Agent release stands, then offer it to a quarter of the devices.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/settings/agent-rollout" |
  jq '{release, mode, percent, paused, devices}'
curl -fsS -X PATCH -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"percent": 25}' "$MESHRMM/v1/settings/agent-rollout"
```

| Route | |
|---|---|
| `GET /v1/settings/agent-rollout` | `settings.manage`. `{release, mode, first_percent, percent, paused, offered_percent, devices, updated_at}`: `release` is the Agent release the server ships (`null` without downloads), `mode` `everyone` or `staged`, `offered_percent` the share of devices without the release that are offered it now (100 for everyone, 0 while paused), and `devices` `{on_release, offered, waiting}`: how many enrolled devices reported the release or newer at their last check, are offered it and don't have it, and aren't offered it yet (`null` without a release). |
| `PATCH /v1/settings/agent-rollout` | `settings.manage`. Any of `{mode, first_percent, percent, paused}`. Percentages are 1 to 100; `percent` and `paused` apply in staged mode only (`400` otherwise). Switching to `staged` starts the current release at `first_percent`, not paused, unless the request says otherwise. Answers like `GET`; recorded as `settings.agent_rollout_update`. |
| `POST /v1/agents/{id}/update-check` | The Agent, with its own credential: `{version}`, its version. `200` with the update manifest: naming the release when the device is offered it or has it, `{"schema_version": 3, "releases": {}}` otherwise and for a deleted device. `401 agent_unauthenticated` for any other credential, `404` without downloads. |

### Server

How the server itself runs: [server settings](self-hosting.md#server-settings).

| Route | |
|---|---|
| `GET /v1/server` | `server.manage`. `settings`, by their paths in the [configuration file](self-hosting.md#configuration-file) (`{"turn.enabled": false, "tls": {…}}`), without those that have their `defaults`; `locked`, what the file or the environment sets, and which of them; `revision`; and `status`: the version, when it started, its certificate, relaying, signing, database, and `refused` (`{at, error}`) when it went back from settings it couldn't start with. A certificate, key or password it was given reads as `{"uploaded": true}`, never its content |
| `PUT /v1/server` | `server.manage`. `{revision, changes, accept_warnings}`: `changes` like `settings`, with `null` for the default. A field that names a file also takes `{"text": …}` or `{"base64": …}`, up to 256 KiB, or `{"uploaded": true}` to keep the one it has. The server tries the changes. `200` with `{saved: false, warnings}` if something may not work: send them again with `accept_warnings`. `202` with `{saved: true, …}` once saved: it restarts, and `status.started_at` changes. `400` for settings that can't work, `409 settings_changed` for an old `revision`, `409 setting_locked`, `409 restarting`, `409 backup_running`. Recorded as `server.update` |

### Backups

The server's own [backups](self-hosting.md#backups).

```sh
# Fail unless the server's backups are in order.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/backups" |
  jq -e '.standing == "ok"'
```

| Route | |
|---|---|
| `GET /v1/backups` | `backups.manage`, as the rest. `standing` is `ok`, `waiting` (none made yet), `failed` (the last one), `overdue` or `not_configured`; `running` the backup being made (`{started_at, requested_by}`) or `null`; `runs` the latest 20 and `last_success` the last that worked (`{id, trigger, requested_by, status, name, size_bytes, error, started_at, finished_at}`); `destinations` where they go; `settings` as below, with `next_run_at` |
| `PUT /v1/backups/settings` | `{enabled, frequency, time, weekday, day_of_month, time_zone, retention_days, channel_ids}`. `frequency` is `daily`, `weekly` (with `weekday`, 1 for Monday to 7) or `monthly` (with `day_of_month`, 1 to 28). `400 invalid_schedule` |
| `POST /v1/backups/run` | Backs up now, in the background: `202`, then follow `running` and `runs`. `409 backup_running` while one is made, `409 backups_not_configured` until someone turns backups on, on the Server page or in the configuration file |

### Applications

```sh
# A device's outdated third-party applications.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/agents/$DEVICE/packages" |
  jq '[.packages[] | select(.available_version) | {source, package_id, version, available_version}]'
# Update two of them (applications.deploy).
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"action": "update", "mode": "only", "packages": ["winget:Mozilla.Firefox", "winget:Git.Git"]}' \
  "$MESHRMM/v1/agents/$DEVICE/application-runs"
```

`GET /v1/packages/outdated` lists a page of the fleet's outdated
applications with how many devices have each outdated, and
`GET /v1/packages/outdated/devices?package=` a page of one's devices; a job
with `"applications": {…}` installs, updates or uninstalls on many, and an
update can run where packages are outdated:

```sh
# The five applications outdated on the most devices.
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" "$MESHRMM/v1/packages/outdated?limit=5" |
  jq '{matching, packages: [.packages[] | {source, package_id, available_version, devices}]}'
# Update Firefox wherever it is outdated (applications.deploy).
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"applications": {"action": "update", "mode": "only", "packages": ["winget:Mozilla.Firefox"]},
       "target": "outdated", "packages": ["winget:Mozilla.Firefox"], "offline": "skip"}' \
  "$MESHRMM/v1/jobs" | jq '{id, target_label, counts}'
```

See [application deployment](application-deployment.md#api).

### Wake-on-LAN

```sh
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d "{\"device_ids\": [\"$DEVICE\"]}" "$MESHRMM/v1/wakes" |
  jq '{wakes: [.wakes[] | {device_id, status, detail}], skipped}'
```

Online Agents on the sleeping device's network send the magic packet; see
[Wake-on-LAN](wake-on-lan.md) for what `status` means and what the device
needs.

### Quick Support

```sh
curl -fsS -H "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{}' "$MESHRMM/v1/quick-support" | jq '{code, link, expires_at}'
```

A code for someone at a computer that isn't enrolled; see
[Quick Support](quick-support.md#api) for the other routes. `403
quick_support_disabled` means the feature is off.

## Webhooks and the API together

The API answers questions; [notification channels](alerts.md#notification-channels)
tell you when to ask. A webhook channel `POST`s JSON to your endpoint when
an alert is raised or resolved (`alert.raised`, `alert.resolved`), or a policy's job fails (`job.failed`), signed with
`X-MeshRMM-Signature` if you give it a secret. A typical integration:

1. Make a webhook channel pointing at the integration, with a secret, and
   choose it on the alert rules (and policies) it should hear about.
2. On each delivery, check the signature and the timestamp, then use the
   IDs in the body (`alert.id` and `alert.device_id`, or a failed job's `job.id`) to read
   more with the API: the device's system information, its pending updates,
   the job's outputs.
3. Act through the API: acknowledge the alert when a ticket is opened,
   resolve it when the ticket closes, run a fixing script as a job, or tag
   the device.

Use a token limited to what the integration does (for a ticketing system,
perhaps `devices.view`, `alerts.view` and `alerts.respond`), so a leak gives
away little, and give it its own name so the audit log says which
integration did what.
