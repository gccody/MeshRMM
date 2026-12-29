# MeshRMM

MeshRMM is a self-hosted remote monitoring and management tool with
low-latency remote desktop. A company runs one server, installs the Agent on
its computers, and its technicians connect to them with a native viewer or
from the browser. The server is a single Linux program that serves the
website, the API, the Agents' and viewers' connections, STUN/TURN, and the
Agent and viewer downloads. Nothing calls a hosted service.

MeshRMM is in heavy development and not production ready.

## Features

**Remote desktop**

- Native viewers for Windows, macOS and Linux, opened from the website with
  a one-time link. Video goes peer to peer over WebRTC, and through the
  server's built-in TURN relay only when no direct path exists, over the
  HTTPS port when a network blocks UDP.
- A browser viewer for when the native one isn't installed, with the native
  toolbar: clipboard, files, chat, sound, recording, annotations, the
  toolbox, credentials and restarts, in a current Chrome, Edge or Firefox,
  over WebRTC and WebCodecs.
- Hardware H.265 or H.264 at up to 60 FPS, in 4:2:0 or crisp-text 4:4:4, with
  software H.264 as the final fallback at both ends. Auto, Sharp and Smooth
  quality presets with an optional bandwidth limit; the bitrate follows the
  picture size and adapts to the network, lowering the frame rate and, for
  Auto and Smooth, the resolution when it must.
- Keyboard, mouse and wheel input, Ctrl+Alt+Del, and every monitor separately
  or all of them in one view. Console, Remote Desktop and background sessions
  are listed separately.
- Clipboard sync for text, rich text, images and files.
- File transfer in both directions: pickers, drag and drop, and copy and
  paste, with folders, checksums and a progress window.
- Chat between the technician and the person at the computer.
- System audio, local session recording to MKV, and on-screen annotations.
- Sessions reconnect by themselves, survive a restart of the remote computer,
  and can restart it into Safe Mode with Networking and back.
- A virtual monitor for computers that have none connected: Windows, macOS,
  and GNOME, KDE and sway on Linux.

**Unattended and background work**

- Background mode: a private desktop in Windows Session 0 with its own
  taskbar, Task Manager, File Explorer, Run dialog and the usual
  administration tools, which the signed-in user never sees.
- A remote terminal in the browser: PowerShell, Command Prompt, or a login
  shell, bash, zsh or sh, as SYSTEM/root or the signed-in user, in tabs, with
  no remote session needed, so headless servers get a shell too.
- A file browser in the website, as SYSTEM/root or the signed-in user:
  drives and users' folders, sortable listings that stay fast with tens of
  thousands of entries, downloads of files and of folders as ZIP archives,
  uploads of files and folders by drag and drop, new folders, rename, move,
  and delete to the Recycle Bin or Trash, every transfer checked with
  SHA-256 and resumable.
- Processes and services in the website, as SYSTEM/root, with no remote
  session: a live, sortable process list or tree with CPU, memory, users and
  command lines, ending a process or a whole tree after listing every one
  that will end, and starting, stopping, restarting and changing the startup
  type of Windows services, launchd jobs and systemd units.
- The Windows registry in the website, as SYSTEM: browse every root in the
  64-bit or 32-bit view, and create, edit, rename and delete keys and values
  of every common type.
- A toolbox of PowerShell, Command Prompt and shell (zsh or bash) scripts and a file library,
  private or shared, run and delivered from the website or the viewer as the
  signed-in user or as SYSTEM/root.
- Jobs that run a script or send a file on chosen devices, whole companies,
  tagged devices or every device, skip devices without the script's interpreter, wait for
  offline ones, and show each device's result and output live.
- Automation policies that run shared scripts, scan for and install
  updates, install and update applications, wake offline devices, or put
  devices in maintenance, every few minutes or hours, daily or weekly at a time in any time
  zone, once, or on each newly enrolled device, and notify when their jobs
  fail.
- Patch management: Agents scan for pending Windows Update, macOS Software
  Update, APT, DNF, pacman and zypper updates, with their category, severity and
  whether they need a restart; install chosen updates, categories such as
  security only, or everything, on one device or many, and restart never,
  if required or always after a warning; per-update results and a history,
  a fleet overview of pending security updates, failed installs and pending
  restarts, and alerts when updates or restarts stay pending.
