# Credential passthrough

Credential passthrough lets a technician sign in to a computer, unlock it,
or answer a Windows User Account Control (UAC) prompt, a macOS
authorization dialog or a Linux polkit dialog, with a username and password
that MeshRMM keeps for the computer or its company, without seeing the
password. The technician picks the credential from the viewer's key menu
during a remote session; the server sends it to the Agent, which fills the
password prompt the session shows. The password never reaches the viewer,
the website or the technician's computer.

The managed local administrator password of a device a [local
administrator password](local-admin-passwords.md) policy covers is offered
the same way, without being stored as a credential: see [filling
it](local-admin-passwords.md#filling-it-into-a-prompt).

It complements [credential autofill](credential-autofill.md), where the
person at the computer types their own credentials into a dialog and the
Agent keeps them on the computer. Passthrough credentials are the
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

The session must be one of the installed Agent, on a desktop where it can
fill prompts: on Windows the console or a Remote Desktop session, not the
background desktop; on a Mac or Linux computer the console's session,
including its login screen.

## Storing credentials

A credential has:

- a **name**, up to 80 characters, unique (ignoring case) among its
  owner's credentials: "Local admin", "Domain admin";
- a **username**, as Windows takes it: `.\Administrator` for a local
  account, `CONTOSO\admin` or `admin@contoso.com` for a domain account. A
  Mac or Linux computer gets `.\name` as `name`, so one local account's
  credential serves every platform. Up to 513 UTF-16 code units, the
  longest a Windows prompt holds, with no control characters;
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

In a session, the viewer's key menu lists the credentials the technician
may fill under **Fill a stored credential**, each as its name and username,
the device's own first. An entry is enabled while a supported password
prompt shows in the session (see below). When the session can't use stored
credentials the menu says why instead (passthrough is off, or the
technician lacks `credentials.use` or `sessions.control`).

Choosing one:

1. The viewer asks the server, with the session's token
   (`POST /v1/remote/sessions/{id}/credentials/{credential_id}/fill`).
2. The server checks that the session is live, its technician is still
   enabled and has `credentials.use` and `sessions.control` for the
   device's company, passthrough is on, and the credential belongs to the device or its current company.
   It records `credential.fill` in the audit log and sends the username and
   password to the Agent over its control connection (TLS), as a remote tool
   request for that session.
3. The Agent checks that the session is its active one and that a
   supported prompt shows, and fills it as below. Nothing keeps the
   credential afterwards, and the copies the Agent made are wiped.
4. The key icon's tooltip says whether the prompt took it. Review the
   account and submit the prompt yourself: nothing is submitted for you.

Each fill is one request: nothing is retried. The operating system's own
sign-in rules still apply: lockout after failed attempts, account
restrictions, and a reachable domain controller (or cached credentials)
for a domain account.

The credential only ever goes into the password field of a prompt the
operating system itself shows, found and checked through its accessibility
interface and set on that field directly. It is never typed as keystrokes,
so a chat window or a document that has the focus can't receive it.

### Windows

The Windows sign-in and lock screen (`LogonUI.exe`) and UAC credential
prompts (`consent.exe`), with Windows's own password provider, not a PIN,
smart card or third-party provider: the same prompts [credential
autofill](credential-autofill.md) accepts. The session can't be on the
background desktop.

The service encrypts the credential with DPAPI for the LocalSystem account
at once and hands only that ciphertext to the session's input helper, as
autofill does, then wipes its plaintext copy. The helper decrypts it,
checks the prompt again and fills its fields through UI Automation.

If the prompt has a username field (**Other user** on the sign-in screen,
or a UAC prompt for a standard user), both fields are filled. Otherwise
only the password is, so choose the right account on the sign-in screen
first, or **Other user** for a domain account.

### macOS

The login window and lock screen (`loginwindow`) and authorization dialogs,
such as "System Settings wants to make changes" (`SecurityAgent` and
`authorizationhost`). A prompt is a process with a window on screen whose
executable is one of those three on the sealed system volume, which nothing
else can write. Its password field is its one enabled secure text field
whose value the Accessibility API lets the Agent set; a dialog with several,
as when changing a password, is refused.

The coordinator hands the credential to the session's helper over their
socket. It admits only processes that run its own code
([macOS Agent](macos-agent.md#processes)), and counts a helper as the login
window's only if it runs as root. The helper
checks the prompt again, sets the fields' values through the Accessibility
permission it already has, and wipes its copies. A text field beside the
password in the same window, as in an authorization dialog or the login
window's **Other…**, gets the username; otherwise choose the account first.

On macOS 27 this has filled an authorization dialog. It can't fill the login
window there, whose helper doesn't run
([macOS Agent](macos-agent.md#what-doesnt-work-yet)), and the lock screen
hasn't been tried.

### Linux

- **Login screens:** GDM's, SDDM's and LightDM's (`sddm-greeter`,
  `lightdm-gtk-greeter`, `slick-greeter`), and greetd's graphical greeters
  (`gtkgreet`, `regreet`).
- **Lock screens:** GNOME's.
- **Screen lockers** of wlroots compositors and Hyprland (`swaylock`,
  `gtklock`, `hyprlock`, `waylock`), of X11 (`i3lock`, `xsecurelock`),
  and KDE Plasma's lock screen (`kscreenlocker_greet`) on Wayland and X11,
  which are typed into instead (see below).
- **polkit dialogs** of an agent in a process of its own: GNOME's
  (`polkit-gnome-authentication-agent-1`, as Xfce and others use), KDE's
  and MATE's.

The session's helper finds the prompt on the session's AT-SPI
accessibility bus, which screen readers use. A prompt is an application
there that the bus daemon says is a process of the session's own user (the
greeter's, at the login screen), running one of those programs from a file
that root owns and nobody else can change, in a folder likewise. Its
password field is its one object of the password-text role that shows and
takes text; the helper sets the text through the AT-SPI EditableText
interface. A text field beside it in the same window gets the username.

GNOME Shell shows polkit's dialog itself, alike the keyring's password
prompt, which any program in the session may open and which hands what is
typed back to that program, and the shell's prompts for Wi-Fi passwords and
encrypted disks. They can't be told apart, so on GNOME only the login and
lock screens, which are not dialogs, are filled; type a password into
GNOME's polkit dialog yourself. GDM asks for the name and then the password
in the same place: type the name, then fill the password. gtkgreet does the
same: its first page holds the name and the session to start, its second
the password alone.

gtkgreet, in cage and in sway, has been filled on Ubuntu 26.04 (gtkgreet
0.8, greetd 0.10.3), and so has ReGreet 0.5.0, which Ubuntu doesn't package,
built from source and run in sway. In cage it couldn't start GTK there.

SDDM draws its login screen on every monitor, a window with a password
field on each. Only the window on the monitor that has the keyboard is
active, and only its fields are filled.

swaylock and the other `ext-session-lock` lockers, and i3lock and
xsecurelock on X11, draw their prompt themselves and aren't on the
accessibility bus, so the Agent types the password into them instead. So
it does into Plasma's lock screen, which joins the bus only while a screen
reader is on and, like KWin, keeps the user's other processes from reading
its executable and environment, so it can't be told from any other program
there. The session's helper counts a locker as the prompt only when all of
these hold:

- the process's name is one of those programs', and the program locks this
  kind of session: the `ext-session-lock` lockers Wayland's, i3lock and
  xsecurelock X11's;
- it runs as the session's user;
- it has run for at least a second, so one that is starting or is about to
  exit doesn't count;
- for the other lockers: it runs from a file that root owns and nobody
  else can change, and is connected to the session's own display server:
  its `WAYLAND_DISPLAY` names the helper's socket or its `DISPLAY` the
  helper's display, or, when its environment can't be read, its cgroup is
  the session's logind scope;
- for Plasma's lock screen: the session's KWin started it on Wayland, its
  ksmserver on X11, and logind has the session locked, which they tell it.

A locker takes all of the keyboard input while it locks, so nothing else
can receive what is typed. The helper plans the password's keys in the
keymap they will be read with, and refuses a password that the keymap can't
type without remapping a key. The coordinator, as root, then checks the
plan against the password: no control characters, every character planned,
and no more strokes than two for each character. It also checks the
locker's process itself (`agent/src/remote/linux/screen_locker.rs`):

- it runs one of those programs from a file that root owns and nobody else
  can change, as the session's user;
- when its environment names a logind session, it is the helper's;
- the program locks the kind of display server the helper serves;
- the display server its environment names is the helper's, unless KWin
  handed it its connection (`WAYLAND_SOCKET`), as KWin does Plasma's lock
  screen; an X11 locker must name its display.

It then clears whatever the locker holds, types the password's keys and
presses Enter: through the uinput virtual keyboard on the console, and off
it, where uinput doesn't reach, through the session's helper, into the
session's own display server: XTEST on X11, a `zwp_virtual_keyboard_v1`
on sway and Hyprland, KWin's `org_kde_kwin_fake_input`. The virtual
keyboard carries a keymap of the helper's own, the session's where the
compositor has one, and its keys are planned in that keymap, so a headless
compositor with no keyboard of its own is typed into too. Escape clears
swaylock, hyprlock, waylock, i3lock and xsecurelock; xsecurelock's Escape
closes its prompt, and the next key opens it again, empty. gtklock's field
is a GTK entry that Escape leaves as it is, so the coordinator presses End,
Shift+Home and Backspace. On Plasma's lock screen Escape hides the prompt
and turns the screens off, and the first key after the prompt faded out
only wakes it, so the coordinator presses End twice more first. These keys
type nothing and mean the same in every layout. Only a technician's
request types, as with every other fill.

Unlocked this way on Ubuntu 26.04, each with text left in its field:
swaylock 1.8.4 on sway 1.11, gtklock 4.0.0, hyprlock 0.9.2 on Hyprland
0.53.3, waylock 1.5.0 (built from source with Zig 0.15, which Ubuntu
packages; later releases need Zig 0.16 or 0.17), i3lock 2.16 and
xsecurelock 1.9, and Plasma 6.6's lock screen (KWin 6.6.7) on Wayland and
on X11. Off the console: swaylock, gtklock and waylock in a headless sway,
Plasma's lock screen in a `kwin_wayland --virtual`, and i3lock and
xsecurelock in an `Xvfb` running i3, each started over SSH. An i3lock
started on that `Xvfb` from another login was refused. light-locker hands
the lock to LightDM's greeter, a login screen filled through the
accessibility bus, so it isn't typed into.

Qt programs (SDDM, KDE's polkit agent) join the accessibility bus only
while a screen reader is on. At the login screen, where the helper runs as
the display manager's own account, a fill that finds no prompt on the bus
while SDDM's greeter runs turns the bus's screen reader flag
(`org.a11y.Status.ScreenReaderEnabled`) on, waits up to three seconds for
the greeter to join, fills it as any other prompt, and turns the flag off
again. Turning it on also turns on the bus's accessibility flag, which
at-spi-bus-launcher saves in that account's settings; the helper puts that
back too. SDDM 0.21 with Qt 6.10 on two monitors has been filled and
signed in this way. In a user's session that would turn accessibility on
for all of their programs, so KDE's polkit dialog there is filled only
while the desktop's accessibility support is on.

**The signed-in user can read what is filled into their own session.**
Windows prompts run as the system, and macOS protects its prompts and the
Agent's helper from other programs, so on both the person at the computer
never gets the password. On Linux, a polkit agent and a lock screen run as
the signed-in user, and so does the Agent's helper in that session, which
receives the password in plaintext to fill it. That user, or malware
running as them, could read a credential filled there, such as a domain
administrator's password, as they could read what the technician types
there. A login screen runs as the display manager's own account, not a
user's, and has no such exposure. Fill a user's lock screen or polkit
dialog only on a computer whose user you trust with that credential, or
use a credential meant for that computer alone, such as its [managed
local administrator password](local-admin-passwords.md).

## Audit

- `credential.create`, `credential.update` and `credential.delete`, on the
  company or device, with the credential's ID, name, username, owner and
  the owner's name, and for an update whether the password changed and the
  name and username it had before, if they changed. Never the password.
- `credential.fill`, on the device, with the credential's ID, name,
  username and owner, and the session's ID. It is recorded when the server sends the
  fill, whether the prompt then accepts the credential or not.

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
  (`server/src/tools/mod.rs`). `server/src/local_admin/mod.rs` names the
  managed account as the device's platform takes it.
- `server/src/credentials.rs`: the store, sealing passwords and who may
  see and change what; `server/src/api/credentials.rs`: the website's
  routes; `server/src/api/remote.rs`: the session's listing and fill.
  Table `stored_credentials`; setting `settings.credential_passthrough`.
- `agent/src/remote/mod.rs` takes a fill for the active session and hands
  it to the session's input controller (`ScreenInput::fill_credential`),
  through `agent/src/remote/credential_fills.rs`. On Windows
  `agent/src/remote/capture_helper/input_controller.rs` seals it with
  `agent/src/remote/credentials.rs` and sends it to the input helper.
  `CredentialState::prompt_ready` tells the viewer a prompt shows.
- On macOS and Linux the coordinator (`agent/src/remote/helper/coordinator.rs`)
  sends `Request::FillCredential` to the console's session helper
  (`helper/host.rs`), which also watches for a prompt each second during a
  session and reports `Event::CredentialPrompt`.
  `agent/src/remote/credential_prompts.rs` decides which processes are
  prompts and which fields take the credential; `macos/prompt.rs` reads and
  fills them through the Accessibility API, `linux/prompt.rs` through
  AT-SPI.
- `remote/src/stored_credentials.rs`: the viewer's listing and fills;
  `remote/src/toolbar/menu.rs` builds the key menu.
- `dashboard/features/credentials/`: the **Credentials** sections and the
  setting.

## Tests

- `cargo test -p meshrmm-server --test integration credentials::`, on SQLite and
  PostgreSQL: who may list, add, change and delete credentials, passwords
  sealed in the database and never returned or audited, the session's
  listing and its reasons, and fills: refused without the setting, the
  permission, a live session or a credential the device is offered, and
  sent to the Agent otherwise.
- `cargo test -p meshrmm-agent credentials` on Windows: sealing a
  credential into the prompt's layout and refusing ones that don't fit.
- `cargo test -p meshrmm-agent credential_prompts`, on any platform: which
  macOS and Linux programs are prompts, that a Linux one must be installed
  by the system, which fields take the username and the password, and
  that GNOME Shell's dialogs are refused. `cargo test -p meshrmm-agent
  stored_credential` on macOS and Linux: a fill goes to the console's
  helper, and the prompt's state follows the console.
- On Linux, a nested GNOME Shell (`dbus-run-session -- gnome-shell
  --headless --virtual-monitor 1024x768 --wayland-display test`) shows the
  shell's prompts on a bus of its own, away from the desktop: a keyring
  prompt opened through gcr's `SystemPrompt` must be refused.
- `cargo test -p meshrmm-remote toolbar`: the key menu.
- `npm test` in `dashboard`.
