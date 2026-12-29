# Linux Agent

The Agent runs on 64-bit x86 and Arm Linux with systemd and glibc 2.28 or
newer, which covers the distributions released since 2018. It runs on servers
without a desktop as well as on desktops, and this page says where it
differs from the Windows and macOS Agents.

## What works

On every Linux computer, servers included:

- **Devices.** Enrollment, online state,
  [resource monitoring](devices.md#resource-monitoring), automatic updates,
  restart and uninstall from the website.
- **[Toolbox](toolbox.md).** Shell scripts run with bash (or `sh` where
  there is no bash), as root or as the user at the console, and files go to
  that user's Documents transfer folder, or to `/srv` when nobody is signed
  in.

With a graphical session on the computer's screen, remote sessions too:

- **Video.** The session's display server is captured: X11 directly, GNOME
  on Wayland through Mutter's screencast interface, KDE Plasma on Wayland
  through KWin's, and wlroots compositors such as sway and Hyprland through
  wlr-screencopy. With NVIDIA's proprietary driver (520 or later), NVENC
  encodes the frames as H.264 or H.265, in 4:4:4 where the GPU can, at up to
  60 frames a second. On Intel and AMD GPUs, VA-API encodes them as H.264
  or H.265 4:2:0 at up to 60 frames a second, where Intel's media driver
  or Mesa's VA-API driver is installed. On GNOME and KDE Plasma on
  Wayland, PipeWire hands over DMA-BUFs, which OpenGL ES converts to YUV on
  the GPU that drew them, through `libEGL` and that GPU's EGL driver: into
  CUDA memory for NVENC, into VA-API's own surfaces for VA-API, and back
  into memory for OpenH264. A frame can arrive before the GPU has drawn it,
  which NVIDIA's driver lets a reader see, so the Agent asks the compositor
  for explicit sync (GNOME has it) and waits for each frame's timeline point.
  The first frame each way is checked against the
  CPU's conversion; a way that fails is dropped for the next. Elsewhere
  OpenH264 encodes them in
  software as H.264 4:2:0, at up to 30 frames a second, scaling a display
  larger than 3840 × 2160 down to fit. **All displays** shows every monitor
  in one view: X11 captures the root window's area around them, and Wayland
  captures each output in a stream of its own and draws them together on
  the CPU, scaled to fit 3840 × 2160. While the viewer draws the pointer,
  GNOME sends its shape beside the frames; with several monitors that keeps
  the frames themselves from coming, so the Agent then records each area a
  second time, only for the pointer's shape, and starts the capture again
  when a second monitor is connected. GNOME on Wayland refuses screen capture at its
  login screen and while its screen is locked. When the console's session
  is locked, the Agent unlocks it through logind, so the technician sees the
  desktop, and locks it again when the remote session ends; the session
  banner tells the user. A lock during the remote session is handled the same
  way: the helper checks the session's `LockedHint` every second, and when
  it is set, capture restarts, meets GNOME's refusal and unlocks the session
  as at the start. Showing the lock screen instead was ruled out: GNOME
  captures none, reading it from the display controller would show the
  signed-in user's screen to a helper that has no business with it, and the
  technician would still have to type the user's password. GNOME's Wayland login screen (GDM) is read from the
  display controller instead: the root coordinator reads the buffer the
  screen shows through DRM/KMS and hands it to the login screen's helper
  (see [Processes](#processes)), which encodes it like any other capture.
  The helper reads a buffer laid out linearly, as in virtual machines, on
  the CPU, and imports any other layout, such as NVIDIA's tiled ones, on
  the GPU through EGL, converting it there for NVENC, VA-API or OpenH264.
  Each monitor is read from its own CRTC, so Display 1, Display 2 and All
  displays all show GDM. A monitor GNOME turns keeps its buffer's size and
  holds the picture turned, so the helper asks Mutter how each monitor is
  turned and turns the picture back on the CPU; a turned monitor whose
  buffer only the GPU can read fails with a clear message, and turning a
  monitor while it is shown restarts its capture. The pointer comes from
  the display's cursor plane and is drawn in on the CPU. While GDM is
  shown, the helper tells GNOME's session manager the login screen is busy,
  so it neither dims nor blanks it, and a screen that blanked already is
  turned on again; the coordinator taps Shift when the capture starts, which
  lifts the black curtain GDM draws over an idle login screen. Once someone
  signs in, the session follows them to their desktop and the login
  screen's buffers are no longer read. X11
  sessions, GNOME's included, show their login and lock screens, and so do
  KDE Plasma on Wayland (SDDM's login screen and Plasma's lock screen) and
  the wlroots compositors (greetd's greeters in cage or sway, and swaylock).
  Other Wayland compositors offer no capture interface the Agent can use
  without asking the user each time; at their login screens the display
  controller is read as at GDM's, and so is SDDM's when its KWin refuses
  its screencast, with each monitor placed and scaled as that compositor
  tells its clients. **All displays** places monitors as the compositor
  does on GNOME, KDE Plasma, sway and Hyprland, at mixed scales too, and
  the pointer lands on each where the viewer points.
- **Input.** A virtual keyboard and pointer from uinput carry the viewer's
  keys and pointer. The display server reads them like real devices, so
  input reaches the lock and login screens too, and the session's own
  keyboard layout applies. The desktop repeats a key for as long as it is
  down, so a release delayed by the network would type it over and over.
  The viewer therefore says ten times a second that keys are held, and the
  Agent lets go of all but modifiers after 300 ms without word from it, and
  presses them again once the connection is steady. **Type clipboard** presses the keys that type
  each character in the session's keyboard layout, which the session's
  helper reads from the X server or the Wayland compositor and maps with
  libxkbcommon, dead keys included. On X11 a character the layout lacks is
  bound to a spare keycode while it is typed; on Wayland it is skipped. In
  X11 sessions, the Agent tells the user's own
  keyboard and mouse from the viewer's, so the viewer shows the user's
  pointer while they use it and marks the monitor it is on.
- **Audio.** The default output's sound is captured through the PulseAudio
  protocol, which PulseAudio and PipeWire's `pipewire-pulse` both serve.
  Without `libpulse-simple` or a sound server, sessions have no audio.
- **Clipboard and file transfer.** Text, rich text, images and copied files.
  Wayland compositors with a data-control protocol (KDE, wlroots) are read
  directly, and GNOME through Xwayland. A Wayland login screen's Xwayland is
  left alone, so a greeter in cage, which has no data-control protocol, has
  no clipboard. Copied files go on an X11 clipboard
  as both `text/uri-list` and GNOME's `x-special/gnome-copied-files`, the
  only format Thunar, Caja and Nemo paste. **Send files** asks with zenity or
  kdialog. Files dropped on the remote view are dragged, with XDND, onto
  the window at the drop point in an X11 session, and go to the transfer
  folder in a Wayland session or when the window declines them.
- **Chat.** A chat window shows the conversation, with a box to answer in:
  Enter sends and Shift+Enter starts a new line. A message from the
  technician opens it, and the tray icon or the banner's **Chat** button
  opens it again. The session helper draws it itself on X11 and Wayland,
  on the CPU, so it needs no GPU and no toolkit installed. In an X11 session,
  xrdp's included, this and every other window of the Agent's needs
  `libxkbcommon-x11` (Debian and Ubuntu: `libxkbcommon-x11-0`), which most
  desktops install. Without it the approval prompt can't show, so nobody
  answers it.
- **Tray icon.** The Agent's icon stays in the desktop's tray while it
  runs, where the desktop shows StatusNotifierItems, as KDE Plasma and Ubuntu's
  GNOME do. During a session, clicking it, or its
  menu's **Chat** item, opens the chat window. Its menu, and the **MeshRMM
  Support** application for desktops without a tray, ask for
  [help and run self-service items](request-help.md).
- **Company policy.** The session banner is a notification that stays until
  the session ends. The connection notification is a notification too, and
  the approval prompt a window of the helper's own, like the chat window.
  A request that comes while the console's session has no helper, as just
  after the Agent restarts, tries again every second and shows the prompt
  as soon as the helper is back, with the time left of the request's own.
  A login screen usually runs no notification service, so it shows neither
  notification. logind tells the Agent
  whether the session is locked or at the login screen, and an X11 session's
  X server or GNOME's Mutter how long it has had no input (otherwise logind's
  idle hint). The
  lockers of wlroots compositors and Hyprland (swaylock, gtklock, hyprlock,
  waylock), and X11's i3lock and xsecurelock, tell logind nothing, so a
  session in which one of them runs counts as locked, and a Wayland
  session's compositor reports its idle
  time through `ext-idle-notify-v1`. A console with no session at all, as
  on a server, counts as locked and idle.
- **[Maintenance controls](maintenance-controls.md).** Blocking the user's
  keyboard and mouse grabs their input devices. Prevent idle lock inhibits
  the session's idle timer. Where the desktop has no D-Bus interface for
  that, as on sway or on Hyprland without hypridle, the helper holds an
  idle inhibitor on a transparent pixel of its own on the background
  layer. Hide wallpaper works on GNOME, KDE Plasma and
  Xfce; elsewhere, and at login screens, it is skipped quietly, since it
  only saves bandwidth and viewers ask for it by default. Linux display servers can't show the user a window that capture
  leaves out, so there is no blackout, display border or annotation drawing.
- **Session close actions.** Locking goes through logind, which asks the
  session's screen locker; a desktop without one, such as Xfce without
  light-locker or xfce4-screensaver, stays unlocked. Logging out asks
  the desktop (GNOME, KDE, Xfce) to log out without its confirmation dialog,
  and ends the logind session elsewhere. Clearing the clipboard runs in the
  user's session.
- **Restart.** The viewer offers only **Restart…**; Linux has no Safe Mode
  for the Agent, and no Ctrl+Alt+Del button.
- **Restarts after updates** show a desktop notification to every signed-in
  user, again as the restart nears, besides `shutdown`'s terminal warning
  ([patch management](patch-management.md#installing)).
- **[Screen thumbnails](screen-thumbnails.md)** of the console's session.
  GNOME and KDE show their screen-sharing indicator for the moment a
  thumbnail is captured.

There is no background mode on Linux. [Credential
autofill](credential-autofill.md#macos-and-linux) asks the signed-in user in
a window of the helper's own, checks what they type with PAM's `login`
service, keeps it in a file only root reads, and fills it only into that
user's prompts and login screens. A virtual
monitor for a computer without one comes from GNOME, KDE or sway, not X11
([video](video.md#computers-without-a-monitor)).
[Credential passthrough](credential-passthrough.md#linux) fills login
screens, lock screens and polkit dialogs, not GNOME's polkit dialog.

| Session | Capture | Needs |
|---|---|---|
| X11 | MIT-SHM, polled at the frame rate | the X server's cookie, from the session |
| GNOME on Wayland | Mutter's `org.gnome.Mutter.ScreenCast` D-Bus API and PipeWire | `libpipewire-0.3` |
| KDE Plasma on Wayland | KWin's `zkde_screencast_unstable_v1` and PipeWire | `libpipewire-0.3`, the Agent's desktop file |
| sway, Hyprland and other wlroots compositors | `zwlr_screencopy_manager_v1` | nothing more |

### Other sessions

Besides the console's, a remote session can show every session whose
display server draws while it is not on the screen, which the viewer's
user-session menu lists by user and kind, as it lists a Windows computer's
Remote Desktop sessions:

| Session | Found as | Named | Input |
|---|---|---|---|
| xrdp (xorgxrdp or Xvnc) | a logind X11 session with no seat, or xrdp's Xorg | `xrdp :10` | XTEST |
| TigerVNC and other VNC servers | a logind X11 session with no seat, or an `Xvnc` process | `VNC :2` | XTEST |
| A user's own `Xvfb`, `Xephyr` or `Xnest` | its process, serving no logind session | `Xvfb :99` | XTEST |
| GNOME remote login (GNOME 46 and later) | a logind Wayland session with no seat, marked remote | `GNOME remote login` | Mutter's remote desktop session |
| GNOME headless (`gnome-shell --headless`) | a logind Wayland session with no seat | `GNOME headless` | Mutter's remote desktop session |
| KDE Plasma off the console (KRdp, `kwin_wayland --virtual`) | a logind Wayland session not on `seat0` whose KWin listens on a socket | `KWin wayland-0` | KWin's `org_kde_kwin_fake_input` |
| sway or Hyprland off the console (a headless sway) | a logind Wayland session not on `seat0` whose compositor listens on a socket | `sway wayland-1` | `zwp_virtual_keyboard_v1`, `zwlr_virtual_pointer_v1` |
| Another seat's active session | a logind session on a seat other than `seat0` | the seat, `seat1` | XTEST; GNOME through Mutter; KWin, sway and Hyprland as off the console |

A logind session of type `tty`, which greetd's greeters start for a typed
command and SSH logins are, counts as a Wayland session when a compositor
listens in it, and as an X11 session when an X server runs in it, as
`startx` leaves one. The Agent finds a compositor by the Wayland socket it
listens on (`/run/user/<uid>/wayland-*`), and its session by its cgroup's
`session-N.scope`, else its `XDG_SESSION_ID`
(`agent/src/remote/linux/compositors.rs`). A session's helper is given that
compositor's socket, so a user with two compositors, each in its own
session, has two helpers, each on its own compositor.

With connection approval on, [its user is asked
first](maintenance-controls.md#each-desktops-own-user-is-asked). Choosing one of
its displays moves the session there: capture, input,
clipboard, files and chat use that session's helper, and the console's
helper is left as when the console changes. The viewer's input goes to the
session's own display server, which reads none of the coordinator's uinput
devices: XTEST makes the X server deliver it from its `Virtual core XTEST`
devices, which the session's helper then counts as the viewer's, a GNOME
session's capture runs inside a Mutter remote desktop session that also
takes the input, as GNOME's own remote desktop server does, and sway,
Hyprland and KWin take it from a virtual keyboard and pointer of the
helper's own, as `wtype` and KDE Connect send theirs
(`agent/src/remote/linux/wayland_input.rs`). A virtual keyboard carries
the session's keymap, or where the compositor has no keyboard yet, as a
headless sway may not, the one `XKB_DEFAULT_LAYOUT` names, else a US
keyboard's; text and passwords are planned in the keymap it carries. KWin
reads its fake input with its own keymap. The helper runs
as the session's user, so it reaches no other session. Audio and
Ctrl+Alt+Del are the console's, Block input blocks the computer's own
keyboard and pointer, and close actions act on the console's user. When such a session ends, the remote session shows the console again
and the technician is told. When the console shows no session at all, as on
a server with only xrdp sessions, a remote session starts on the first
offered session.

Not offered: the other sessions on `seat0`, such as a user switched away
from, which wait on their virtual terminals and draw nothing until they are
switched to; a login screen off `seat0`, such as GNOME's remote login
greeter; Wayland sessions off `seat0` of other compositors, such as
Weston, which offer no way in for input; another seat's inactive session;
and X servers run as root, which serve no user's desktop.

KWin lends its screencast interface and its fake input only to programs a
desktop file names, so the installer adds
`/usr/share/applications/meshrmm-agent.desktop`. KWin looks the file up in
the user's KService cache, which lists applications only when it was
built with Plasma's `XDG_MENU_PREFIX`; a Plasma session sets it, but a bare
`kwin_wayland` started over SSH doesn't, and is lent neither until the
user runs `XDG_MENU_PREFIX=plasma- kbuildsycoca6`. Its screencast needs
OpenGL compositing too.
SDDM's Wayland login screen runs a KWin of its own as the `sddm` user,
which finds desktop files only through `${XDG_MENU_PREFIX}applications.menu`.
SDDM sets no prefix and Kubuntu ships only `plasma-applications.menu`, so
the login screen's helper writes an `applications.menu` into
`~sddm/.config/menus`, marked as the Agent's, and uninstalling removes it.
KWin renders the frames with OpenGL; where it renders with llvmpipe and the
computer has no DRM render node, as in Hyper-V virtual machines, its frames
come back blank, and KDE's own screenshot tool shows the same.

## Install

The website's **Add device** dialog creates a one-time command for Linux:

```sh
{ echo AUTHORIZATION=<authorization>; curl -fsSL https://rmm.example.com/install-agent-linux.sh || echo exit 1; } | sudo sh -s -- https://rmm.example.com
```

The authorization goes in front of the script rather than after it, because
every user of the computer can read a running program's arguments.
`install-agent-linux.sh` downloads the server's build for the computer's
architecture (`meshrmm-agent-linux-x64` or `-arm64`) and runs
`meshrmm-agent --install` as root, which reads the authorization from its
standard input. That enrolls the computer
with the hex-encoded installer authorization, using its pretty host name or
host name as the device name, and installs:

- the executable, `/opt/meshrmm/meshrmm-agent`;
- the `meshrmm-agent.service` systemd service, enabled and started;
- KWin's desktop file, `/usr/share/applications/meshrmm-agent.desktop`;
- the configuration, WebRTC identity, logs and update state in
  `/var/lib/meshrmm-agent`, which only root can read.

Running the command on an enrolled computer repairs the install and keeps
its device identity. The installed Agent runs until the new files are in
place, and is put back if anything goes wrong, so a repair that fails leaves
the computer online. `sudo /opt/meshrmm/meshrmm-agent --uninstall` removes
everything. If something can't be removed it goes on with the rest, says what
is left and exits with an error; the executable stays then, to run it again.

To install on many computers, make a
[deployment token](devices.md#deployment-tokens). Its command is the same,
carrying the token instead of a one-time authorization, and runs as root
without `sudo`, for configuration management or a script run as root:

```sh
{ echo AUTHORIZATION=<authorization>; curl -fsSL https://rmm.example.com/install-agent-linux.sh || echo exit 1; } | sh -s -- https://rmm.example.com
```

Every computer that runs it joins the token's company until the token
expires, is revoked or reaches its limit. The script exits non-zero with the
reason when enrollment fails.

Run without installing it, the same build is the
[Quick Support](quick-support.md) program when it carries a code.

## Processes

- systemd runs the **root coordinator**, which keeps the signaling
  connection and the WebRTC session.
- The coordinator asks logind for the computer's sessions every second,
  looks for X servers that serve none (by their processes' command lines),
  and starts a **session helper** in each X11 or Wayland session, login
  screens included, and for each such X server, as the session's user. A
  helper gets the session's display variables from the session's own
  processes (GNOME and KDE keep them in the user's systemd services; an X11
  session's must name its display), the X server's `-auth` file when they
  name none, and one end of a socket pair to talk to the coordinator on. The
  coordinator keeps the `/dev/uinput` descriptors, which only root can open,
  and injects the console's input itself. A helper that stops starts again
  after five seconds, and every helper ends with the coordinator. A desktop
  may listen on its Wayland socket seconds before any of its processes name
  its Xwayland, as GNOME does at a sign-in. In the first two minutes of a
  session, a helper that lacks such a variable starts again as soon as a
  process of the session has it, so it doesn't stay without a clipboard.
- A Wayland login screen's helper on `seat0` gets a second socket, on which
  it asks the coordinator for the screen's picture when its compositor
  won't be captured (`agent/src/remote/linux/kms.rs`). Reading the buffer a
  display shows takes root (`CAP_SYS_ADMIN`) or being the compositor, so the
  coordinator reads the display controller: each time it finds the
  framebuffer the CRTC scans out, exports it as a DMA-BUF, closes its own
  handles, and passes the descriptor over the socket, the pointer's plane
  beside it when the viewer wants the pointer drawn in. It answers only
  while that login screen's session holds the console and its virtual
  terminal is the active one, so the helper, which runs as the login
  screen's user, is shown only what that user already draws, never a
  signed-in user's desktop, and never holds the DRM device itself.
- The console is the active session on `seat0`. Remote sessions and
  thumbnails use its helper, and a session moves to another helper when the
  console changes. A session with a display server of its own (see
  [Other sessions](#other-sessions)) is offered beside it, its displays
  listed by its helper every five seconds.
- Blocking the user's input needs root, so the coordinator grabs the
  devices itself.

The coordinator logs to `/var/lib/meshrmm-agent/agent.log`, and each helper
to its user's `~/.local/state/meshrmm/agent-session-helper.log`.

## Updates

The coordinator updates the Agent as the other platforms do: on the
[spread-out six-hour schedule](devices.md#agent-updates), and postponed while
a remote session or a job is running, it downloads a newer
`agent-linux-x64` or `agent-linux-arm64` release and checks its SHA-256 and
[release signature](releases.md#release-signatures). It stages the release
beside the installed executable and starts its `--apply-update` in a
transient systemd unit, which outlives the service: the new Agent waits for
the coordinator to stop and exchanges the two executables. A systemd service
of its own, `meshrmm-agent-update.service`, then restarts the Agent, and puts
the previous executable back if the new coordinator doesn't keep running or
doesn't [connect to the server](devices.md#agent-updates).

That service is there from just before the exchange until the update is
settled, and runs the build that isn't installed: the previous one, once they
are exchanged. systemd starts it again if it is killed or the computer
restarts. So whatever interrupts an update, the computer ends up with the
confirmed new build or the previous one, and the previous one is removed only
once the new one has connected.

Package managers the Agent runs for update and application scans, installs
and uninstalls start in a transient systemd scope of their own (`systemd-run
--scope`), outside the service's control group, and write to unnamed files
rather than pipes. So when the Agent stops anyway, by a crash, a
`systemctl restart` or an update past its 24 hours, an `apt-get`, `dnf` or
`zypper` transaction runs to its end instead of being killed halfway; its result is
lost with the Agent. The Agent still stops it at its time limit, and systemd
a minute after that if the Agent is gone. This needs systemd recent enough to
stop a scope at a time limit (`RuntimeMaxSec=` on scopes); without it, or
without systemd, they stop with the service as before. Session helpers,
terminals and toolbox scripts stay in the service and stop with it.

## Development

`meshrmm-agent --console --config agent.json`, run in a desktop session,
streams that session. Input needs root or write access to `/dev/uinput`.

`scripts/build-agent-linux.sh [x64|arm64]` builds the Agent with
cargo-zigbuild against glibc 2.28, so it builds the same on Linux and macOS
hosts; it needs zig and CMake. The builds load PipeWire and PulseAudio only
when a session uses them, and need nothing beyond glibc otherwise.

The ignored tests in `agent/src/remote/linux/snapshot.rs` capture and encode
the session they run in, and save the thumbnail as
`/tmp/meshrmm-snapshot.jpg`; run them in a desktop session, with its display
variables set. `input::tests::creates_the_virtual_devices` needs root.