- Application deployment: a library of applications to install with winget
  or Chocolatey on Windows, Homebrew formulae and casks on macOS, Flatpak or
  Snap on Linux, or a custom installer with silent arguments and a
  detection rule; install, update and uninstall on one device or many with
  per-application results; every device's outdated applications and a
  fleet view of them; policies that keep applications installed (new
  devices included) and up to date; alerts for failed installs and updates
  left pending.
- [Quick Support](docs/quick-support.md): help someone at a computer that
  isn't enrolled. They enter a one-time code in a portable program that asks
  before each connection and removes itself afterwards. Off by default.
- [Request help and self-service](docs/request-help.md): users ask for help
  from the tray, with a screenshot if they like, technicians claim requests
  from a live queue and connect without a second prompt, and users run the
  scripts and installs you approved for them.
- Saved Windows credentials, encrypted on the device, that fill sign-in and
  UAC prompts with one click.
- [Credential passthrough](docs/credential-passthrough.md): credentials kept
  for companies and devices that technicians fill into sign-in, lock screen,
  UAC, macOS authorization and Linux polkit prompts without seeing the
  passwords.
- [Local administrator passwords](docs/local-admin-passwords.md), as Windows
  LAPS manages them: a random password per device for the built-in
  Administrator or a named account on Windows, macOS and Linux, created if
  missing, kept encrypted on the server and rotated on a schedule and after
  each reveal. Policies by company or tag, reveals recorded in the audit
  log, and a rotation the device never confirmed keeps both passwords so
  the account is never locked out.

**Devices**

- A live device wall: online state, a screen thumbnail, and CPU and memory
  gauges on every tile, updated over a WebSocket.
- Companies to group devices by, such as each customer an MSP supports:
  filter the wall by company and enroll new devices straight into one.
- Tags in nine colors for every other grouping: tag devices one at a time
  or in bulk, filter the wall by any or all of some tags, and target jobs,
  policies, alert rules and the Updates and Software pages at them.
- Notes on each device, with who last edited them, a short history, and a
  warning instead of a silent overwrite when two people edit at once.
- Custom fields on devices and companies: text, numbers, dates, options,
  web addresses and encrypted secrets, which devices inherit from their
  company, the wall filters by, and toolbox scripts read and write.
- Resource monitoring: CPU, memory, network, uptime and disk space, live and
  as charts for the last hour, day or week.
- Hardware and software: operating system, model, serial number, processor,
  memory, disks, network adapters and signed-in users, and the installed
  applications with a change log, on each device's page; a fleet-wide search
  for which devices have an application in which version.
- Security posture: antivirus and endpoint protection with their
  definitions' age, the firewall, disk encryption (BitLocker, FileVault,
  LUKS), local administrators and Secure Boot on each device's page and
  across the fleet, with BitLocker recovery passwords escrowed, encrypted on
  the server, and revealed only with their own permission, and each reveal
  audited.
- Alerts: rules for devices going offline, low disk space, sustained CPU or
  memory load, failed scripts, updates or restarts pending too long,
  failed update installs, failed application installs, application
  updates pending too long, antivirus off or out of date, unencrypted disks
  and the firewall off, for every device, chosen companies or tags.
  Alerts are acknowledged and resolved in the website, resolve themselves
  when the condition passes, and notify by email, signed webhook, Slack,
  Discord, Microsoft Teams, ntfy, Pushover or Telegram.
- Reports: an executive summary, patch compliance, hardware and software
  inventories and alerts, for every device, chosen companies or tags, over
  the last 7 or 30 days, the previous month or chosen dates in a chosen time
  zone. Each is one HTML page that prints as PDF and downloads every table
  as CSV; schedules make them daily, weekly or monthly and email them.
- Monitors: the Agent watches services, processes, the event log, the
  journal or the unified log, other computers by ping, TCP port, website and
  certificate expiry, and toolbox script checks, whose exit codes set how
  severe the alert is, on its own schedule. Rules
  heal their alerts themselves by restarting the service, ending the process
  or running a shared script, recording every attempt, and can notify only
  when that fails.
- Wake-on-LAN: wake offline devices, one or many, from the website or a
  policy before a patch window. Online Agents on the same network send the
  magic packet, and the website shows which ones did and when the device
  came online.
- Maintenance windows: put devices in maintenance now or later, until a
  time or until someone ends it, from the device wall, a device's page,
  whole companies or tagged devices, or on a schedule with a policy. Their
  alerts, notifications and self-healing are held back, and scheduled
  automation skips them and says so, while people's own sessions, terminals
  and jobs run as usual; an update install can put each device in
  maintenance for as long as it takes.
