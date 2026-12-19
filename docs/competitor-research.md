# Competitor research

What other remote desktop and RMM products do better than MeshRMM, and what
MeshRMM could add, ranked by value for the effort. Researched on 2026-12-18.

Each gap was checked against this repository's docs and code before being
listed; the file references say where MeshRMM stands today. Most competitor
details come from vendor docs and changelogs, so treat vendor claims as
claims. Strike an item through, or delete it, once it ships.

Products covered:

- **Open-source remote desktop:** RustDesk, MeshCentral, Apache Guacamole,
  KasmVNC, NoMachine, Sunshine and Moonlight, Selkies.
- **Commercial remote support:** TeamViewer, AnyDesk, Splashtop,
  ConnectWise ScreenConnect, BeyondTrust Remote Support, GoTo Resolve and
  LogMeIn Rescue, Zoho Assist, RealVNC Connect, Chrome Remote Desktop,
  Microsoft Quick Assist and Intune Remote Help.
- **Open-source RMM:** Tactical RMM, MeshCentral, NetLock RMM, Fleet and
  osquery, Wazuh, Uptime Kuma.
- **Commercial RMM:** NinjaOne, Datto RMM, N-able, Kaseya VSA, Level,
  Action1, ImmyBot, Atera, Syncro, Pulseway.
- **Streaming techniques:** Parsec, Citrix HDX, Microsoft RDP, Amazon DCV,
  Omnissa Blast, HP Anyware, Chrome Remote Desktop, Apple Screen Sharing.

## Where MeshRMM is already ahead

- **Video:** peer-to-peer WebRTC with H.264/H.265 and 4:4:4 is well ahead of
  MeshCentral, which sends image tiles through its server.
- **Wayland:** GNOME, KDE and wlroots are supported. Wayland is RustDesk's
  most-upvoted issue.
- **Background mode** does what ScreenConnect's Backstage does, which
  reviewers call that product's best feature.
- **UAC and sign-in prompts** stay on screen and are filled from stored
  credentials, which beats elevation in Intune Remote Help and ScreenConnect.
- **Already done, still requested elsewhere:** tags, screen thumbnails, runs
  that wait for offline devices, several policies per device, configurable
  device-list columns, script output into several custom fields, and
  maintenance windows with self-healing. Tactical RMM has open requests for
  most of these.
- **Already present, so not listed below:** client-drawn cursor shapes,
  static refinement after a keyframe, pausing while minimised, Opus with
  in-band FEC, a virtual monitor for headless computers, reconnecting after a
  restart, Safe Mode, Wake-on-LAN, blackout and input blocking, approval,
  annotations, chat, detect-and-fix script monitors, and an executive summary
  report.

## Quick wins

Small effort, high payoff.

### Q1. Script parameters and built-in variables

