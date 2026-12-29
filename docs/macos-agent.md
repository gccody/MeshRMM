# macOS Agent

The Agent runs on macOS 12.3 or newer. It is still being ported: it covers
most of what the Windows Agent does, and this page says where it differs. It
was last tested end to end on macOS 27.2 on Apple silicon, with an ad-hoc
signed Agent; [what doesn't work yet](#what-doesnt-work-yet) lists what failed
there.

## What works

- **Video.** ScreenCaptureKit captures 4:2:0 frames and VideoToolbox encodes
  them as H.265 or H.264, in hardware where the Mac has it. VideoToolbox has
  no 4:4:4 encoder, so Mac Agents always stream 4:2:0.
- **Input.** Quartz events carry the viewer's keyboard and pointer input. The
  macOS viewer's Command key is Command, and so is the Windows viewer's
  Windows key.
- **Audio.** ScreenCaptureKit captures the Mac's system audio, from macOS 13;
  on macOS 12 sessions have no audio.
- **Clipboard, file transfer and chat.** The Agent keeps a menu bar item
  while a user is signed in, whose menu asks for [help and runs self-service
  items](request-help.md). During a session a click opens the chat, which also
  opens by itself for the technician's messages. Files dropped on the remote
  view are dragged onto the app at the drop point; see
  [Files](remote-sessions.md#files).
- **Company policy.** The session banner, the connection notification and the
  connection approval prompt work as on Windows. The viewed-display border is
  left out of the capture, and the technician's annotations are drawn over
  the shared display.
- **[Maintenance controls](maintenance-controls.md).** Blocking the user's
  keyboard and mouse uses an event tap that lets only the technician's tagged
  input through. macOS still moves the pointer on screen when the user moves
  the mouse, but apps get none of their movement, clicks or keys. The
  blackout shows the company's message on every screen while the capture
  leaves it out. Prevent idle lock and Hide wallpaper work too.
- **Session close actions.** Locking the screen, logging out and clearing the
  clipboard apply to the sign-in the technician saw.
- **The lock screen.** A session shows it, and follows the user to their
  desktop when they unlock. macOS turns the display off a few seconds after
  the screen locks; a session turns it back on.
- **The login window.** A session shows it, takes the technician's keyboard
  and pointer, and follows whoever signs in to their desktop, and back to the
  login window when they sign out. The Mac's thumbnail shows it too. There is
  no clipboard there. With FileVault on, a Mac that starts up waits for a
  password before macOS runs, and nothing can show that screen.
- **Restart.** The viewer offers only **Restart…**: Apple silicon Macs enter
  Safe Mode only from the power button at startup. Macs have no Ctrl+Alt+Del,
  so the viewer leaves that button out.
- **Restarts after updates** show a notice on every signed-in user's desktop,
  again as the restart nears, besides `shutdown`'s terminal warning
  ([patch management](patch-management.md#installing)).
- **[Screen thumbnails](screen-thumbnails.md)** and
  **[resource monitoring](devices.md#resource-monitoring)**. While the
  display is off, the thumbnail keeps its last image.
- **[Toolbox](toolbox.md).** Shell (zsh) scripts run as the console user or
  as root, and files go to the user's Documents transfer folder.

There is no background mode on a Mac. [Credential
autofill](credential-autofill.md#macos-and-linux) asks the signed-in user in
a panel of the helper's own, checks what they type with PAM's `checkpw`,
and keeps it in a file only root reads. A Mac without
a display gets a virtual one for the session
([video](video.md#computers-without-a-monitor)); that hasn't run on a Mac
yet, as a laptop with its lid open always has a display.
[Credential passthrough](credential-passthrough.md#macos) fills
authorization dialogs and the login window, and is meant to fill the lock
screen too.

## What doesn't work yet

Seen on macOS 27.2 with an ad-hoc signed Agent:

- **A server on the Mac's local network, between a sign-out and the next
  sign-in.** macOS's Local Network privacy dropped the coordinator's
  connections to the server's local address while nobody was signed in, so
  the Mac showed offline until a user signed in again. It applies only to
  addresses on the Mac's own networks, so a server the Mac reaches over the
  internet shouldn't be affected; that hasn't been tried.

## Install

The website's **Add device** dialog creates a one-time Terminal command for
Macs. It runs `install-agent-macos.sh` from the server, which downloads the
server's universal (Apple silicon and Intel) Agent, checks its code
signature, and runs `meshrmm-agent --install` as root. That enrolls the Mac
with the hex-encoded installer authorization, which it reads from its standard
input because every user of the Mac can read a running program's arguments,
and installs the app bundle in `/Library/Application Support/MeshRMM`.

The configuration and the WebRTC identity live in
`/Library/Application Support/MeshRMM/Agent`, which only root can read.

Deleting the device on the website uninstalls the Agent
([removal](devices.md#removal)). To uninstall it on the Mac itself, which
doesn't tell the server, run:

```sh
sudo "/Library/Application Support/MeshRMM/MeshRMM Agent.app/Contents/MacOS/meshrmm-agent" --uninstall
```

Either way the Agent removes its launchd jobs, app bundle, configuration and
logs, the privacy permissions macOS gave it, and what its session helpers
left in each user's home: their log and their preferences. Files sent to the
Mac stay where they were delivered. If something can't be removed it goes on
with the rest, says what is left and exits with an error; the app bundle stays
then, to run it again.

To install on many Macs, make a
[deployment token](devices.md#deployment-tokens). Its command is the same,
carrying the token instead of a one-time authorization, and runs as root
without `sudo`, as a Jamf policy script or another MDM's script does:

```sh
{ echo AUTHORIZATION=<authorization>; curl -fsSL https://rmm.example.com/install-agent-macos.sh || echo exit 1; } | /bin/sh -s -- https://rmm.example.com
```

Every Mac that runs it joins the token's company until the token expires, is
revoked or reaches its limit. Running it on an enrolled Mac repairs the
install and keeps its identity; the installed Agent runs until the new app is
in place, and is put back if anything goes wrong. Each Mac's user still grants the
[privacy permissions](#privacy-permissions) before its screen can be watched
or controlled.

`support-macos.sh` runs the same app without installing it, for
[Quick Support](quick-support.md), and removes it afterwards.

## Processes

- A launchd daemon runs the **root coordinator**, which keeps the signaling
  connection and the WebRTC session.
- Capture and input need a graphical session, so a launchd agent runs a
  **session helper** in each one, the login window's included. Helpers
  connect to the coordinator's socket at `/var/run/com.meshrmm.agent.sock`.
  Any user can reach it, so the coordinator asks the kernel for each peer's
  code directory hash and admits only processes that run its own code. The
  builds are signed with the hardened runtime, ad-hoc ones too, so macOS lets
  no other program load code into a helper or debug it. (With System Integrity
  Protection turned off, macOS doesn't enforce that, and a user's programs
  could pose as that user's helper, but never as the login window's.) A user
  may have four helpers connected at once. A user's helper logs to
  `~/Library/Logs/MeshRMM/agent-session-helper.log`.

At the login window macOS refuses the Agent unless its program carries a
section named `__CGPreLoginApp,__cgpreloginapp`. It does
(`agent/src/macos/app.rs`), and a test checks that the linker kept it. [The
macOS login window](macos-login-window.md) explains it, for other projects
too.

A session follows the console: when another user takes it, capture moves to
that user's helper. launchd holds that helper back while a user's first
sign-in shows the Setup Assistant, so the coordinator asks launchd to start
it once a session has waited two seconds for it.

## Privacy permissions

Only the Mac's user can give the session helper the two permissions it
needs, in **System Settings > Privacy & Security**:

- **Screen & System Audio Recording**, to show the screen and play its sound.
- **Accessibility**, called **Device Control and Data Access** from macOS 27,
  for the technician's input, blocking the user's keyboard and mouse, and
  credential passthrough. It also lets the helper watch local input, so the
  Agent doesn't need Input Monitoring.

A signed-in user's helper asks for them one at a time, since two prompts
shown together cover each other:

1. macOS asks to let **MeshRMM Agent** record the screen. Its **Open System
   Settings** button may open another pane: go to **Privacy & Security >
   Screen & System Audio Recording**, switch on **MeshRMM Agent**, and choose
   **Quit & Reopen**.
2. The reopened helper asks to control the Mac ("MeshRMM Agent would like to
   control this Mac and access your data" on macOS 27). **Open System
   Settings** goes to Accessibility; switch on **MeshRMM Agent** there. That
   takes effect at once.

macOS asks for each only once; a permission the user denied has to be
switched on in System Settings. If the user chooses **Later** rather than
**Quit & Reopen**, the helper can't see the screen and doesn't ask for
control until it restarts, as it does at the next sign-in. A technician who
connects before the screen permission is given is told that someone at the
Mac has to allow it.

The same permissions cover the login window. The first time a session shows
it, macOS puts a prompt over it that says MeshRMM Agent "is requesting to
bypass the system private window picker". The session works meanwhile, and the
technician can click **Allow** in it.

macOS ties those permissions to the app's code signature. An Agent signed
with a Developer ID keeps them across updates. An ad-hoc signed Agent does
not: each update resets them before the new build starts, whose helper asks
again, as does the previous build if the update rolls back. Operators avoid
this by having their server
[sign the macOS builds](self-hosting.md#sign-the-macos-builds).

## Updates

The coordinator updates the Agent as the Windows service does: on the
[spread-out six-hour schedule](devices.md#agent-updates), and postponed while
a remote session or a job is running, it stages a newer
`agent-macos` release once its SHA-256 and signature check out. The new Agent
waits for the coordinator to stop and exchanges the two app bundles. A launchd
daemon of its own, `com.meshrmm.agent.update`, then starts the Agent, and puts
the previous app back if the new coordinator doesn't keep running or doesn't
[connect to the server](devices.md#agent-updates). launchd starts that daemon
again if it is killed or the Mac restarts, until the update is settled, so
whatever interrupts an update, the Mac ends up with the confirmed new build or
the previous one.

- An Agent signed with a Developer ID takes only builds signed by the same
  team.
- An ad-hoc signed Agent takes only builds that carry the release signature.

The new Agent waits for the coordinator to stop, swaps the app bundle,
restarts the launchd jobs, and puts the previous bundle back if the new
coordinator does not keep running. See
[releases](releases.md#release-signatures).

## Development

`meshrmm-agent --console --config agent.json` runs the Agent in the current
session. `scripts/build-agent-macos.sh` builds the universal app bundle; see
[development](development.md#macos).