- Enrollment with a single-use installer (Windows) or install command
  (macOS and Linux). Agents and viewers update themselves from the server and
  check a release signature first.
- Linux computers with or without a desktop: servers get monitoring, a
  terminal, the file browser, scripts and files, and X11, GNOME, KDE Plasma and wlroots
  desktops (sway, Hyprland) remote sessions too.

**Control for the company and the user**

- A session banner, a connection notification, and optional approval by the
  computer's user before a technician connects.
- Blocking the user's input, blacking out the screens with a message, a
  border on the viewed monitor, and locking, signing out or clearing the
  clipboard when a session ends.
- Company policy for all of these, set by administrators in the website.

**Accounts and access**

- Built-in accounts with passwords, authenticator apps, recovery codes and
  passkeys, plus optional single sign-on (OIDC) and SCIM provisioning.
- Custom roles built from a list of permissions, each covering every
  company or only chosen ones, so a team of technicians sees and works on
  its own customers' devices alone, and an audit log of
  sign-ins, changes, sessions, terminals, file transfers and changes, script
  runs, file deliveries,
  update installs, application installs, updates and uninstalls, wakes and
  jobs.
- Personal API tokens for scripts and integrations: each acts as its user,
  optionally limited to some permissions, expires, and is named in the audit
  log for everything done with it. Administrators can see and revoke every
  token, cap their lifetime, or turn them off.
- Email for invitations, resets and alerts is optional; without it the
  website gives one-time links to copy, and alerts go to webhooks.

**Self-hosting**

- One static binary or Docker image for x86_64 and arm64 Linux.
- SQLite or PostgreSQL.
- TLS from Let's Encrypt, from certificate files, or from a reverse proxy.
- Optional signing and notarization of the macOS builds with the company's
  own Developer ID, and optional Authenticode signing of the Windows builds
  with its own code signing certificate or Azure Trusted Signing.

## Supported platforms

| Component | Runs on |
|---|---|
| Server | Linux, x86_64 or arm64 |
| Agent | Windows 10 version 1903 or newer; macOS 12.3 or newer (in development); Linux, x86_64 or arm64, with systemd and glibc 2.28 or newer |
| Viewer | Windows 10 version 1903 or newer; macOS 12 or newer (releases ship an Apple silicon build); Linux, x86_64 or arm64, with an X11 or Wayland desktop, a Vulkan or OpenGL ES 3 driver, and glibc 2.28 or newer |
| Website | A current browser |

## Set up

