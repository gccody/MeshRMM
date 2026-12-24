# Credential autofill

Credential autofill lets the person at a computer type a username and
password once, for their technician to fill into that computer's password
prompts later without seeing the password: the sign-in and lock screens,
and the operating system's own administrator prompts. The computer checks
the credential when it is typed and keeps it on the computer until the
technician forgets it. It reaches neither the server nor the viewer.

The viewers' and the website's key (credentials) menu has three items in an
installed-Agent session, on every platform:

- **Prompt for credentials** opens a dialog on the remote computer, in the
  session the viewer shows. The person there enters a username and
  password; Cancel leaves any credential saved earlier as it was.
- **Autofill saved credentials** fills the saved credential into the
  password prompt the session shows. It is enabled, and the key icon shows
  a blue dot, while a credential is saved and a supported prompt shows.
- **Forget saved credentials** deletes the saved credential, and works in
  any session mode.

Each check of a typed credential is one attempt, never retried. A failed
check never replaces the saved credential, and its error appears in the key
icon's tooltip, as do the other results. The computer's own rules still
apply: delays and lockouts after wrong passwords, account restrictions, and
a reachable directory for a domain or network account.

There is one saved credential per computer; a new one that passes the check
replaces it. It lasts across remote sessions, reconnects, user switches,
Agent updates and restarts until it is forgotten or the Agent is
uninstalled.

Autofill fills the same prompts [credential
passthrough](credential-passthrough.md) does, the same way: the credential
is set on the prompt's verified fields through the accessibility interface,
never typed as keystrokes, and nothing is submitted. Review the account and
submit the prompt yourself. If the prompt has a username field, both fields
are filled; otherwise choose the account first. Passwordless and
multi-factor sign-ins stay interactive.

A console-mode Agent has no credential broker and leaves the items
disabled. The same menu
also fills credentials the server keeps for the device or its company: see
[credential passthrough](credential-passthrough.md).

## Windows

The prompt opens a native Windows credential dialog. The remote user enters
`DOMAIN\user`, `user@domain`, or `.\localuser` and their Windows password
(not a Hello PIN). The dialog explains how the credentials will be used.

Windows performs one interactive `LogonUserW` validation per submission.

After successful validation, the endpoint encrypts the credential using
user-scoped Windows DPAPI under the LocalSystem helper identity. The service
saves only ciphertext to `autofill-credentials.dat` beside `agent.json`
(`%ProgramData%\MeshRMM\Agent`, restricted to SYSTEM and Administrators), and
only the LocalSystem DPAPI key can decrypt it. Plaintext buffers, including BSTR
copies used by UI Automation, are wiped on release. Neither plaintext nor
ciphertext is sent to the viewer/server, placed on a clipboard, or logged.

The prompt does not need focus: detection checks every visible top-level
window of `System32\LogonUI.exe` and `System32\consent.exe` on the session's
desktop, foreground window first, so a UAC prompt left behind another window
still qualifies. Each fill requires a click and rechecks that the prompt
window still exists, is shown, and belongs to the same process. Only
visible, enabled, unambiguous password controls belonging to that process
are accepted. Hello PINs, arbitrary application password boxes,
consent-only UAC prompts, and unsupported credential providers do not offer
autofill. Detection runs separately from mouse/keyboard input.

Autofill uses the verified controls' UI Automation Value pattern; it does
not send global keystrokes or assume a tab order. Unsupported providers
fail without a keystroke fallback. The session can't be on the background
desktop; forgetting works there.

## macOS and Linux

The prompt opens a dialog of the Agent's session helper in the signed-in
user's session, suggesting that user's name. The session must be unlocked
and someone signed in: at the login window or login screen there is nobody
to answer it. On Linux the dialog is a window of the helper's own, as its
chat window and connection approval are; on a Mac it is a panel above
other windows. Enter in the password field, or **Share**, sends what was
typed; Escape, **Cancel**, or the session ending cancels.

