# Credential passthrough

Credential passthrough lets a technician sign in to a Windows computer, or
answer a User Account Control (UAC) prompt, with a username and password
that MeshRMM keeps for the computer or its company, without seeing the
password. The technician picks the credential from the viewer's key menu
during a remote session; the server sends it to the Agent, which fills the
Windows prompt the session shows. The password never reaches the viewer,
the website or the technician's computer.

The managed local administrator password of a device a [local
administrator password](local-admin-passwords.md) policy covers is offered
the same way, without being stored as a credential: see [filling
it](local-admin-passwords.md#filling-it-into-a-windows-prompt).

It complements [credential autofill](credential-autofill.md), where the
person at the computer types their own Windows credentials into a dialog
and the Agent keeps them on the computer. Passthrough credentials are the
MSP's: a local administrator account, a domain administrator, a break-glass
account, kept centrally and offered on every device they apply to.

## What it needs

Three things, all of which must hold when a fill is asked for:

1. **The setting.** **Settings → Remote sessions → Allow credential
   passthrough**, off by default. Turning it off stops every fill at once;
   the stored credentials stay.
2. **The permission.** `credentials.use`, from a role that reaches the
   device's company. No role but Administrator has it until it is granted.
3. **A credential** for the device: one of its own, or one of its
   company's. A device in no company has only its own.

The device must be a Windows computer, and the session must be on a
desktop where the Agent can fill prompts: an installed-service session on
the console or a Remote Desktop session, not the background desktop.

## Storing credentials

A credential has:

- a **name**, up to 80 characters, unique (ignoring case) among its
  owner's credentials: "Local admin", "Domain admin";
- a **username**, as Windows takes it: `.\Administrator` for a local
  account, `CONTOSO\admin` or `admin@contoso.com` for a domain account. Up
  to 513 UTF-16 code units, the longest a Windows prompt holds, with no
  control characters;
- a **password**, up to 256 UTF-16 code units, not empty, without a NUL.

A company's credentials (on its page, `/company?id=…`, **Credentials**)
are offered on all of its devices. A device's own credentials (on its
page, **Credentials**) are offered on it alone, listed before its
company's. A device moved to another company is offered the new company's.
Deleting a company or a device deletes its credentials.

