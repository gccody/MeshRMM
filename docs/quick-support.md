# Quick Support

Quick Support helps someone at a computer that isn't enrolled. A technician
gives them a one-time code; they download one program from the server's
public page, enter the code, and let the technician in. The technician then
sees and controls the screen in the same viewers, over the same connection,
as for a device. Afterwards the program removes itself.

It is off until an administrator turns it on in **Settings → Quick Support**.
The public page is open to the whole internet, and scammers abuse tools like
this one; read the [threat model](#threat-model) first.

## Giving support

1. On **Quick Support** (`/quick-support`), choose the company the person
   belongs to, if any, and **Create a code**. The page shows the code, nine
   digits, and a link that carries it. They are shown only there: the server
   keeps the code's hash. The code works for one computer, within 15
   minutes.
2. Read the code out, or send the link. The person opens `/support` on the
   server, or the link, and downloads the program. It carries the server's
   address and the code they entered on the page.
3. The program shows who is helping, for which organization and server, and a
   **check number**, and the technician's page shows the same number. Compare
   them: if they differ, someone else used the code, so end the session.
4. **Connect**, in the MeshRMM Remote app or in the browser. The person is
   asked, each time, with two minutes to answer; no answer refuses.
   Reconnecting to the same session after a dropped connection doesn't ask
   again.

Either side ends it at any time: the technician with **End session**, the
person with **End support session** or by closing the window. It also ends after
8 hours, after 15 minutes without a technician connected (their viewer
closed, lost its connection or never opened), and when the
program has been gone for 2 minutes. While a technician is connected, the
program's window and the [session banner](remote-sessions.md#what-the-user-sees)
say so, whatever the server's setting for the banner. On Linux the banner is a
notification, as for a device, so other windows can cover both.

Creating a code and connecting need `sessions.quick_support`, which the
built-in Technician role has. It can be limited to
[some companies](users-and-roles.md#company-scope); such a technician must
choose one of them. Only the technician who created a code sees and connects
to its computer. Who holds `sessions.close_any` for the company also sees
the session and can end it, but not connect.

`sessions.quick_support` alone lets a technician view the computer, as
`sessions.connect` does for devices. The mouse and keyboard, the clipboard
and files need the same
[permissions as with a device](remote-sessions.md#what-a-session-may-do), for
the support session's company. The program tells the person what the
technician may use before they agree, and asks them again when a role change
gives the session more.

## What the technician can do

A support session follows the person, not the company's rules for its own
devices. The Agent enforces this in the program itself:

| | In a support session |
|---|---|
| Screen, mouse, keyboard, clipboard, files, chat, sound, annotations, recording | As with a device, and as the technician's roles allow |
| Approval | Always asked, whatever the company's setting. No answer refuses |
| Background desktop, blacking out the screens, blocking the person's input | Refused: the person must see what happens |
| Restarting | Refused: it would end the session |
| Stored credentials and credential autofill, the toolbox, terminals, file browser, scripts, updates, jobs | Not available: they are for devices, and the viewers leave them out |
| Virtual display | On Windows installing its driver is refused; one that is installed already can be used. A Mac or Linux computer without a screen shows a virtual one, which needs no driver |
| Hiding the wallpaper, and what happens to the computer and its clipboard when the session ends | Ignored |

While the program asks the person something, the technician's mouse and
keyboard do nothing, and files they drop or paste are refused, so they can't
answer for them.

### Administrator access

The program runs as the person, so on its own it can't act on windows that
run as administrator, or see Windows' elevation prompts.

- **Windows.** The person can choose **Allow administrator access**, which
  opens Windows' own User Account Control prompt. Once approved, a temporary
  service carries the session on as LocalSystem, the way the installed Agent
  works: the technician sees and controls elevation prompts, the lock and
  sign-in screens, and can send Ctrl+Alt+Del. A standard user needs an
  administrator's name and password for it.
  The service shows only the desktop of the person who allowed it, also when
  others are signed in over Remote Desktop, and the support session ends when
  they switch to another user or disconnect.
- **macOS and Linux.** There is no administrator mode. Neither system lets a
  program that isn't installed take over its administrator prompts, so the
  person types an administrator's password themselves. The program says so.

### Keeping the computer managed

**Keep this computer managed…** asks the person whether to install the Agent.
It needs `devices.enroll` for the support session's company. Only once the
person agrees does the server make a single-use
[enrollment](devices.md#enrollment), for the technician's name and that
company; the program then installs the Agent with it, for which the system
asks for an administrator, and closes. The computer appears in **Devices**.
On Windows a computer that already has an Agent is left alone. On Linux the
system's prompt names `/bin/sh` and starts with "Installs the MeshRMM Agent":
the shell checks the program before it installs it, as the
[threat model](#threat-model) explains.

## The program

It is the Agent's own build, run in a portable mode: there is no second
program to sign or update. It needs no installation and no administrator.

- **Windows.** The browser writes the server and code into the download, as it
  does an [enrollment](devices.md#enrollment): into the slot of the signature
  when the server [signs its Windows builds](self-hosting.md#sign-the-windows-builds),
  which keeps the signature valid, and after the program otherwise. A signed
  program works only with the server that signed it.
  Browsers and SmartScreen hold back a program they don't know: with a
  signature they name your company, without one an unknown publisher, which
  the page tells people not to run. Sign the builds before you rely on this.
  Antivirus software may also stop it: it controls the screen, sets up a
  temporary service and deletes itself, as malware does too. Microsoft
  Defender has, in one test, removed a new build as `Trojan:Win32/Bearfoos.A!ml`,
  a guess of its machine learning; in another (signatures 1.467.125.0, cloud
  protection on, sample submission off) it reported nothing for an unsigned
  build or one signed by a certificate no authority had issued. Try each new
  build on a computer of your own first, and send Microsoft a file it gets
  wrong ([submission](https://www.microsoft.com/wdsi/filesubmission)).
  If an antivirus stops the program, Windows deletes the rest of its files at
  the person's next sign-in.
  The program doesn't listen for connections, so Windows Firewall doesn't ask
  about it; a browser on the same network that hides its address may then be
  relayed.
- **Linux.** The code follows the executable in the same way. The browser
  saves it without the right to run, so the page shows the command that runs
  it. It needs a desktop session, whose screen it captures as the
  [Linux Agent](linux-agent.md) does. Only root can open the Agent's virtual
  input devices, so here the display server takes the technician's mouse and
  keyboard: XTEST on X11, Mutter's remote desktop session on GNOME, and the
  compositor's own protocols on KDE Plasma, sway and Hyprland. On GNOME a
  locked screen can't be seen, so the person unlocks it.
- **macOS.** Changing a signed app would break its signature, so the page
  shows a Terminal command instead. It downloads the app, checks its
  signature, runs it, and removes it when it closes
  (`support-macos.sh`). macOS asks the person to allow Screen Recording and
  Accessibility for **MeshRMM Agent** first, and the program says how. With a
  server on the local network it also asks about that, once the person
  connects; the program waits two minutes for the answer.

### What it leaves behind

When the session is over the program says why, and removes itself once that
window is closed, or after 5 minutes. It leaves nothing of its own, on every
way out it survives:

| | Normally | After a crash or being killed | After a restart or power loss |
|---|---|---|---|
| Windows, the program, its files and log | Deleted | Deleted by the process that waits for the window's; if both are killed, by Windows at the person's next sign-in (`RunOnce`) | At the person's next sign-in |
| Windows, the administrator service and its files | Removed | It ends with the window and removes itself; Windows restarts it if it crashed, and it then only removes itself | It starts once, without connecting, and removes itself |
| Linux | The download is deleted as soon as it runs; its files are in `$XDG_RUNTIME_DIR` | Deleted by the waiting process; if both are killed, a folder with a log stays until logout, and on KDE a desktop file | Gone, `$XDG_RUNTIME_DIR` is in memory, but on KDE for the desktop file |
| macOS | Removed by the command, with the permissions macOS stored, but for its Local Network entry, which only the person can turn off | The same | A folder stays in the user's `Library/Caches` until the command is run again a day later; the permissions stay listed |

On KDE's Wayland session the program needs a desktop file in the person's
`~/.local/share/applications` while it runs. One left there by a program that
couldn't remove it is hidden from menus and names a program that is gone; the
next support program the person runs removes it.

These stay, on purpose or because they aren't the program's to change: files
the technician sent to Documents, whatever the technician changed, the
browser's download history, and what the system records of any program (the
Windows event log, Prefetch and its lists of programs run, the shell's
history).

## Audit

Under **Quick Support** in the [audit log](api.md#audit): the code's creation
(`quick_support.create`), its use with the address and what the computer said
of itself (`quick_support.join`), each answer (`quick_support.session_answer`),
administrator access (`quick_support.elevate`), the offer to enroll and its
answer, and the end with its reason (`quick_support.end`), which the
technician's viewer shows too. Remote sessions
record `remote.*` events as for devices. What the person does is recorded as
"anonymous" with their address: nobody signed in.

## API

With the caller's session or an [API token](api.md#api-tokens):

| Route | Does |
|---|---|
| `GET /v1/quick-support` | Lists the open support sessions the caller sees, without codes |
| `POST /v1/quick-support` | `{ "company_id": … }`; answers `id`, `code`, `link` and `expires_at` |
| `DELETE /v1/quick-support/{id}` | Ends one, or takes back an unused code |
| `POST /v1/quick-support/{id}/handoff` | `{ "reason": … }`; a [handoff](remote-sessions.md#starting-and-ending) for a viewer |
| `POST /v1/quick-support/{id}/enrollment` | Asks the person to keep the computer managed |

A session started with an API token that is limited to some permissions is
limited to them too, and ends when the token is revoked.

The program itself uses `POST /v1/quick-support/join`, with the code as its
bearer token, and then the WebSocket `GET /v1/quick-support/{id}/connect`,
with the credential it got. `reported_` fields are what the computer said of
itself.

## Threat model

**The person who is being helped** has to be able to tell a real technician
from a scammer.

- Anyone who holds a technician's account can give codes. That is why the
  permission is separate and the feature off by default, and why every use is
  audited. A scammer can't use a server they have no account on.
- The page and the program both name the server and its organization, and warn
  the person to go on only if they asked for help and know who they are
  talking to. The names come from the server, not from the link, so a link
  can't change them. A scammer with a server of their own can call it anything;
  the download's publisher (when the server signs its builds) and the address
  of the page are what tells it apart.
- Nothing happens without the person: they run the program, enter the code,
  allow each connection, allow administrator access and agree to an
  enrollment, each separately. The technician can't answer for them, and a
  question ignores clicks in its first moments, so it can't catch one meant
  for something else. The person sees the whole session and can end it at any
  point.
- The person's own rights are the limit until they allow more.

**The server** offers strangers one page, one download it already offered,
and one route that takes a code.

- Codes have nine digits, are single-use, last 15 minutes, and each technician
  can have at most ten waiting. An address gets ten wrong codes in 15 minutes,
  and everyone together a thousand; an IPv6 address counts by its /64. With a
  hundred codes waiting, guessing at the overall limit finds one about every
  hundred days. A wrong, used or expired code gets the same answer. Whoever
  guesses one becomes the computer the technician sees, with their own check
  number, and gains nothing on the server.
- Someone with many addresses can use up the overall limit, and then no code
  works until the 15 minutes pass. That is the price of a short code: it
  stops new support sessions, not those already open, and nothing else.
- The guest's credential is random, kept as a hash, and opens only its own
  support session's connection. It isn't a device: it has no row among the
  devices, so it isn't listed, counted, reported on, alerted about, or
  targeted by policies, and every device route refuses it. On its connection
  it can only answer what it was asked, say that it has administrator access,
  and end. Its messages are small and few, and anything else closes it.
- A guest can't gain a device's standing by enrolling: the enrollment is made
  only after the technician offers it, for the technician's company, checked
  against their permissions again when the person agrees, and once.

**The technician** is being told things by a stranger's computer.

- What it reports of itself (its name, user and system) is marked **Not
  verified**, limited in length and characters, and never used as its name:
  the pages and viewers call it by the check number, which the server picks.
- The check number shows that the person on the phone is at the computer that
  used the code.
- The screen, clipboard and files of a stranger's computer are untrusted
  input to the viewer, as a device's are. The browser viewer keeps them in
  the browser's sandbox.
- A technician's access ends when they lose it: removing the permission, the
  account, the company or the feature ends the support session within
  seconds.

**The computer** runs a service as LocalSystem while administrator access is
allowed.

- Its program is a copy in Program Files that only administrators can change,
  and it takes orders only over a pipe that it opens to the program's window
  process, which only SYSTEM and that process can use. It connects only when
  the approved elevated process started it, so starting it again, as Windows
  does after a crash, does nothing but remove it.
- It works only with the server whose program was approved.

**Other programs on the computer**, malware that already runs as the person
among them, must not get an administrator's rights from the approval that was
meant for this program. They can write to the folder it runs from, so nothing
is taken from there once it was approved:

- On Windows the service and the installed Agent are copies of the program
  that runs, which Windows lets nobody write to. The copy is found by its
  mapping in memory, so moving the file away and putting another in its place
  changes nothing. The program loads no library from its own folder.
- On Linux the administrator approves a command that carries the program's
  SHA-256. It takes the program into a folder only root can enter, and runs
  it only if it matches.
- On macOS the command carries the hash that the running app's code signature
  has in the kernel. It copies the app into such a folder, and runs it only
  if the copy has that hash and its signature is intact.

What they can still do is what they could without this program: replace the
download before it is started, change it in memory while it runs with the
person's own rights, or open an administrator prompt of their own. The prompt
is what shows it: on Windows it names the publisher of a signed program.
A program started from a network share on Windows is as safe as that share.

## Limits

- The program isn't updated while it runs, and each download is the server's
  current build.
- Restarting the computer ends the session; give a new code afterwards.
- Phones and tablets aren't supported.
- One computer per code, and one technician per computer.