The helper hands what was typed to the Agent's root service over their
socket, which checks it with PAM, as the system's own sign-in does, and
also checks that the account may sign in now (PAM's account management):
the `login` service on Linux, which covers local accounts and the
directories the computer signs in with (SSSD, LDAP, winbind), and
`checkpw`, Open Directory's, on a Mac. A Windows-style `.\name` is checked
as `name`. The service accepts only the answer to the dialog it asked for:
a helper can't save a credential nobody requested.

After the check, the service saves the credential to
`autofill-credentials.dat` beside `agent.json`
(`/var/lib/meshrmm-agent` on Linux, `/Library/Application
Support/MeshRMM/Agent` on a Mac): a file only root may read, in a folder
only root may open. It isn't encrypted beyond that, as `agent.json`'s
own credential isn't; a Mac's FileVault, or an encrypted Linux disk,
protects both at rest. Nothing is logged but the username.

A fill sends the saved credential to the session's helper, which fills
the prompt as it fills a [stored
credential](credential-passthrough.md#macos): the macOS login window, lock
screen and authorization dialogs, and Linux login screens, lock screens,
and polkit dialogs other than GNOME's.

**On Linux the saved credential fills a user's own prompts only.** A Linux
lock screen and polkit agent run as the signed-in user, as does the helper
that fills them, so that user could read what is filled there
([why](credential-passthrough.md#linux)). The credential therefore fills
the prompts of the user in whose session it was typed, who knows it
already, and login screens, which run as the display manager's own
account; in another user's session autofill refuses. The Agent knows which
sessions are login screens from the system, not from their helpers. A Mac's
prompts and [helper](macos-agent.md#processes) are protected from the user's
other programs, so there it fills any session's prompts.

The password the dialog holds stays in the helper's memory until the
dialog closes; the helper wipes its own copies, but the toolkit's text
field may keep one until that memory is reused.

## How it's built

- `agent/protocol/src/control.rs`: the viewer's `PromptForCredentials`,
  `AutofillCredentials` and `ForgetCredentials`, and the `CredentialState`
  the Agent reports.
- Windows: `agent/src/remote/credentials.rs` prompts, validates, encrypts
  and fills; `agent/src/remote/capture_helper/` carries the commands and
  ciphertext to the session's input helper.
- macOS and Linux: `agent/src/remote/helper/coordinator.rs` asks the
  session's helper (`helper/host.rs`) for the dialog with
  `Request::PromptCredentials` and takes `Event::CredentialsEntered`;
  `agent/src/remote/pam.rs` checks the credential and
  `agent/src/remote/autofill.rs` saves it and keeps the state the viewer
  sees. `macos/credential_dialog.rs` and `linux/credential_dialog.rs` are
  the dialogs. Fills go through `Request::FillCredential`, as
  passthrough's do.
- `remote/src/toolbar/menu.rs` and
  `dashboard/features/remote/session-menus.tsx`: the key menus.

## Tests

`cargo test -p meshrmm-agent credentials` covers, on Windows, which prompts
and fields are accepted, saved credentials lasting until they are
forgotten, and DPAPI round trips with tamper rejection. The DPAPI test
fails with "Access is denied" in a key-based SSH session, which has no
DPAPI master key; run it from a logged-in desktop. To try a password prompt
behind another window, set UAC to ask for credentials
(`ConsentPromptBehaviorAdmin` = 3) for the test and put it back afterwards.

On macOS and Linux, `cargo test -p meshrmm-agent autofill` covers the saved
file (root-only, kept until forgotten, a refused check keeping the last),
the coordinator asking only the signed-in session's helper, saving only
what passes the check, filling it, and refusing another Linux user's
session; `cargo test -p meshrmm-agent pam` covers PAM's conversation and a
wrong password's refusal, and `credential_dialog` the Linux dialog's keys.
`cargo test -p meshrmm-agent shows_the_dialog -- --ignored` opens the Linux
dialog on the desktop. Checking a real password with PAM needs root: run a
session against an installed Agent.