Adding, changing and deleting credentials needs **`credentials.manage`**
from a role that reaches the company (for a device, the device's company).
Its holders and those with `credentials.use` see the names and usernames.
Nobody sees a password again once it is saved: not in the website, the
API, the audit log or the viewer. Changing a credential keeps its password
unless a new one is given.

Passwords are encrypted at rest with the instance key (AES-256-GCM, bound
to the credential's ID, so a value copied to another row doesn't decrypt),
like the server's other secrets (see `server/src/secrets.rs`). They are
decrypted only to send one to an Agent for a fill.

## Filling a prompt

In a session with a Windows device, the viewer's key menu lists the
credentials the technician may fill under **Fill a stored credential**, each
as its name and username, the device's own first. An entry is enabled while
a supported sign-in or UAC password prompt shows on the session's desktop,
the same prompts [credential autofill](credential-autofill.md) accepts:
the Windows sign-in and lock screen (`LogonUI.exe`) and UAC credential
prompts (`consent.exe`), with Windows's own password provider, not a PIN,
smart card or third-party provider. When the session can't use stored
credentials the menu says why instead (passthrough is off, the technician
lacks the permission, or the device isn't a Windows computer).

Choosing one:

1. The viewer asks the server, with the session's token
   (`POST /v1/remote/sessions/{id}/credentials/{credential_id}/fill`).
2. The server checks that the session is live, its technician is still
   enabled and has `credentials.use` for the device's company, passthrough
   is on, and the credential belongs to the device or its current company.
   It records `credential.fill` in the audit log and sends the username and
   password to the Agent over its control connection (TLS), as a remote tool
   request for that session.
3. The Agent's service checks that the session is its active one and is not
   on the background desktop, and that a supported prompt shows. It encrypts
   the credential with DPAPI for the LocalSystem account at once and hands
   only that ciphertext to the session's input helper, as autofill does,
   then wipes its plaintext copy. The helper decrypts it, checks the prompt
   again and fills its fields through UI Automation, and wipes its copies.
4. The key icon's tooltip says whether Windows took it. Review the account
   and select **Sign in** (or **Yes**) yourself: nothing is submitted for
   you.

If the prompt has a username field (**Other user** on the sign-in screen,
or a UAC prompt for a standard user), both fields are filled. Otherwise
only the password is, so choose the right account on the sign-in screen
first, or **Other user** for a domain account.

Each fill is one request: nothing is retried, and the Agent keeps nothing
afterwards. Windows's own sign-in rules still apply: lockout after failed
attempts, account restrictions, and a reachable domain controller (or
cached credentials) for a domain account.

## Audit

- `credential.create`, `credential.update` and `credential.delete`, on the
  company or device, with the credential's ID, name, username, owner and
  the owner's name, and for an update whether the password changed and the
  name and username it had before, if they changed. Never the password.
- `credential.fill`, on the device, with the credential's ID, name,
  username and owner, and the session's ID. It is recorded when the server sends the
  fill, whether Windows then accepts the credential or not.

## API

Credentials as the website and the API see them:

```json
{
  "id": "0b6f…",
  "name": "Local admin",
  "username": ".\\Administrator",
  "owner": "company",
  "company_id": "5c1d…",
  "device_id": null,
  "created_at": 1764750000000,
  "updated_at": 1764750000000,
  "updated_by": { "user_id": "a1b2…", "name": "Ada Lovelace" }
}
```

`owner` is `device` or `company`; `company_id` or `device_id` names it and
the other is `null`. `updated_by` is `null` once its user is deleted. Times
are milliseconds since the Unix epoch.

| Route | Needs | Does |
|---|---|---|
| `GET /v1/companies/{id}/credentials` | `credentials.manage` or `credentials.use` | `{ "credentials": [...] }`, by name |
| `POST /v1/companies/{id}/credentials` | `credentials.manage` | Adds one: `{ "name", "username", "password" }`. `201` with it. |
| `GET /v1/agents/{id}/credentials` | `credentials.manage` or `credentials.use` | The device's own, by name, then its company's |
| `POST /v1/agents/{id}/credentials` | `credentials.manage` | Adds one of the device's own |
| `PUT /v1/credentials/{id}` | `credentials.manage` | Changes `name` and `username`, and the password when `password` is a string; `null` or leaving it out keeps it. `200` with it. |
| `DELETE /v1/credentials/{id}` | `credentials.manage` | `204` |

Each needs the permission from a role that reaches the owner's company
(for a device, its company); otherwise the device or company is not found
(`404`), as is a credential out of reach (`404` with the code
`credential_not_found`). A name already in use is `409` with the code `name_taken`. A
value that doesn't fit is `400` with the code `invalid_credential`. Names
and usernames are trimmed; passwords are kept as given.

The viewer's routes take the session's token (`Authorization: Bearer`),
not a website session or API token:

| Route | Does |
|---|---|
| `GET /v1/remote/sessions/{id}/credentials` | `{ "unavailable": "…" }` when the session can't fill stored credentials, otherwise `{ "credentials": [{ "id", "name", "username", "owner" }] }` |
| `POST /v1/remote/sessions/{id}/credentials/{credential_id}/fill` | `204` once the Agent has handed it to the session's prompt. `409` with `prompt_unavailable` when no supported prompt shows or the session is on the background desktop, `403` with `passthrough_disabled` or `permission_denied`, `404` with `credential_not_found` for a credential the device isn't offered, and the remote tools' `device_offline`, `device_busy` and `device_timeout` |

The setting is `credential_passthrough` in `GET` and `PATCH /v1/settings`,
under `settings.manage`.

## How it's built

- `crates/protocol-types/src/credentials.rs`: the viewer's listing and the
  `CredentialFill` the server sends, whose `Debug` leaves the password out,
  and the checks of usernames and passwords.
  `ToolOperation::FillCredential` and `ToolReply::CredentialFilled` carry
  it over the remote tools' request and answer
  (`server/src/tools/mod.rs`).
- `server/src/credentials.rs`: the store, sealing passwords and who may
  see and change what; `server/src/api/credentials.rs`: the website's
  routes; `server/src/api/remote.rs`: the session's listing and fill.
  Table `stored_credentials`; setting `settings.credential_passthrough`.
- `agent/src/remote/mod.rs` takes a fill for the active session and hands
  it to the session's input controller (`ScreenInput::fill_credential`),
  which `agent/src/remote/capture_helper/input_controller.rs` seals with
  `agent/src/remote/credentials.rs` and sends to the input helper.
  `CredentialState::prompt_ready` tells the viewer a prompt shows.
- `remote/src/stored_credentials.rs`: the viewer's listing and fills;
  `remote/src/toolbar/menu.rs` builds the key menu.
- `dashboard/features/credentials/`: the **Credentials** sections and the
  setting.

## Tests

- `cargo test -p meshrmm-server --test credentials`, on SQLite and
  PostgreSQL: who may list, add, change and delete credentials, passwords
  sealed in the database and never returned or audited, the session's
  listing and its reasons, and fills: refused without the setting, the
  permission, a live session or a credential the device is offered, and
  sent to the Agent otherwise.
- `cargo test -p meshrmm-agent credentials` on Windows: sealing a
  credential into the prompt's layout and refusing ones that don't fit.
- `cargo test -p meshrmm-remote toolbar`: the key menu.
- `npm test` in `dashboard`.