You need a Linux machine, a DNS name with an A record to it, and TCP 443,
UDP 3478 and UDP 23000–24023 open from the internet. Those 1,024 relay ports
serve 512 remote sessions at once; [Running a MeshRMM
server](docs/self-hosting.md#sizing-the-relay-ports) says how to size them.
Without the UDP ports, sessions that need the relay go through port 443,
which is slower.

1. Start the server. It needs no settings. It uses the host's network, so Docker
   needn't publish the relay ports one by one, and runs as root to bind port
   443 there:

   ```sh
   docker run -d --name meshrmm --restart unless-stopped \
     --network host --user 0:0 \
     -v meshrmm-data:/var/lib/meshrmm \
     ghcr.io/gccody/meshrmm-server:latest
   ```

2. Open the setup link from `docker logs meshrmm`, with the server's address in
   it, and go on past the browser's warning about the certificate. Create the
   first administrator, then set the server's address on the **Server** page. It
   gets a certificate from Let's Encrypt for it.
3. Invite technicians under **Users**.
4. On each computer to manage, sign in to the website, choose **Add device**,
   and run the Windows installer or the macOS or Linux command it gives you
   within 30 minutes.
5. For a session with nothing to install, choose **This browser** from
   the arrow beside **Connect**. To use the native viewer, install it from
   **Remote app** by opening its download on Windows or pasting its command
   into a terminal on macOS or Linux. **Connect** remembers your choice
   of viewer for this account in this browser.

[Running a MeshRMM server](docs/self-hosting.md) covers the rest: installing
from the tarball with systemd, the other TLS modes, PostgreSQL, TURN, signing
the Agent and viewer with your company's certificates, backups, upgrades and
troubleshooting.

## Build from source

You need rustup, CMake and a C compiler, and Node.js 22.13 or newer. See
[development](docs/development.md) for the details and for running a local
server.

```sh
cargo build --release            # the Agent and viewer for this platform
cargo build -p meshrmm-server    # the server; build the website first
cd dashboard && npm ci && npm run verify
```

## Documentation

For operators and integrators:

- [Running a MeshRMM server](docs/self-hosting.md)
- [The API](docs/api.md): API tokens, errors, lists, and examples with curl
- [Audit log export](docs/audit-log-export.md): sending the audit log to a file
  or a syslog collector
- [Releases](docs/releases.md): what a release contains, signatures, and
  how to publish one
- [Security policy](SECURITY.md): how to report a vulnerability privately

For developers:

- [Architecture](docs/architecture.md): the components, how a session is
  set up, and how the server and the Agent are built
- [Development](docs/development.md): building, running, testing and
  installing local builds
- [Fuzzing](docs/fuzzing.md): the fuzz targets for what MeshRMM reads from
  other computers, and running them
- [Competitor research](docs/competitor-research.md): what other remote
  desktop and RMM products do better, ranked as candidate features
- [Roadmap](docs/roadmap.md): what comes before 1.0, in the order to build
  it
- [Devices](docs/devices.md): enrollment, companies, tags, notes, the
  device list, resource monitoring, updates and removal
- [Custom fields](docs/custom-fields.md): fields on devices and companies,
  secrets, and reading and writing them from scripts
- [Users and roles](docs/users-and-roles.md): roles, permissions and
  roles limited to some companies
- [Wake-on-LAN](docs/wake-on-lan.md): waking offline devices through online
  ones on their network, and what the sleeping computer needs
- [Maintenance windows](docs/maintenance-windows.md): putting devices in
  maintenance, what it holds back and what happens when it starts and ends
- [Remote sessions](docs/remote-sessions.md): what the viewer does and how
  each feature behaves
- [Quick Support](docs/quick-support.md): helping someone at a computer that
  isn't enrolled, with a one-time code, and its threat model
- [Video](docs/video.md): capture, encoding, negotiation and presentation
- [Maintenance controls](docs/maintenance-controls.md): input blocking,
  blackout, notification, approval, restart and Safe Mode
- [Background mode](docs/background-mode.md): the Session 0 workspace and its
  built-in tools
- [Request help and self-service](docs/request-help.md): the tray's menu,
  help requests, and what users may run themselves
- [Remote terminal](docs/terminal.md): shells in the browser, and how
  their traffic and flow control work
- [File browser](docs/files.md): browsing and changing a device's files,
  and how downloads and uploads stream and are checked
- [Remote tools](docs/remote-tools.md): a device's processes, services and
  Windows registry, and how they're listed and changed
- [Toolbox](docs/toolbox.md): scripts and files
- [Patch management](docs/patch-management.md): scanning for and installing
  operating system updates
- [Application deployment](docs/application-deployment.md): the application
  library, package managers and custom installers, and installing, updating
  and uninstalling third-party applications
- [Automation](docs/automation.md): jobs on many devices and scheduled
  policies
- [Hardware and software](docs/hardware-and-software.md): what the Agents
  collect, how the server stores and searches it, and its API
- [Security posture](docs/security-posture.md): what the Agents check, the
  recovery keys they escrow, and the fleet view
- [Alerts](docs/alerts.md): rules, alerts and notification channels
- [Reports](docs/reports.md): report templates, schedules and what each
  report counts
- [Monitors and self-healing](docs/monitors.md): checks the Agent runs, and
  fixing problems automatically
- [Credential autofill](docs/credential-autofill.md)
- [Credential passthrough](docs/credential-passthrough.md)
- [Local administrator passwords](docs/local-admin-passwords.md): policies,
  rotation and its two-phase commit, reveals, and each platform's account
- [Screen thumbnails](docs/screen-thumbnails.md)
- [macOS Agent](docs/macos-agent.md)
- [The macOS login window](docs/macos-login-window.md): what any program needs
  to run there, for other projects too
- [Linux Agent](docs/linux-agent.md)
- [Platform parity](docs/platform-parity.md): what the Agent does on
  Windows, macOS and Linux, and why the gaps exist
- [Transport security](docs/transport-security.md)
- [The website](dashboard/README.md) and [the marketing page](site/README.md)

## License

MeshRMM is released under the [MIT License](LICENSE). The components it
includes from other projects keep their own licenses, listed in
[THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt).
