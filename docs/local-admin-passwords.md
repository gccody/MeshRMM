# Local administrator passwords

MeshRMM can give every device its own random password for a local
administrator account, keep it encrypted on the server, and change it on a
schedule, as Windows LAPS does. A technician who needs the account reveals
the password on the device's page, or fills it into a Windows prompt
during a remote session without seeing it.

Why: computers set up from one image, or by hand from one checklist, tend
to share a local administrator password. Whoever learns it from one
computer (a former employee, a phished technician, malware reading a
script) can sign in to all of them, and lateral movement with a shared
local administrator is one of the most common ways an intrusion spreads.
A password per device that changes on its own, and soon after anyone sees
it, limits a leaked password to one computer for a short time.

## Policies

**Manage → Local admin passwords** lists the policies, in order. A
policy says:

- **which devices** it covers: every device, those of chosen companies, or
  those with chosen tags (any or all of them). Devices that join a company
  or get a tag later are covered from then on.
- **which account** it manages: on Windows, the built-in Administrator
  (left blank; found by its relative ID, 500, whatever it was renamed to) or
  a named account; on macOS and Linux, a named account, or none, in which
  case the policy manages nothing on its macOS and Linux devices.
- whether to **create the account** if it's missing, as an administrator
  (Windows: the Administrators group; macOS: `admin`; Linux: `sudo` or
  `wheel`), and whether to **enable it** if it's disabled. Off, a disabled
  account gets its new password and stays disabled: Windows ships its
  built-in Administrator disabled, and a password kept ready for when
  someone enables it is still worth having. On Windows, a policy that
  creates the account also adds an existing one to Administrators if it
  isn't in it, so an account whose creation was cut short is completed.
- the **password**: 14 to 64 characters (20 by default) of letters, digits
  and symbols, letters and digits, or letters and digits that are easy to
  read aloud (without `I l 1 O o 0`). Every password has at least one of
  each kind its set has. The symbols are `!#$%&()*+,-./:;<=>?@[]^_{|}~`:
  no space, quote, backslash or backtick, which shells, prompts and
  people get wrong.
- how often to **rotate** it: every 1 to 365 days (30 by default), and
  optionally **1 to 168 hours after a reveal** or a fill.

A policy can be disabled without deleting it; a disabled policy covers
nothing.

### A device covered by more than one policy

The first enabled policy in the list that covers a device manages it,
alone. Move policies up and down to choose: put narrow ones (a company with
its own account name) above broad ones (every device).

If that first policy manages no macOS or Linux account, its macOS and Linux
devices are not managed, even when a later policy would manage them. The
order means the same thing on every platform, and a policy never silently
hands a device to another one. To manage those devices, give the first
policy a macOS and Linux account, or put the other policy first.

A device no policy covers any more, or whose policy was deleted, keeps the
password it has, and it stays on the server to reveal. Nothing rotates it
until a policy covers the device again.

## How a password is changed