- **Others:** Tactical RMM scripts have default arguments changeable at run
  time, secret environment variables kept out of logs, and
  `{{agent.*}}`/`{{client.*}}` variables
  ([docs](https://docs.tacticalrmm.com/functions/scripting/)). NinjaOne
  scripts take up to 20 typed variables prompted at run time
  ([docs](https://www.ninjaone.com/docs/scripting-and-automation/using-variables-automation-scripts/),
  [types](https://www.ninjaone.com/docs/scripting-and-automation/automation-script-variable-types/)).
- **MeshRMM:** a script gets only custom fields as `MESHRMM_FIELD_<KEY>`
  (`docs/toolbox.md`, `docs/custom-fields.md`); its input is empty
  (`docs/toolbox.md:42`).
- **Do:** let each toolbox script declare typed parameters (text, number,
  yes/no, choice, secret, custom-field reference) with defaults and
  required flags. The Run dialog, jobs, policies and self-healing actions ask
  for them; the Agent passes them as `MESHRMM_PARAM_*`. Mask secrets in the
  audit log and output. Also set `MESHRMM_DEVICE_ID`, `MESHRMM_DEVICE_NAME`
  and `MESHRMM_COMPANY_NAME` for every run.
- **Status:** done; see [parameters](toolbox.md#parameters). Not done: a
  custom-field reference type, since a script already reads its device's
  custom fields, and secrets in policies and alert rules, which keep none
  (a secret custom field covers that). Script checks get no device
  variables.

### Q2. Notification channels that each service understands

- **Others:** MeshCentral has Telegram, Discord, Slack, Pushover, ntfy, Zulip
  and Twilio SMS
  ([config schema](https://raw.githubusercontent.com/Ylianst/MeshCentral/master/meshcentral-config-schema.json)).
  Uptime Kuma has 90+ providers. Tactical RMM templates webhook URLs and
  bodies ([alerting](https://docs.tacticalrmm.com/functions/alerting/)).
- **MeshRMM:** email and a signed generic webhook whose `text` field suits
  Slack and Mattermost only (`docs/alerts.md:162-205`). Discord expects
  `content`, Teams Workflows an Adaptive Card, ntfy a plain-text body.
- **Do:** channel kinds that build each service's payload (Discord, Teams,
  ntfy, Pushover, Telegram), or a body template with `{{alert.*}}`
  placeholders. Optionally repeat the notice for alerts left open.
- **Status:** started; Slack, Discord, Microsoft Teams, ntfy, Pushover and
  Telegram channels build each service's own message, and send a burst as
  one digest; see [notification channels](alerts.md#notification-channels).
  Not done: a body template for the generic webhook, and repeating the
  notice for alerts left open.

### Q3. View-only, clipboard and file direction permissions

- **Others:** Intune Remote Help separates "View screen" from "Take full
  control" in RBAC
  ([docs](https://learn.microsoft.com/en-us/intune/remote-help/plan)).
  RustDesk has one-way clipboard and one-way file transfer options and, since
  1.4.5, per-user control permissions. KasmVNC logs and rate-limits the
  clipboard ([KasmVNC](https://kasm.com/kasmvnc)).
- **MeshRMM:** only `sessions.connect`, `sessions.connect_background` and
  `sessions.close_any` (`server/src/rbac.rs:133-135`). View only and
  clipboard sync are choices in the viewer.
- **Do:** add `sessions.control`, and clipboard and file permissions or
  policies per direction (to the device, from it). The Agent enforces them,
  as it already enforces locked policy defaults.

### Q4. Zoom and actual size in the viewer

- **Others:** RustDesk has original/adaptive view styles, scrollbar or edge
  scrolling, follow remote cursor and follow remote window
  ([settings](https://rustdesk.com/docs/en/self-host/client-configuration/advanced-settings/)).
  Guacamole zooms in 10% steps and with pinch.
- **MeshRMM:** fit-to-window only.
- **Do:** 1:1 with scrolling or edge-pan, zoom steps, and optionally follow
  the remote cursor. A 4K remote screen is unreadable on a laptop today.

### Q5. Ticket field and session webhooks

- **Others:** Splashtop SOS starts sessions from Autotask, Freshservice,
  Zendesk and other tickets
  ([datasheet](https://www.splashtop.com/api/assets/7u4nZJ1hnWjeuIsx3fzMjA/Splashtop-SOS-Datasheet.pdf)).
  BeyondTrust filters reports by external ticket reference
  ([docs](https://docs.beyondtrust.com/rs/docs/cloud-reports)).
- **MeshRMM:** webhooks are for alerts only (`docs/api.md:487-504`); the
  connect dialog takes a reason (`docs/maintenance-controls.md`).
- **Do:** an optional ticket reference beside the reason; signed
  `session.started` and `session.ended` webhooks carrying technician,
  device, duration, ticket and notes; documented stable deep links for
  Connect buttons in PSA tools.

### Q6. Session history, notes and ratings

- **Others:** Zoho Assist asks for notes at the end and runs customer and
  technician surveys
  ([notes](https://help.zoho.com/portal/kb/articles/session-notes),
  [surveys](https://www.zoho.com/assist/features/customer-technician-survey.html)).
  BeyondTrust's session reports link transcript and recording. LogMeIn
  Rescue reports technician performance.
- **MeshRMM:** sessions are raw audit events only; chat is never stored
  (`docs/remote-sessions.md:400-402`).
- **Do:** a Sessions tab per device and a fleet report (technician, start,
  duration, reason or ticket, direct or relayed, files moved, how it ended);
  a note prompt when the viewer closes, optionally added to device notes; an
  opt-in chat transcript upload; an optional 1–5 rating shown by the tray
  helper, with a satisfaction section in Reports.

### Q7. Latency breakdown in the diagnostics overlay

- **Others:** Moonlight shows host latency, round trip and decode time;
  Parsec shows encode, decode and network
  ([Parsec](https://support.parsec.app/hc/en-us/articles/32381603663636-Stream-Overlay-Stats-and-Logging)).
- **MeshRMM:** `remote/src/debug.rs` shows only the latest remote encode,
  although `ConnectionStats` has `rtt_ms`, `decode_ms` and `render_ms`.
- **Do:** show round trip, decode, queue wait and present time, and estimate
  capture-to-present from `capture_timestamp_us` plus a clock offset learned
  on the control channel. Do this before the video items below, to measure
  them.

### Q8. Smaller items

- **Command palette:** Ctrl+K search over devices (name, serial, IP, user),
  companies, scripts, alerts and pages, with actions such as "Connect to X"
  and "Terminal on X". Level added one in 2026
  ([changelog](https://feedback.level.io/changelog)).
- **Annotations:** a fading laser pointer, colours, undo, arrows. Quick
  Assist has a laser pointer. Today strokes are red and erased all at once
  (`docs/remote-sessions.md:440-450`).
- **Screenshot button** in the viewer, to a file or the clipboard.
- **Monitor types:** a push or heartbeat URL that alerts when it goes quiet,
  DNS record checks, a JSON-path condition on website checks (as Uptime Kuma
  has).
- **Script check severity:** exit codes mapped to info, warning or critical,
  and a chart of each check's `value` over time. Tactical RMM has both or
  has them requested. Today any non-zero exit fails (`docs/monitors.md:29`).
- **Audit log to syslog** or a JSON-lines file. MeshCentral has syslog
  output; today the log is API only (`docs/api.md:134-140`).
- **Scheduled server backups:** `VACUUM INTO` or `pg_dump` bundled with the
  instance key, encrypted with a passphrase, to a path or S3, with
  retention, a last-backup status and a `restore` command. MeshCentral has
  `autoBackup`. Today backups are manual (`docs/self-hosting.md:861-910`).
- **More interpreters:** PowerShell 7, Python, and the shebang line on macOS
  and Linux. Today scripts are PowerShell, Command Prompt or shell
  (`docs/toolbox.md:19-20`).
- **Patch exclusions:** a KB or package blocklist per company or tag,
  auto-approval after N days, and letting the user postpone a restart a set
  number of times. NinjaOne and Level have these.
- **Swap mouse buttons and reverse the wheel** in the viewer (MeshCentral,
  RustDesk).
- **Recent and pinned devices** on the device wall.
- **Device health score** from data already collected: open alerts, pending
  security updates, antivirus, firewall, encryption, disk, last seen
  ([N-able](https://documentation.n-able.com/remote-management/userguide/Content/health_score.htm)).

## Bigger bets

High value, medium or large effort.

### B1. Several technicians in one session

- **Others:** MeshCentral streams one desktop to several browsers and makes
  expiring, revocable guest links
  ([blog](https://meshcentral2.blogspot.com/2020/11/meshcentral-desktop-sharing-and.html)).
  BeyondTrust invites technicians or a team queue, transfers ownership and
  puts sessions on hold
  ([docs](https://docs.beyondtrust.com/rs/v24.3/docs/web-collaboration)).
  Guacamole shares view-only or full-control links. NoMachine and Splashtop
  allow several viewers.
- **MeshRMM:** one viewer per device; a second gets a busy response
  (`docs/remote-sessions.md:77`, `:545`).
- **Do:** encode once and send the same packets over N data channels, or
  through a forwarder on the server for relayed sessions. Roles of owner,
  controller and observer, a pass-control button, ownership transfer, chat
  shared between technicians, then expiring view-only invite links for
  outside vendors, audited.

### B2. Recording enforced by policy, kept on the server, played in the website

- **Others:** ScreenConnect keeps recordings on its server
  ([docs](https://docs.connectwise.com/ConnectWise_ScreenConnect_Documentation/Get_started/Administration_page/Audit_page)).
  TeamViewer Tensor has an "Enforce auto recording" rule
  ([docs](https://www.teamviewer.com/en-us/global/support/knowledge-base/teamviewer-tensor/security/)).
  Guacamole 1.6 plays recordings in the browser with activity and keystroke
  histograms ([release](https://guacamole.apache.org/releases/1.6.0/)).
  BeyondTrust 25.3.1 records every command shell action
  ([notes](https://docs.beyondtrust.com/rs/changelog/remote-support-25-3-1-release-notes)).
- **MeshRMM:** opt-in, video only, MKV in the technician's Downloads folder
  (`docs/remote-sessions.md:420-438`). Terminal traffic is never stored
  (`docs/terminal.md:154`).
- **Do:** a company policy "Record all sessions". Store the H.264/H.265 as
  produced, with no re-encode, uploaded in chunks with the file browser's
  resumable upload code, or recorded by the Agent so it can't be tampered
  with. Retention setting, its own permission, every viewing audited.
  Playback in the website with the browser viewer's WebCodecs path, on a
  timeline marked with control changes, chat, file transfers and
  Ctrl+Alt+Del. Optional asciicast-style terminal transcripts under the same
  policy.

### B3. Quick Support without enrollment

- **Others:** Splashtop SOS (9-digit code,
  [docs](https://www.splashtop.com/features/attended-access)), ScreenConnect
  (link or code,
  [docs](https://docs.connectwise.com/ConnectWise_ScreenConnect_Documentation/Get_started/Remote_support_guide)),
  Chrome Remote Desktop (single-use code, reconfirm every 30 minutes,
  [docs](https://support.google.com/chrome/answer/1649523)), RealVNC Connect
  8 (two-minute codes), Quick Assist, MeshCentral Assistant
  ([docs](https://docs.meshcentral.com/meshcentral/assistant/)).
- **MeshRMM:** enrollment with a single-use installer only
  (`docs/devices.md:8-40`).
- **Do:** a portable, signed build that runs as the user with no service and
  the same WebRTC path, joins with a short code or a per-technician or
  per-company link, always asks the user's approval, and deletes itself on
  exit. A "Run elevated" button installs a temporary service through UAC for
  Ctrl+Alt+Del and the secure desktop. "Keep this computer managed" turns it
  into a normal enrollment.

### B4. "Request help" and self-service in the tray menu

- **Others:** "Taskbar agent application" is Tactical RMM's most-upvoted
  open issue (#253). NinjaOne's tray runs approved automations as SYSTEM and
  takes help requests with screenshots
  ([blog](https://www.ninjaone.com/blog/system-tray-end-user-self-service/)).
  Datto and Syncro create tickets from the tray
  ([Datto](https://rmm.datto.com/help/en/Content/5AGENT/AgentTicketing.htm)).
  Splashtop's service desk queues and routes requests
  ([blog](https://www.splashtop.com/blog/enhanced-remote-support-service-desk-capabilities)).
- **MeshRMM:** the tray icon shows the service is running, plus chat during
  a session (`docs/devices.md:549`).
- **Do:** per-company tray menu with **Request help** (text and optional
  screenshot, into a queue technicians claim, with approval already given
  because the user asked, and a webhook or email), approved toolbox scripts
  and apps the user can run or install with audit, links, and the device's
  name and IP for phone support. Carry the request into the session history
  (Q6).

### B5. Tunnels through the Agent

- **Others:** MeshCentral Router maps local ports through an agent and
  relays RDP, SSH and VNC to machines without one
  ([README](https://github.com/Ylianst/MeshCentral)). RustDesk has
  `enable-tunnel`. NetLock offers jump-host access to network devices.
- **MeshRMM:** the only tunnels are TURN transport (`docs/architecture.md:93`).
- **Do:** forward a local port over a WebRTC data channel to any host and
  port the Agent can reach: its own RDP or SSH, a printer's or switch's web
  page. Gated by a permission, a per-company allow-list and an audit entry.
  The website can offer HTTP pages and SSH directly.

### B6. Smart tags and saved views

- **Others:** Fleet labels can be dynamic, and Fleet policies are yes/no
  queries with a pass rate and a remediation each
  ([docs](https://fleetdm.com/docs/configuration/yaml-files)). NinjaOne
  builds patch rings from roles devices join automatically. Level added
  saved and shared views in 2026.
- **MeshRMM:** tags are set by hand (`docs/devices.md:155`); filters can't
  be saved or targeted.
- **Do:** tags defined by a rule over inventory (OS, installed app and
  version, custom field, security posture, last seen) that the server
  re-evaluates, usable everywhere tags are. Saved and shared device-list
  views with chosen columns. Later, compliance checks with a fleet pass
  percentage and a remediation.

### B7. Remote resolution follows the viewer window

- **Others:** Parsec "Use Client Resolution"
  ([docs](https://support.parsec.app/hc/en-us/articles/32381199341716-Parsec-App-for-Windows)),
  Apollo with SudoVDA ([repo](https://github.com/ClassicOldSong/Apollo)),
  Guacamole 1.6 for VNC, RDP dynamic resolution, Apple's High Performance
  mode.
- **MeshRMM:** `SetHeadlessResolution` sizes the virtual monitor only when no
  monitor is connected (`docs/remote-sessions.md:228-232`).
- **Do:** a "Match window" mode that resizes the virtual monitor, background
  desktop and Linux sessions as the viewer window changes, debounced, at the
  viewer's DPI. NVENC can reconfigure resolution in the same session if a
  maximum size was set at creation (NVENC guide §8.4). Optionally do it for
  the console and restore the resolution at the end.

### B8. Sharper text: automatic chroma and a lossless final pass

- **Others:** Citrix Thinwire sends text losslessly and motion as 4:2:0
  ([docs](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/graphics/thinwire/thinwire-selective-encoder.html))
  and builds to lossless when the screen settles
  ([CTX235359](https://support.citrix.com/external/article/CTX235359/thinwire-support-for-h264-buildtolossles.html)).
  KasmVNC switches to a video mode when much of the screen keeps changing
  ([wiki](https://github.com/kasmtech/KasmVNC/wiki/Video-Rendering-Options)).
  HP Anyware and Amazon DCV also build to lossless.
- **MeshRMM:** chroma is a manual viewer choice. `StaticRefinement`
  (`agent/windows/remote-screen/src/refinement.rs`) re-encodes for up to 3 s
  within the bitrate budget, so a 4:2:0 stream never becomes exact.
- **Do:** first, switch between 4:4:4 and 4:2:0 with hysteresis on the share
  of the screen that changes (Desktop Duplication dirty rectangles, or a
  frame diff on Linux and macOS). Then, after refinement ends, send lossless
  tiles (zstd or QOI) for regions changed since the last lossless pass, on a
  reliable channel, composited over the video by the viewer until the next
  change. That gives exact text in the macOS, Linux and browser viewers,
  which can't decode 4:4:4, and makes RDP-style AVC444 (two 4:2:0 streams)
  unnecessary.

### B9. Loss recovery without full keyframes

- **Others:** Sunshine sends FEC packets per video frame
  ([config](https://docs.lizardbyte.dev/projects/sunshine/latest/md_docs_2configuration.html))
  and invalidates NVENC reference frames
  ([source docs](https://docs.lizardbyte.dev/projects/sunshine/master/classnvenc_1_1nvenc__encoder.html)).
  NVENC supports intra refresh, reference invalidation and long-term
  references
  ([guide §8.8, §8.13](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html)).
- **MeshRMM:** video is an unordered data channel with one retransmission,
  then a keyframe (`remote/src/transport/video_loss_simulation.rs`). The
  Linux NVENC bindings declare `intra_refresh_period` and `ltr_num_frames`
  (`agent/src/remote/linux/encoder/nvenc/sys.rs`) but nothing uses them.
- **Do:** Reed-Solomon or XOR parity fragments sized to the measured loss
  rate, tuned with the existing loss simulation, possibly with zero
  retransmissions once in place. On NVENC, report the last good frame and
  invalidate later references instead of forcing a keyframe. Try Media
  Foundation's long-term reference properties on Windows (vendor support
  unverified). Also consider a delay-based congestion signal: the viewer
  reports the one-way delay trend from `send_timestamp_us`, since
  `bitrate.rs` sees only the sender's own buffer.

### B10. Touch and phones in the browser viewer

- **Others:** Guacamole has touchscreen and touchpad modes, pinch zoom and an
  on-screen keyboard
  ([docs](https://guacamole.apache.org/doc/gug/using-guacamole.html)).
  TeamViewer, AnyDesk, Splashtop and RustDesk have mobile apps.
- **MeshRMM:** pointer events only, no touch gestures
  (`dashboard/features/remote/viewer-input.ts`).
- **Do:** trackpad and direct-touch modes, pinch zoom, a key bar with Esc,
  Ctrl, Tab, Win and Ctrl+Alt+Del, a phone-sized layout, installable as a
  PWA. With Web Push as an alert channel this also gives on-call technicians
  a mobile app.

### B11. Viewer keyboard, monitors and cursors

- **Typing by character.** RustDesk's translate mode is how its users fix
  non-US layouts ([issue](https://github.com/rustdesk/rustdesk/issues/7530));
  Guacamole has a text input mode for input methods. MeshRMM sends scan
  codes only (`agent/src/remote/input.rs`). Add a mode that sends characters,
  reusing Type clipboard's `VK_PACKET` and libxkbcommon code, and send text
  committed by an input method as text.
- **Each monitor in its own window.** TeamViewer and RustDesk open one window
  per remote monitor across the technician's screens
  ([TeamViewer](https://www.teamviewer.com/en-us/global/support/knowledge-base/teamviewer-classic/remote-control/in-session-features/use-multi-monitor-support/));
  "dual screen" is one of RustDesk's most-upvoted issues. MeshRMM shows one
  monitor or all of them combined (`docs/remote-sessions.md:198-207`). The
  macOS and Wayland Agents already capture monitors separately.
- **Full cursor images.** `CursorShape` is a fixed list and custom cursors
  become `Default` (`agent/protocol/src/input.rs:27`). Send the RGBA image
  and hotspot with a hash-keyed cache, keeping the list as a fallback. Fixes
  CAD, design-app and game cursors.

## Longer term

- **Vulnerability matching.** Fleet matches inventory against NVD, OSV, MSRC
  and OVAL ([guide](https://fleetdm.com/guides/vulnerability-processing));
  Action1 ranks CVEs by CVSS, CISA KEV and EPSS and tracks remediation
  deadlines ([docs](https://www.action1.com/vulnerability-management/)).
  Match apps and packages on the server with OSV for Linux, MSRC for Windows
  and NVD/CPE for apps; flag known-exploited CVEs; link each to the Update
  action; add an alert rule and a report. Because nothing may call a hosted
  service, the feed sync must be opt-in and importable offline.
- **Network discovery and SNMP.** Tactical RMM's second most-upvoted issue
  (#112); Datto has a Network Node probe
  ([docs](https://rmm.datto.com/help/en/Content/4WEBPORTAL/Audit/NetworkDiscovery.htm)).
  One Agent per site sweeps the subnet (ARP, ping, mDNS, NetBIOS, SNMP
  `sysDescr`), lists unmanaged devices with one-click deployment, and SNMP
  v2c/v3 checks become a monitor type. Tunnels (B5) can then reach them.
- **Multi-step automations.** Level has triggers (webhook, field changed,
  group entered, enrollment) and steps with branches
  ([docs](https://docs.level.io/en/articles/9927209-automation-triggers)).
  MeshRMM policies are one action on one schedule (`docs/automation.md`).
  Make policies ordered steps with branches on exit code, output or a
  field, and event triggers: alert raised, field changed, tag added, signed
  incoming webhook, user signed in.
- **Onboarding baselines.** ImmyBot applies onboarding-only and enforced
  items in dependency order with a live checklist and a "ready" notice
  ([how it works](https://www.immy.bot/how-it-works/)). Build on Q1, B6 and
  multi-step automations, with a primary-user field on devices.
- **AI.** NinjaOne ships an MCP server scoped by roles
  ([press](https://www.ninjaone.com/press/katana-ai-and-mcp/)). Useful:
  drafting scripts for review, summarising job failures and sessions, an MCP
  server for the technician's own assistant. Mostly marketing so far:
  "autonomous tier-1". Start with a read-only MCP server on scoped API
  tokens, then write tools that need approval in the website, and an
  optional OpenAI-compatible endpoint setting that also works with a local
  model.
- **Endpoint isolation.** N-able isolates endpoints while keeping remote
  access
  ([docs](https://documentation.n-able.com/N-central/userguide/Content/EDR/EDR_Overview.htm)).
  Allow only traffic to the MeshRMM server and relay with Windows Filtering
  Platform, pf or nftables, kept if the server becomes unreachable, with its
  own permission and audit.
- **Branding.** AnyDesk custom clients, Zoho Assist and LogMeIn Resolve
  rebranding. A display name, logo and accent colour per instance and per
  company, used in the banner, approval prompt, tray, chat, installers, Quick
  Support downloads and the sign-in page.
- **Configuration as code and a script library.** Fleet's `fleetctl gitops`;
  Tactical RMM's community scripts; Datto's ComStore; Wazuh's CIS-based
  checks. Export and import scripts, policies, alert rules, monitors and
  custom fields as YAML with a CLI `apply`; ship a curated, signed script
  and monitor set; CIS-style check packs with a compliance score.
- **PSA and documentation connectors.** One ticket per alert, deduplicated,
  updated on repeats and closed on resolve, starting with HaloPSA, Zammad and
  Jira Service Management; asset sync to ITFlow and Snipe-IT by serial
  number.
- **Allowed hours and session limits.** TeamViewer Tensor conditional access
  restricts connections to time windows; Intune warns before connecting to a
  noncompliant device. Allowed hours per role or company, a maximum session
  length, and a warning in the connect dialog when the device's security
  posture is failing.
- **AV1** for 4:2:0 streams: hardware encoding on NVIDIA Ada and newer,
  Intel Arc and AMD RDNA3, decodable by the browser viewer. Hardware AV1
  4:4:4 encoding is effectively absent.
- **Viewer decoding.** Hardware decoding (VA-API or Vulkan) and H.265 in the
  Linux viewer, and 4:4:4 in the macOS viewer
  (`docs/remote-sessions.md:549-552`), are worth more than AV1.
- **Microphone to the device** with push-to-talk and an indicator for the
  user (RustDesk voice call, Selkies). Today audio is the system mix only
  (`crates/audio/src/capture.rs`).
- **Relative mouse** (pointer lock) for 3D, CAD and games (RustDesk 1.4.5,
  Moonlight, Parsec).
- **Remote printing** to the technician's printer: a virtual printer on the
  device that makes a PDF and sends it over the file channel (TeamViewer).
- **Lower priority for an RMM:** HDR and 10-bit, pen pressure and tilt, more
  than 60 FPS, gamepads, USB and webcam redirection, a QUIC transport (Amazon
  DCV uses QUIC by default; revisit only if B9 isn't enough), server high
  availability, Intel AMT (Intel stopped contributing to Mesh in 2023).

## Not verified

- Reddit threads (r/msp, r/sysadmin, r/selfhosted) couldn't be read;
  technician opinions come from G2, Capterra and TrustRadius quotes.
- Parsec's use of FEC, AnyDesk DeskRT internals, and Media Foundation
  long-term reference support per GPU vendor.
- Apple AV1 encoding on M4 or M5, and which GPUs encode AV1 4:4:4.
- KasmVNC's video-mode thresholds, which its docs give differently by
  version.
- BeyondTrust cloud recording retention, Getscreen.me recording and
  branding, and the depth of NetLock's PSA integrations.
- Tactical RMM's per-update approval details (its patching docs page
  returned 404).
