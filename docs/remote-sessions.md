# Remote sessions

What the viewer does during a session, and how each feature behaves. The
Windows, macOS and Linux viewers offer the same features; where a control
sits differs, and each section says where. The Linux viewer's controls sit
where the macOS viewer's do: a toolbar over the video, whose gear menu holds
the session's options. A browser can be a viewer too, with the same
toolbar and a few differences (see [in a browser](#in-a-browser)). For how
a session is set up, see
[architecture](architecture.md#how-a-session-is-set-up); for the video
itself, see [video](video.md).

## Installing the viewer

Technicians get the viewer from the website's **Remote app** menu, in one
step and without administrator rights: a download to open on Windows, and one
line to paste into a terminal on macOS and Linux:

```sh
curl -fsSL https://rmm.example.com/install-viewer.sh | sh -s -- https://rmm.example.com
```

`install-viewer.sh` downloads the server's viewer for the computer's
architecture and runs it with `--install`, which installs it as described
below without opening a window. Running the line again reinstalls the viewer.
The website doesn't offer the builds themselves on these systems, because
opening them takes more steps: Linux browsers save a program without the right
to run, and macOS blocks a downloaded app that isn't
[notarized](self-hosting.md#sign-the-macos-builds). They are at
`/downloads/meshrmm-remote-macos-arm64.zip` and
`/downloads/meshrmm-remote-linux-x64` (or `-arm64`), and install themselves
when opened too.

On Windows, the downloaded file installs the viewer for the current user the
first time it's opened, without administrator rights: it copies itself to
`%LOCALAPPDATA%\Programs\MeshRMM Remote`, registers the `meshrmm` link
there and adds MeshRMM Remote to Apps & features, so the download can be
deleted. Opening a downloaded viewer again, or one started by an older link
registration, reinstalls it and passes its link to the installed copy.
Uninstalling from Apps & features (`meshrmm-remote.exe --uninstall`)
removes the program, the link and the entry, and keeps the viewer's
settings and logs. The installed viewer updates itself in place (see
[releases](releases.md#release-signatures)).

Windows Firewall may ask about the viewer the first time it connects. Sessions
work without allowing it, so a technician without administrator rights can
choose **Cancel**.

On macOS, a viewer opened from anywhere but `/Applications` or
`~/Applications` installs itself in `~/Applications/MeshRMM Remote.app`,
which needs no administrator rights, so it can update itself there. It
copies its bundle without the download's quarantine (Gatekeeper has already
checked it), registers the copy for `meshrmm` links, and passes its link to
the installed copy; opened without one, it says the viewer is installed.
Then it moves the downloaded copy in `~/Downloads` to the Trash. A bundle
opened from anywhere else, such as a build folder, is copied and left in
place. To uninstall, move `MeshRMM Remote.app` to the Trash.

macOS asks the first time the viewer connects to an address on the local
network, such as a MeshRMM server or a remote computer on the same LAN,
whether MeshRMM Remote may find devices there; the bundle's
`NSLocalNetworkUsageDescription` says why. While the question is open,
connections fail with "No route to host", so the viewer waits up to two
minutes, saying it is waiting for permission, and connects once Allow is
clicked. Refused, it says to turn MeshRMM Remote on in System Settings →
Privacy & Security → Local Network (`crates/signaling-client/src/local_network.rs`).

On Linux, the download is one executable for x64 or arm64, which runs on X11
and Wayland desktops with glibc 2.28 or newer and a Vulkan or OpenGL ES 3
driver (Mesa's software drivers will do). Opened from anywhere but its install
folder, it copies itself to `~/.local/share/meshrmm-remote`, which needs no
administrator rights, adds a launcher in `~/.local/share/applications` that
makes it the desktop's handler for `meshrmm` links, and passes its link to the
installed copy; opened without one, it says the viewer is installed. The
download can then be deleted. Both folders follow `$XDG_DATA_HOME`. A viewer
the user does not own, such as one a system package installed, stays where it
is, registers the link and leaves updates to its package.
`meshrmm-remote --uninstall` removes the program, the launcher and its icon,
and keeps the viewer's settings and logs.

## Starting and ending

**Connect** opens the viewer you last chose for this account in this
browser. It starts with **MeshRMM Remote app**. Use the arrow beside
**Connect** to choose the app or **This browser**, or to open a Windows
background session where allowed. The choice of viewer also applies to
help requests and Quick Support. Opening the background desktop once
leaves the main **Connect** button pointing at the console.

If the app doesn't open, cancel the browser's app prompt and choose
**Connect in browser** on the launch notice. The tab requests its own
single-use link for the same computer, desktop and claimed help request.
**Try app again** also creates a fresh link. If the company requires it,
the technician can give a reason and the computer's user
approves the connection first (see
[connection approval](maintenance-controls.md#connection-approval)). The
viewer's connecting window says what it is waiting on: the session, an
update, the download's progress, the user's approval.

The first link to a server the viewer hasn't used before asks whether to
connect to it, naming its address, because any website can open such a link
and a session shares this computer's [clipboard](#clipboard). Nothing is sent
to the server, and no open session is replaced, until the technician agrees;
otherwise the viewer closes. The answer is kept for the current user, in
`approved-servers.json` beside the viewer's preferences, and removing the
server from that file makes the viewer ask again. A server given with
`--server` or in `remote.json` isn't asked about.

A viewer can also redeem a link from the command line:

```powershell
.\meshrmm-remote.exe "meshrmm://connect?handoff=<one-time-token>&server=https%3A%2F%2Frmm.example.com"
```

An Agent accepts one session at a time. A second viewer gets a busy
response; closing the first releases the device. A technician's own session
whose viewer is gone, because it crashed or lost its connection without
ending the session, gives way to that technician's next session instead of
holding the device until it times out (`remote.session_create` names it as
`replaced_session_id`). On Windows and Linux a new link for the same device
replaces the viewer already open for it.

A computer that isn't enrolled can be helped too, with a code its user
enters: see [Quick Support](quick-support.md).

Closing the viewer asks for confirmation first. **Disconnect confirmation**
is a per-user preference, on by default.

If the connection drops, the viewer reconnects to the same session and shows
why it dropped, for how long it has been trying, and when the next attempt
starts, with **Retry now**. While the server can't be reached it goes on
trying. The browser retries immediately when it comes back online. Before
the first frame, both viewers stop and explain if someone needs to sign in
on the computer or grant Screen Recording access. Start a new session after
that step. A session that already had video keeps trying through a sign-in.
Session choices described below survive a reconnect unless they say
otherwise. Capture, encoder, decoder and
presentation failures end only the session; the Agent goes back to waiting
and stays available.

## What a session may do

The technician's roles decide what a session may do on the device, for the
company the device is in (see [users and
roles](users-and-roles.md#remote-sessions)). The server puts the answer in
the request it sends the Agent over the Agent's own connection, and the
Agent refuses everything else, whatever the viewer sends. The viewer gets a
copy to explain itself: it doesn't offer what the session may not do, and
says why.

| Permission | What it covers |
| --- | --- |
| `sessions.connect` | Seeing the screen: choosing the session, display, quality, resolution without a monitor, remote pointer and monitor border, pausing the video and recording it. Hearing the sound. [Chat](#chat) and [annotations](#annotations). Keeping the device from locking or sleeping, where the company allows the choice. |
| `sessions.control` | Everything that acts on the device: the mouse, wheel and keyboard, touch and key combinations, **Ctrl+Alt+Del**, [blocking the user's input and blacking out the screens](maintenance-controls.md), hiding the wallpaper, restarting and Safe Mode, [credential prompts and autofill](credential-autofill.md), filling a [stored credential](credential-passthrough.md) (with `credentials.use`), clearing the device's clipboard at the end by choice, and locking the device or signing its user out at the end. |
| `sessions.clipboard_to_device` | Sending copied text, pictures and files to the device's clipboard. **Type clipboard** and the browser's **Type text**, which also need `sessions.control`. |
| `sessions.clipboard_from_device` | Receiving text, pictures and files copied on the device. Without it, the Agent doesn't read the device's clipboard. |
| `sessions.files_to_device` | **Send files…**, and dropping files on the screen. |
| `sessions.files_from_device` | **Receive files…**. |
| `sessions.connect_background` | The [background desktop](background-mode.md), started from the website or chosen in the display menu. Also needs `sessions.control`. |

Some actions need more than one:

- Copied files go through both the clipboard and file transfer, so they need
  both permissions for their direction. Pasting them into an app on the
  device needs `sessions.control` as well.
- Dropping files on an app also uses the mouse. With
  `sessions.files_to_device` but not `sessions.control`, the installed
  viewers send dropped files to the transfer folder; in a browser, use
  **Send files…**.
- With `sessions.control` but not `sessions.clipboard_to_device`, the Agent
  refuses everything that carries clipboard content: synchronized copies,
  **Type clipboard** and **Type text**, copied files, and pasting them. Paste
  keys still reach the device and paste what is on *its* clipboard.

The clipboard and file permissions stop bulk transfer, not everything a
person can do at a keyboard and screen. MeshRMM can't prevent these:

- Typing any text key by key with `sessions.control`. To the Agent, software
  or a keyboard on the technician's computer that types its clipboard as
  keystrokes looks the same as a person typing.
- Reading, photographing or recording what the screen shows.
- Writing text in [chat](#chat), which the device's user can copy.
- With control, using the device's own apps, such as its browser or a
  terminal, to move text and files. Restrict those on the device.

Outside the session's channels, everything keeps its own permission, which
the server checks: the [toolbox](toolbox.md) in the viewer (`scripts.run`,
`files.deliver`), and on the website the [terminal](terminal.md)
(`terminal.*`), the [file browser](files.md) (`files.*`), and the
process, service and registry [tools](remote-tools.md) (`tools.*`). A role
that must not control devices or move files needs to go without those too.

A viewer that sends something its session may not do gets the reason back,
once per connection for each permission; a refused file transfer is
answered with an error of its own.

### When a role changes

A change to the technician's roles, or to the device's company, reaches a
running session at once:

- Losing `sessions.connect` ends the session. So does losing
  `sessions.control` or `sessions.connect_background` when the session was
  started in the background.
- Any other change to what the session may do makes the Agent start its side
  again under the new permissions. Held keys are released, file transfers
  stop, and blocked input and blacked-out screens are restored. The viewer
  reconnects by itself in a few seconds and says what changed. The user
  isn't asked to approve the session again.
- An Agent that is offline from the server at that moment learns of it as it
  reconnects. Until then a connection it already has to the viewer goes on
  as it was.
- When the server can't read the new permissions from its database, it tries
  again twice a second, and ends the session if it still can't after ten
  seconds: a session never goes on for long with permissions the server
  can't confirm.
- A change made with `meshrmm-server admin`, which the running server isn't
  told of, applies within 30 seconds: the server also checks every running
  session regularly.

The `remote.session_create` audit event records what the session was
granted (`grant`).

## In a browser

Choose **This browser** from the arrow beside **Connect**. It opens the
session in a new tab at `/remote?id=<device>` (`&mode=background` for the background
desktop), with nothing to install. The browser needs the website over HTTPS,
WebRTC and WebCodecs video decoding: a current Chrome, Edge or Firefox
(Safari is untested). The page says so when the browser lacks one of them.

The page redeems the handoff itself and then works as a viewer: the same
signaling, data channels and messages as the installed viewer, so the Agent
needs nothing new. It decodes the video with the browser's WebCodecs and
draws it on a canvas. Its toolbar has the installed viewer's items, each
working as the sections below describe:

- The display menu, grouped by desktop session, with ➤ before the display
  that has the device's pointer, and the quality menu, with **4:2:0
  efficient color** and **4:4:4 crisp color**.
- The key menu ([credentials](#toolbox-credentials-and-power)),
  **Ctrl+Alt+Del** for Windows devices, the power menu, and **Type text**:
  the device types what you enter, up to 5,000 characters, into whatever has
  focus there, as **Type clipboard** does (see [clipboard](#clipboard)).
- The pen ([annotations](#annotations)), the folder ([files](#files)), the
  toolbox and the chat bubble, which opens the chat beside the screen.
- The pulse icon ([diagnostics](#diagnostics)), the gear menu, **Full
  screen** and **Disconnect**. The gear menu has the same sections as the
  macOS and Linux viewers': recording, the device's sound, view only, the
  clipboard and the idle disconnect; the remote computer's controls; the
  remote cursor and the shortcut keys; and what happens when the session
  ends.

Click the screen to give it the keyboard. Keys go by their place on the
keyboard, as with the Linux viewer, and Command on a Mac is the Windows key.
F8 shows the next display and F12 the diagnostics; the gear menu changes
either key or turns it off, so that the device gets it. Outside full screen
the browser keeps its own shortcuts, such as closing the tab. Full screen
holds the toolbar too, and in Chrome and Edge it also takes the keyboard, so
that Escape and the browser's own shortcuts reach the device; hold Escape to
leave. Leaving the tab, switching windows or hiding the page lets go of held
keys and buttons. A hidden page pauses the video, unless it is recording.

The page waits for the user's approval, reconnects and retries as the
installed viewer does (see [starting and ending](#starting-and-ending)), and
enforces **Disconnect when idle**. If the device is busy with another
session, the page says so and offers **Close that session and connect**;
closing another technician's session needs `sessions.close_any`.
**Disconnect** asks first unless **Ask before disconnecting** is off.
Leaving or reloading the page ends the session, and it asks first.

Where a browser differs from the installed viewer:

- **Video.** The page decodes H.264, and H.265 and 4:4:4 where the browser
  can (Chrome and Edge decode H.265 with the computer's hardware), and
  tells the Agent so. A profile the browser then fails to decode is reported
  to the Agent, which falls back to the next, as with the installed viewer.
- **Sound.** Browsers play sound only after a click, so **Play the device's
  sound** starts it. It is Opus where the browser decodes Opus, else PCM16.
- **Clipboard.** A page can't watch the computer's clipboard. With **Sync
  the clipboard** on, what you copy on the device is put on this computer's
  clipboard; Firefox and Safari wait for a click on the screen first, and
  the page says so. What you paste on the screen with the paste keys
  (Ctrl+V or Shift+Insert, Command+V on a Mac) goes to the device's
  clipboard first, and the device then pastes it. Chrome and Edge, once you
  allow the site to read the clipboard, also send what you copied whenever
  the page gets focus, as the installed viewer does. Pasted files are sent
  as files and pasted on the device. Files copied on the device can't come
  to this computer's clipboard; use **Receive files**.
- **Files.** **Send files…** and **Send a folder…** use the browser's
  pickers; dropping files on the screen and pasting them work as with the
  installed viewer. **Receive files…** saves into a folder you choose in
  Chrome and Edge. Other browsers download what arrives once it all has: a
  single file as itself, several as a ZIP, up to 2 GiB. Progress shows
  under the toolbar, with a button to stop sending. Files that waited in the
  site's storage for their download are removed ten minutes after it starts,
  or, if the page was closed before that, when the site is next opened or
  signed out of.
- **Recording.** **Record the video** downloads the recording when you stop
  it, or when the session ends: one `.mkv`, or a ZIP of parts when the
  stream changed or the session reconnected. Chrome and Edge hold it in the
  site's storage while recording, and remove it as they do received files;
  other browsers hold it in memory, up to 2 GiB.
- **Network.** A browser can't open the Remote app's relay WebSocket.
  Where UDP is blocked, it relays through TURN over TLS on the HTTPS port
  instead, when the server serves HTTPS itself; behind a reverse proxy or
  Cloudflare it needs UDP (see [TURN](self-hosting.md#turn)). Its
  diagnostics then say **relay via TURN over TLS**. The browser must trust
  the server's certificate for this: a certificate warning clicked through
  for the website doesn't cover the relay.

## Sessions and displays

The toolbar has a user-session menu (person icon) and a display menu
(monitor icon).

- **Console** lists the monitors of the computer's own desktop.
- Each active **Remote Desktop** session lists its own monitors as Display 1,
  2, 3 and so on.
- On Linux, each session with a display server of its own, such as an xrdp
  or VNC session, a user's own `Xvfb`, a GNOME remote login session or
  another seat's, is listed by its user and kind, `alice (xrdp :10)`, with
  its own monitors (see
  [the Linux Agent](linux-agent.md#other-sessions)). A Mac offers only the
  console.
- **Background** is the [background desktop](background-mode.md), with one
  display.

Each viewer remembers your console monitor, quality preset, bandwidth
limit and color mode locally, separately for each account and device.
The app saves changes when the session ends. The browser and app keep
independent choices. On a new console connection, the viewer selects
the remembered monitor only if the console still offers it. It never
restores another user's desktop from a previous session. Quick Support
and connections started in background mode skip these preferences.

**All displays** shows every monitor of the selected session in one view,
keeping their positions, with black between them. A Windows Agent captures
it with GDI instead of the GPU path, so its frame rate can be lower, and the
combined size must be one the encoder and decoder support. A Mac Agent
captures each monitor in its own stream and draws them into one picture,
scaling a view larger than 3840 × 2160 down to fit. A Linux Agent captures
the whole X11 screen, scaling it down to fit its encoder (3840 × 2160 in
software, larger with NVENC or VA-API), and on Wayland (GNOME, KDE Plasma
and wlroots compositors) captures each monitor in its own stream and draws
them into one picture, scaled down to fit 3840 × 2160.

With [connection approval](maintenance-controls.md#each-desktops-own-user-is-asked)
on, choosing another user's session asks that user first. The viewer keeps
showing the current display and says whom it waits for, for how long, and
whether they declined. Choosing another display, or the current one, cancels.

Choosing a session selects its primary monitor. The service looks for
arriving and departing sessions every five seconds; a Linux Agent lists the
other sessions' monitors as often. When the session
changes, the capture, input, clipboard, file transfer and chat helpers move
together, and a switch that fails goes back to the previous session. When
another session takes the console, as when someone signs in at the login
screen, signs out or a greeter starts again, the viewer shows **Switching
sessions…** with the reason until video of the new session arrives, then
clears it by itself; the native viewers show it in their reconnect overlay,
without **Retry now** since nothing failed, and the Windows viewer also in
its title. Only a failure that lasts is reported as one. Console
audio and Ctrl+Alt+Del are unavailable while viewing a Remote Desktop
session, a Linux session other than the console's, or the background
desktop.

The viewer title shows the active display. While the computer's own user has
control of the mouse, the display menu marks the monitor their pointer is on
with `➤`.

A computer with no monitor connected gets a virtual one for the session, at
the size chosen under **Display** in the Windows viewer's settings or
**Remote computer** in the macOS and Linux viewers' session menus
(**Size without a monitor**). Windows, macOS, and GNOME, KDE and sway on
Linux add one; [video](video.md#computers-without-a-monitor) says how.

## Minimised viewer

When no window of a session shows the video for two seconds, the viewer asks
the Agent to pause it, and the device stops capturing, encoding and sending
video. A window shows nothing while it is minimised on Windows, or while it is
miniaturised or the viewer is hidden (⌘H) on macOS. On Linux it is while the
window is minimised on an X11 desktop; Wayland desktops do not say, so there
the video keeps running. A window that other windows cover still counts as
showing the video, except on an X11 desktop without a compositor, which
reports a fully covered window. Restoring the window resumes
the video at once, starting with a keyframe and the current display list and
pointer, and until then the window keeps the last picture.

Everything else keeps running while the video is paused: the session, audio,
input, the clipboard, files, chat, the user's indicator and border, blackout,
input blocking and the idle timeout. A paused session is not a stalled one,
so it does not reconnect or report an error. Recording keeps the video
running, and starting a recording while minimised resumes it. After a
reconnect the viewer tells the Agent again once the new connection has shown
a picture.

## Input

The viewer sends mouse, wheel and physical keyboard input while its window is
in the foreground and the pointer is inside the video. Letterbox bars do not
control the device, so the local pointer is free to leave. Pointer
coordinates are relative to the display being streamed and each event
carries that display's ID, so the Agent rejects input left over from another
display. Unfocusing the viewer, switching displays or ending the session
releases held keys and buttons.

The number pad types digits on the device when Num Lock is on for the
technician, and moves the cursor when it is off: with each press the viewer
says which, and the Agent turns the device's Num Lock the same way first. A
Mac has no Num Lock, so from a Mac the number pad always types digits. In a
KDE Plasma session off the console the Agent can't read Num Lock and leaves
it alone.

The computer's user and the technician share control: neither locks the
other out, and the newest action wins. A remote click or wheel step carries
its position and is injected in one piece, so local mouse movement cannot
split it.

Shortcuts, each of which can be set to F8–F12 or turned off so the key goes
to the device:

| | Windows viewer | macOS viewer | Linux viewer |
|---|---|---|---|
| Next display | F8 | Control-Option-Left/Right Arrow | F8 |
| Diagnostics overlay | F12 | F12 | F12 |
| Where to change | **Settings → Keyboard** | gear menu, **Diagnostics shortcut** | gear menu, **This viewer** |

While it has keyboard focus the Windows viewer also sends the Windows key,
Alt+Tab, Alt+Esc and Ctrl+Esc to the device; turn that off under
**Settings → Keyboard**. Ctrl+Alt+Del and Windows+L always stay local. With a
Mac on the other end, the macOS viewer's Command key is Command and the
Windows viewer's Windows key is Command too. The Linux viewer sends each key
by its position on the keyboard, the Super key as the Windows key. It does
not take the shortcuts its own desktop keeps, such as Alt+Tab or the Super
key alone, so those act on the viewer's computer.

**Send Ctrl+Alt+Del** (keyboard icon) sends the secure attention sequence to
a Windows device through the installed service. When Windows policy blocks
service-generated secure attention, the Agent allows it for the moment, calls
`SendSAS`, and puts the previous registry value back. A crash in between can
leave the override in place; `SendSAS` itself reports nothing.

**View only** stops the viewer's input; see
[maintenance controls](maintenance-controls.md). It is on, and can't be turned
off, in a session that [may only view](#what-a-session-may-do) the device.

## Clipboard

Text, HTML rich text with a plain-text alternative, images and copied files
are synced in both directions. The viewer's clipboard is copied to the device
when the session connects, and later copies on either side are picked up
every 250 ms. A copy is limited to 32 MiB (of uncompressed pixels, for an
image) and sent in paced 60 KiB chunks. RTF-only formatting is not synced.

**Sync clipboard** (gear menu on macOS and Linux; **Settings →
Troubleshooting** on Windows) turns the exchange off in both directions, copied files included.
It is saved per viewer user and is on by default. Turning it back on sends
only later copies. Where the session [may](#what-a-session-may-do) use the
clipboard one way only, or not at all, the setting says so.

**Type clipboard** (clipboard icon) types the viewer's clipboard text as
keystrokes, for places a paste can't reach. Windows and macOS devices take
any character. A Windows device types a key at a time, as fast as apps such
as Windows 11 Notepad take keys without losing any: about 40 characters of
prose a second, so 5,000 characters take about two minutes. Stopping it
takes effect after the piece being typed, at most about 1.5 s of prose
later. A Linux device presses the keys of its session's keyboard
layout, AltGr and dead keys included; in an X11 session it binds a spare key
to any character the layout lacks while typing it, and in a Wayland session
it skips such characters (see [Platform parity](platform-parity.md#input)).

## Files

The folder icon offers **Send files…** and **Receive files…**, each with a
native multi-file and folder picker on the computer the files come from. On
Linux the picker first asks whether to send files or a folder.
Other ways to move files:

- Drag files from Finder or Explorer onto the remote view. On a Windows
  device, a Mac or an X11 Linux desktop they arrive as a native drop at
  that position: in a file manager, on the desktop, or on a browser's drop
  target. A target that declines them, and a Linux device in a Wayland
  session, leaves them in the transfer folder. The Linux viewer takes drops
  on X11 desktops only and always sends them to the transfer folder.
- Copy files on one computer and paste on the other, while **Sync
  clipboard** is on. The viewer's paste shortcut sends the copied files
  first, and the device presses paste (Ctrl+V, or Command+V on a Mac) once
  they are on its clipboard.

Sent and received files land in the signed-in user's
`Documents/MeshRMM Transferred Files`. Nested and empty folders are kept, and
a name that exists gets a number instead of being overwritten. Files move
once somebody is signed in. In a session that began at the sign-in screen,
the Agent tells the signed-in user's file helper that the viewer takes
files, as it does each helper that replaces one.

- Files are sent in bounded, acknowledged chunks. The receiver publishes them
  only after every chunk and SHA-256 check passes.
- Clipboard copies are limited to 512 MiB and other transfers to 64 GiB, and
  the receiver must have the free disk space.
- The viewer saves files from the device only after **Receive**, one
  transfer per request within 15 minutes. It ignores the device's own
  requests to pick files.
- A progress window appears on the receiving computer with the file name,
  percentage, size and item count. On Linux it is a zenity or kdialog
  progress dialog.
- Received files are tagged as downloads: the quarantine attribute on macOS,
  the Internet zone's Mark of the Web on Windows. Opening a received app or
  installer gets the Gatekeeper or SmartScreen check.
- Interrupted transfers, kept in `.partial` in the transfer folder until they
  are complete, are removed after 24 hours. Cached clipboard and drop copies
  are removed once they are an hour old and off the clipboard; while the
  clipboard can't be read, they stay.
- When a drop no app took can't be saved to Documents after it arrived, the
  technician is told, also when other transfers have started since.

On Windows the file helper runs as the signed-in user, separately from the
privileged capture and input helpers. A drop is a real OLE drag: the helper
owns a message queue, supplies the drop position through a thread message
hook, and pumps drag-over events before releasing, so browser targets can
negotiate.

On a Mac the Agent's process for the signed-in user starts a real AppKit
drag (`crates/file-transfer/src/macos/dragging.rs`). AppKit drags only from
a press one of the app's own windows received, so a small, nearly
transparent panel that never activates the Agent goes over the drop point,
and the Agent presses the left button there as the viewer's input. The
press starts a drag of the files' URLs; the panel moves off the screen, and
the pointer moves around the point for half a second, so browsers can
decide, before the button is released over the target. When another window
is above the panel, nothing is pressed and the files go to the transfer
folder.

On an X11 Linux desktop the session helper is an XDND drag source
(`crates/file-transfer/src/linux/xdnd.rs`): it offers the files as
`text/uri-list`, finds the XDND-aware window at the drop point and sends it
the drag's messages there, asking again for up to a second while the target
refuses, as browsers do at first. The target reads the files when they are
dropped and says whether it took them; one that has read them but never
answers keeps them. A Wayland compositor starts a drag only from a press on
the dragging client's own surface, which the helper does not have under the
user's pointer, so drops in a Wayland session go to the transfer folder.
That includes X11 apps under Xwayland: the X server does not know which
Wayland windows cover them.

## Chat

The chat bubble in the viewer's toolbar opens a chat with the person at the
computer. On the device, the MeshRMM Agent icon in the notification area
opens it, and a message from the technician opens it by itself. On a Mac it
is the menu bar item, and on Linux the tray icon or the session banner's
**Chat** button. A message from the device shows an unread mark on the
viewer's chat icon instead.

Messages go over their own peer-to-peer channel, never through the server.
Each is limited to 4 KiB of UTF-8, the latest 200 are kept in memory, and
nothing is written to disk. Chat ends with the connection. A Windows desktop
switch, such as a UAC prompt, recreates the device's chat window and clears
its history.

## Audio

The device's system audio (the output mix, not the microphone) plays in the
viewer. It starts muted, and the Agent captures and sends nothing while
muted. Turn it on with **Play remote audio** in the macOS or Linux gear menu
or by clearing **Mute audio** under **Settings → Troubleshooting** on
Windows; the choice is saved for the viewer's user. The Linux viewer plays
through PulseAudio or PipeWire's PulseAudio server.

Audio is 48 kHz stereo Opus at about 96 kbps, downmixed from surround, on a
channel of its own that drops audio instead of falling behind. Video pacing
leaves room for it. Peers without Opus use PCM16. Capture follows changes of
the default playback device.

## Recording

**Record video to Downloads** (macOS and Linux gear menu, **Session**;
Windows **Settings → Troubleshooting**) records the remote display on the viewer's
computer. A red **REC** item stays in the toolbar; click it to stop.

- Files are video-only Matroska (`.mkv`) under
  `Downloads/MeshRMM Recordings/session-…`, holding the H.264 or H.265 stream
  as received. Audio, chat and the viewer's own controls are not recorded.
- Recording starts at the next keyframe and starts a new part when the stream
  changes, for example when another display or quality is chosen, and when
  the viewer reconnects, so each part's timing starts from its own first
  frame.
- Frames are written as they arrive by a bounded background writer, so
  nothing is converted at the end. A disk error or a full queue stops the
  recording with a message and leaves the session running.
- Disconnecting saves what was captured and stops recording.
- A recording keeps the video running while the viewer is minimised (see
  [minimised viewer](#minimised-viewer)).

## Annotations

The pen icon turns on drawing, in view-only sessions too. Drag on the remote
view to draw and right-click to erase. While it is on, the mouse draws
instead of reaching the device; the keyboard still does, unless the session
is view only, which keeps keys, pastes and dropped files off the device
whatever the pen does. The Agent draws the
red strokes in a click-through window above everything else on the viewed
monitor, so the user sees them and they appear in the video and in
recordings. Turning the pen off, switching displays or ending the session
erases them. There are no annotations on the background desktop.

## Toolbox, credentials and power

- The toolbox button runs the user's scripts and sends library files to the
  device. See [toolbox](toolbox.md).
- The key icon prompts for, fills and forgets credentials saved on the
  device. See [credential autofill](credential-autofill.md). Its menu also
  lists the credentials MeshRMM keeps for the device and its company, under
  **Fill a stored credential**, to fill into a sign-in, lock screen, UAC,
  macOS authorization or Linux polkit prompt without seeing the password.
  See [credential passthrough](credential-passthrough.md).
- The power button restarts the device, into Safe Mode with Networking if
  wanted. See
  [restart and Safe Mode](maintenance-controls.md#restart-and-safe-mode).

## What the user sees

Unless company policy turns them off, the person at the computer sees:

- **A banner** at the top of the primary screen with the technician's name,
  while their desktop is shared. Click it to collapse it to a small tab and
  drag it sideways to move it. It never takes keyboard focus. Administrators
  turn it off under **Settings → Remote sessions**; chat still works without
  it.
- **A border** on the viewed monitor: a three-pixel red outline, or one on
  each monitor in **All displays**. It is left out of the video and cannot
  be clicked. **Highlight viewed monitor on agent** turns it off for a
  session; the company sets the default. Linux devices have no border, so the
  viewers leave the setting unchecked and disabled for them.
- **A [connection notification](maintenance-controls.md#connection-notification)**
  when the technician connects.

## Session options

These are chosen per session in the gear menu (macOS and Linux) or
**Settings** (Windows). The company sets the defaults of those marked *policy* under
**Settings → Remote sessions** in the website, and whether users may change
them; when they may not, the Agent enforces the default whatever the viewer
asks.

- **Prevent idle lock** (*policy*, on by default). A helper on the device
  holds a power request and sends tagged zero-movement input, which resets
  Windows' idle timer without moving the mouse or unlocking a locked
  computer.
- **Disconnect when idle** (*policy*, **Never** by default). Ends the session
  after the technician has been idle in the viewer for 5, 10, 15 or 30
  minutes or 1, 2, 4 or 8 hours. Input over the remote display, viewer
  controls and sent chat messages count as activity; time spent reconnecting
  does not.
- **On session close**: **No action** (default), **Lock** or **Logout**. What
  happens to the Windows session being viewed when the remote session ends.
  It is not saved: each session starts with **No action**. Logout does not
  save open work.
- **Clear clipboard on session close** (*policy*, on by default). Empties the
  viewed session's clipboard at the same point, before any lock. Windows
  clipboard history (Win+V) is left alone.
- **Hide wallpaper** while connected.

The close actions run once, when the server ends the session: the viewer
closed it, it was closed from the website, or an unreachable viewer reached
the idle timeout. They don't run while the viewer is reconnecting, when
nobody is signed in, on the background desktop, or when the Agent service is
updated or restarted. Lock and clear-clipboard run in a helper as the
signed-in user; logout uses `WTSLogoffSession`.

## Diagnostics

- The viewer logs to `%LOCALAPPDATA%\MeshRMM\remote.log` on Windows,
  `~/Library/Logs/MeshRMM/remote.log` on macOS and
  `~/.local/state/meshrmm-remote/remote.log` on Linux (under
  `$XDG_STATE_HOME`), rotated at 10 MiB with three older files kept.
  Connection, video and latency statistics are logged every 30 seconds, and
  ICE logs say whether the connection is `direct`, `turn`, or `turn over
  https` when the network blocks UDP and the relay goes through the server's
  HTTPS port. The overlay says so too.
- The diagnostics overlay (F12) updates every two seconds. It shows
  [where a frame's delay comes from](video.md#latency), stage by stage.
  In the browser, **skipped draws** counts late pictures the browser decoded
  but skipped painting to catch up with newer ones. A rising count can
  indicate that the viewer is struggling to keep up with the stream.
- Viewer preferences are in `MeshRMM/viewer-preferences.json` under
  Application Support (macOS) or `%APPDATA%` (Windows), and in
  `~/.config/meshrmm-remote/viewer-preferences.json` on Linux (under
  `$XDG_CONFIG_HOME`). `approved-servers.json` beside it lists the servers
  the technician [agreed to connect to](#starting-and-ending).
- An optional `remote.json` beside the executable (in `Contents/MacOS` on
  macOS) holds local settings: `auto_update` and `json_logs`.

## Updates

The viewer checks its server's update manifest at the start of each launch
from the website, after it has redeemed the link. For a newer release it
checks the signature and SHA-256, has a helper replace the executable or app
bundle (the Linux viewer replaces its own file), and relaunches with the
session it already holds. With no update, or
when the check can't reach the server, it carries on at once. A download that
receives nothing for 30 seconds, or takes more than 10 minutes, is given up
on, and the session starts with the version there is. A replacement that
fails rolls back, and what an interrupted update left is removed by a later
launch.

## Limits

- One viewer per device at a time.
- Video goes over a WebRTC data channel built for this, not an RTP track.
- Ctrl+Alt+Del needs the installed Windows service; a console-mode Agent
  cannot send it.
- The macOS viewer decodes 4:2:0 only.
- The Linux viewer decodes H.264 4:2:0 in software only, so it offers no
  H.265 or 4:4:4, and it draws its text with built-in Latin fonts: chat and
  script output in other scripts show placeholder boxes.