The server generates every password, from the operating system's secure
random source, with no bias towards any character. It encrypts it with the
instance key (AES-256-GCM, bound to the device and the rotation, so a value
copied to another device or row doesn't decrypt) before anything else
happens. Plaintext is never written to the database, the audit log or a
log file, on the server or the Agent.

Changing a password on a computer that may go offline at any moment can go
wrong in a way that matters: if the server lost track of which password the
device has, nobody could sign in with the account. So a rotation is a
two-phase commit:

1. **Commit, then send.** The server stores the new password as the
   device's *pending* password, with a history entry, in one transaction.
   Only then does it send it to the Agent over its control connection
   (TLS). The current password stays as it is.
2. **Confirmed: promote.** The Agent sets it and reports how it went. The
   result is kept on disk (the Agent's outbox) until the server takes it,
   so it survives an Agent restart or a dropped connection. When the Agent
   reports success, the pending password becomes the current one and the
   old one is deleted, unless it was another account's
   ([below](#when-the-account-changes)).
3. **Failed: discard.** When the only attempt fails (a password policy on
   the computer refused it, the account is missing and the policy doesn't
   create it), the pending password is deleted. The current one is still
   the one in force. The error shows on the device's page, and the server
   tries again later.
4. **No answer: keep both.** When the Agent never answers (the connection
   dropped, it restarted before it kept the result, it took more than ten
   minutes), the server can't know which password the device has. It keeps
   both, marks the outcome *unconfirmed*, and sends the *same* pending
   password again: at once when the Agent reconnects, otherwise with
   backoff. Setting a password twice is harmless. A failure now no longer
   discards the pending password, because an earlier attempt may have set
   it. Only a success ends this, and then the pending password becomes
   current.

While a password is pending, a reveal shows both, says which is which, and
says the device has one of them; the viewer's key menu offers both. Only
one rotation is in flight per device, so there are never more than two for
the managed account.

### When the account changes

When a policy manages another account from now on, or another policy with
another account covers the device, the account managed before stays on the
computer, still an administrator, with the last password it was given.
MeshRMM neither changes that password again nor removes the account, so it
keeps the password, sealed like the others, once the new account's first
one is confirmed. A reveal shows it too, as `former`, and the device's page
lists the account as **No longer managed**.

It is kept until the account is managed again and has a new password, the
device is deleted, or someone with `local_admin_passwords.manage` chooses
**Dismiss**, such as after deleting the account on the computer. Dismissing
only forgets the password; the account doesn't change. The built-in
Administrator is one account whatever it was renamed to, and Windows
account names are the same in any case.

### When rotations start

Every minute the server looks at the connected devices. A device gets a
new password when:

- it has none yet (`initial`);
- someone asked for one (`manual`), with **Rotate now** on its page;
- its policy changed what it sets (the account, creating or enabling it,
  the length or the characters) or another policy covers it now
  (`policy_change`). Renaming a policy, changing which devices it covers or
  how often it rotates doesn't rotate anything by itself;
- the policy's time after a reveal or a fill passed (`after_reveal`);
- its password is older than the policy's interval (`schedule`).

A device that's offline gets its rotation within a minute of connecting.
After a failure the server waits 15 minutes, doubling with each failure in
a row up to a day, before it tries again; **Rotate now** skips the wait.
A rotation someone asked for that fails is tried again after the wait.

### After a reveal

With **Rotate after a reveal** set, revealing a password, or filling it
into a prompt, schedules a rotation that many hours later. A later reveal
doesn't put it off. A pending password that was revealed while it waited is
rotated too once it's confirmed; one nobody saw isn't.

## Revealing and rotating

The device's page shows a **Local admin password** section to those who may
see it: the account, the policy, when the password was last changed and
when it will be next, a rotation in flight or the last error, and the
rotation history (when, why, who asked, the outcome and how many attempts).

- **Reveal** shows the password with a **Copy** button for a minute, with
  those of accounts [no longer managed](#when-the-account-changes). Each
  reveal is recorded in the audit log, and with the policy's setting it
  schedules a rotation.
- **Rotate now** asks for a new password. A device that's offline gets it
  when it connects. While a rotation waits for its answer, it's refused
  (`409 rotation_in_progress`); while one is unconfirmed, the pending
  password is sent again instead of starting another.

### Filling it into a prompt

With [credential passthrough](credential-passthrough.md) on, the viewer's
key menu offers **Managed local administrator** on a device that has a
managed password, as `.\Administrator` or `.\` and the account's name on
Windows and as the account's name on a Mac or Linux computer, and
**Managed local administrator (unconfirmed new password)** while one is
pending. Filling works as for stored credentials and needs the same:
the setting and `credentials.use` for the device's company, not the
permission to reveal, since the technician never sees the password. A
fill is recorded as `credential.fill` with `"owner": "local_admin"`, and
counts as a reveal for **Rotate after a reveal**.

## Permissions

| Permission | Reach | Grants |
| --- | --- | --- |
| `local_admin_passwords.reveal` | Company | Reveal the password of devices in the role's companies; see their status and the policies; rotate them now. |
| `local_admin_passwords.manage` | Instance | Add, change, reorder and delete policies; see every device's status and rotate any of them now; dismiss the password of an account no longer managed. Never reveals a password. |

Revealing is apart from managing so that those who decide the policies
needn't be able to read every password, and a technician limited to some
companies can reveal theirs and no one else's. A device out of a user's
reach is not found (`404`), as with every other device route.

API tokens may read the policies and a device's status and rotate
passwords, but never reveal one (`403 api_token_not_allowed`): a token
kept in a script or a CI system shouldn't be able to read every local
administrator password in the fleet. Reveal on the website, where each one
is recorded against a person.

## Audit

- `local_admin_password.reveal`, on the device, with its name, the
  accounts and rotation IDs shown, whether both passwords were shown
  (`in_doubt`), and when it will be rotated because of it (`rotate_at`).
  Never a password.
- `local_admin_password.dismiss`, on the device, with its name and the
  rotation that had set the password dismissed.
- `local_admin_password.rotate`, on the device, when someone asks for a
  rotation, with the policy.
- `local_admin_policy.create`, `local_admin_policy.update` (with whether
  it rotates the devices, and the name it had before if it changed),
  `local_admin_policy.delete` and `local_admin_policy.reorder`.
- `credential.fill` with `"owner": "local_admin"` and `"unconfirmed"` for
  a fill.

Scheduled and automatic rotations are not audit events; each device's
rotation history keeps them.

## Platforms

| | Windows | macOS | Linux |
|---|---|---|---|
| Built-in Administrator, found by RID 500 | Yes | No such account | No such account |
| Named account | Yes | Yes | Yes |
| Create the account if missing | `NetUserAdd`, then Administrators by its SID | `dscl`, then `admin` | `useradd`, then `sudo` or `wheel` |
| Set the password | `NetUserSetInfo` level 1003 | `dscl` reading from standard input | `chpasswd` reading from standard input |
| Enable a disabled account (if the policy says) | Clears `UF_ACCOUNTDISABLE` | `pwpolicy -enableuser` | `chage --expiredate -1` |
| Refused | Domain controllers | Accounts with a SecureToken | `root` |

- **Windows.** The Agent runs as LocalSystem and uses the NetUser API.
  The Administrators group is looked up by its well-known SID
  (`S-1-5-32-544`), never by its name, which Windows translates
  ("Administratoren", "Administrateurs"). A new account's password never
  expires (MeshRMM rotates it). Windows's own password policy still
  applies to the password: a long one of letters, digits and symbols
  passes any common policy, but the shortest lengths with **Letters and
  digits** may not pass one that requires symbols. On a **domain
  controller** the Agent refuses: it has no local accounts, so the NetUser
  API would change domain accounts, and RID 500 is the domain's
  Administrator. Don't let Windows LAPS manage the same account; the two
  would overwrite each other's passwords.
- **macOS.** The account is a local one (`/Local/Default`). The password
  goes to `dscl` on its standard input, never in a program's arguments,
  and the account's password hash is read before and after, so a password
  `dscl` silently didn't set is reported as a failure, never taken as set.
  An account with a **SecureToken** (any account that can unlock FileVault,
  and usually the first account made on the Mac) is refused: the Agent can
  set its password only as root, without the old one, which would leave
  FileVault and the login keychain with the old one, and the account
  couldn't unlock the disk at startup. Manage a dedicated account the
  policy creates; the Agent creates it without a SecureToken. macOS may
  give an account a SecureToken when it first signs in at the login window
  while no other account has one; on a Mac in that state the managed
  account's password can't be rotated afterwards (the Agent refuses and
  says why), so sign in with the Mac's own administrator first.
- **Linux.** The account is a local one in `/etc/passwd`; accounts from a
  directory (LDAP, SSSD) aren't managed. The password goes to `chpasswd` on
  its standard input. `chpasswd` replaces the whole hash, which clears a `!`
  lock, so a locked account is locked again afterwards unless the policy
  enables it. The account becomes an administrator through the `sudo` group
  (Debian, Ubuntu) or `wheel` (Fedora, RHEL, SUSE, Arch), whichever the
  system has.

On every platform the Agent checks the request before running anything (the
password is one the server could have generated, the account name follows
the platform's rules), runs one at a time, and overwrites its copies of the
password in memory once used.

## API

A policy as the API gives it:

```json
{
  "id": "0b6f…",
  "name": "Workstations",
  "position": 0,
  "enabled": true,
  "target": "companies",
  "company_ids": ["5c1d…"],
  "tag_ids": [],
  "tag_match": "any",
  "device_ids": [],
  "target_names": "Acme",
  "windows_account": null,
  "unix_account": "meshadmin",
  "create_account": true,
  "enable_account": false,
  "password_length": 20,
  "character_set": "complex",
  "rotation_days": 30,
  "rotate_after_reveal_hours": 8,
  "revision": 1,
  "created_at": 1764750000000,
  "updated_at": 1764750000000
}
```

`target` is `all`, `companies` or `tags`; `character_set` is `complex`,
`alphanumeric` or `readable`; `windows_account: null` is the built-in
Administrator and `unix_account: null` manages no macOS or Linux account;
`rotate_after_reveal_hours: null` doesn't rotate after a reveal. `revision`
goes up when a change rotates the policy's devices. Times are milliseconds
since the Unix epoch.

| Route | Needs | Does |
|---|---|---|
| `GET /v1/local-admin-passwords/policies` | reveal or manage | `{ "policies": [...] }`, in order |
| `POST /v1/local-admin-passwords/policies` | manage | Adds one, last. `201` with it. |
| `PUT /v1/local-admin-passwords/policies/{id}` | manage | Changes one. `200` with it. |
| `DELETE /v1/local-admin-passwords/policies/{id}` | manage | `204` |
| `PUT /v1/local-admin-passwords/policies/order` | manage | `{ "ids": [...] }`, each policy once. `200` with the policies. |
| `GET /v1/agents/{id}/local-admin-password` | reveal or manage | The device's status, below. Never a password. |
| `POST /v1/agents/{id}/local-admin-password/reveal` | reveal; website only | `{ "passwords": [{ "rotation_id", "account", "password", "state", "since" }], "in_doubt", "rotate_at" }`. `state` is `current`, `pending` or `former`. `404 no_password` before the device has one. |
| `DELETE /v1/agents/{id}/local-admin-password/former/{rotation_id}` | manage | Forgets the last password of an account no longer managed. `204`, or `404 no_password` if there is none. |
| `POST /v1/agents/{id}/local-admin-password/rotate` | reveal or manage | `202` with the status. `409 not_managed` when no policy manages an account on the device, `409 rotation_in_progress` while one waits for its answer. |

A policy's body takes the fields above but `id`, `position`, `revision`,
`target_names` and the times; everything but `name` and `target` has the
default shown in [Policies](#policies). A value that doesn't fit is `400
invalid_policy`, a name in use `409 name_taken`, an order that doesn't
name each policy once `400 invalid_order`, a missing policy `404
policy_not_found`.

A device's status:

```json
{
  "managed": true,
  "unmanaged_reason": null,
  "policy": { "id": "0b6f…", "name": "Workstations" },
  "platform": "windows",
  "policy_account": null,
  "character_set": "complex",
  "account": "Administrator",
  "has_password": true,
  "set_at": 1764750000000,
  "next_rotation_at": 1767342000000,
  "pending": null,
  "requested_at": null,
  "rotate_after_reveal_at": null,
  "failures": 0,
  "retry_at": null,
  "last_error": null,
  "former_accounts": [
    { "rotation_id": "…", "account": "helpdesk",
      "set_at": 1764700000000, "replaced_at": 1764750000000 }
  ],
  "history": [
    { "id": "…", "reason": "initial", "requested_by": null, "account": "Administrator",
      "outcome": "set", "error": null, "attempts": 1,
      "started_at": 1764749990000, "finished_at": 1764750000000 }
  ]
}
```

`unmanaged_reason` is `no_policy` or `no_account` (the first policy
covering the device manages no macOS or Linux account). `pending` is
`{ rotation_id, state, account, sent_at }` while a rotation is in flight,
`state` being `sent` (waiting for its answer) or `unknown` (unanswered and
being sent again). `former_accounts` are those [no longer
managed](#when-the-account-changes), the latest first. A history entry's `outcome` is `sent`, `unknown`, `set`
or `failed`; the latest 25 are listed.

The Agent reports with its own credential:
`POST /v1/agents/{id}/local-admin-rotations/{rotation_id}/result` with
`{ "outcome": "set", "account": "Administrator" }` or
`{ "outcome": "failed", "error": "…" }`. A result the server already has is
answered `204` again, since the Agent sends again a result whose answer it
never got.

## How it's built

- `crates/protocol-types/src/local_admin.rs`: password generation
  (rejection sampling over the character set, so every character is
  equally likely), the checks of passwords and account names, and the
  request and result; the request's `Debug` leaves the password out.
  `AgentCommand::SetLocalAdminPassword` carries it.
- `server/src/local_admin/policies.rs`: policies, their checks and which
  one manages a device. `server/src/local_admin/mod.rs`: the engine (a pass
  every minute, and on connect), the two-phase commit, reveals, fills and
  each device's status. `server/src/api/local_admin.rs`: the routes;
  `server/src/api/remote.rs` offers the managed password to sessions.
  Tables `local_admin_policies`, `local_admin_policy_companies`,
  `local_admin_policy_tags`, `local_admin_devices` (one row per device:
  the current and pending passwords, sealed, and the retry state),
  `local_admin_former_accounts` (the last password, sealed, of each account
  managed before) and `local_admin_rotations` (the history).
- `agent/src/remote/local_admin.rs` and its `windows.rs`, `macos.rs`,
  `linux.rs` and `unix.rs`: setting the password; the result goes through
  `agent/src/remote/outbox.rs`.
- `dashboard/features/local-admin-passwords/`: the policies page and the
  device page's section.

## Tests

- `cargo test -p meshrmm-server --test integration local_admin_passwords::`, on SQLite
  and PostgreSQL: policies and who may change them, which policy manages a
  device, a rotation confirmed, failed, and unanswered with both passwords
  kept and the same one sent again, rotations on schedule, after a reveal
  and after a policy change, the last password of an account no longer
  managed, company-limited roles, API tokens, the audit
  log (never a password), and filling the managed password into a session.
- `cargo test -p meshrmm-protocol-types local_admin`: password generation
  and the checks.
- `cargo test -p meshrmm-agent local_admin`: the commands the Linux and
  macOS Agents run, with the password on standard input and never in
  arguments, on every platform. On Windows also the built-in Administrator
  and the Administrators group, and, with `-- --ignored` as an
  administrator, a live test that creates a throwaway account, checks it
  joined Administrators, sets passwords and signs in with them, leaves a
  disabled account disabled unless told to enable it, and deletes it.
- `npm test` in `dashboard`.
