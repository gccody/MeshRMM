# Platform parity

What the Agent does on each operating system, what is missing where, and
why. The Windows Agent is the reference: every feature started there, and the
[macOS Agent](macos-agent.md) and [Linux Agent](linux-agent.md) pages
describe how they do the same things. Update this page when a feature is
added to, or removed from, any platform.

**Yes** means the feature works as it does on Windows. **Partly** means it
works with a limit given in the cell or below the table. **No** means it is
missing. Each table is followed by the reason for every gap. "Not
implemented" means there is no technical barrier: nobody has written the code
yet.

## Platforms and installation

| | Windows | macOS | Linux |
|---|---|---|---|
| Minimum version | Windows 10 1903 | macOS 12.3 | systemd, glibc 2.28 |
| Architectures | x64, arm64 | Universal (Apple silicon and Intel) | x64, arm64 |
| Install | Setup executable with the authorization appended, or written into its signature's enrollment slot when the server signs it | One-time Terminal command (`install-agent-macos.sh`) | One-time shell command (`install-agent-linux.sh`) |
| Runs as | LocalSystem service, plus helpers per session | launchd daemon (root), plus a launchd agent per graphical session | systemd service (root), plus a helper per graphical session |
| Re-running the installer repairs and keeps the identity | Yes | Yes | Yes |
| Local uninstall | Yes | Yes | Yes |
| Uninstall when the device is deleted on the website | Yes | Yes | Yes |
| Credential rotation | Yes | Yes | Yes |
| Self-update with rollback | Yes | Yes | Yes |
| Console mode for development (`--console`) | Yes | Yes | Yes |
| Privacy permissions the user must grant | None | Screen & System Audio Recording, Accessibility (Device Control and Data Access on macOS 27) | None |

- **Windows on ARM64** gets its own Agent, built natively on an ARM64
  runner (`agent-windows-arm64`), and the website offers its installer. It
  works as the x64 Agent does except for the virtual monitor: Windows loads
  only drivers built for its own architecture and the bundled SudoVDA is x64,
  so a headless ARM64 computer can't be viewed. The viewer has no ARM64
  build and runs under Windows' x64 emulation.
- **macOS 12.3** is the first version with ScreenCaptureKit, which the Agent
  captures video and thumbnails with. System audio, though, uses
  `SCStreamConfiguration.capturesAudio`, a macOS 13 API. On macOS 12 the Agent
  finds the method missing and sessions go without audio
  (`crates/audio/src/capture_macos.rs`).
- **macOS privacy permissions.** macOS lets only the user grant them. An
  ad-hoc signed Agent loses them on every update, because macOS ties them to
  the code signature; a Developer ID signed Agent keeps them. See
  [macOS Agent](macos-agent.md#privacy-permissions).
- **macOS 27's login window** turns the session helper away, and its Local
  Network privacy kept a Mac from reaching a server on its own network
  between a sign-out and the next sign-in; see
  [macOS Agent](macos-agent.md#what-doesnt-work-yet).
- **Linux needs systemd** for the service, for logind (which finds the
  graphical sessions) and for `systemd-run`, which runs updates and the
  uninstall outside the service.

## Devices

| | Windows | macOS | Linux |
|---|---|---|---|
| Online state on the device wall | Yes | Yes | Yes |
| CPU and memory | Yes | Yes | Yes |
| Network throughput, physical adapters only | Yes | Yes | Yes |
| Uptime | Yes | Yes | Yes |
| Volumes | Fixed drives with a letter | Local writable volumes and `/` | Local block devices, once each |
| Screen thumbnail | Yes | Yes | Partly: none without a graphical session, none of GNOME's Wayland lock screen, nor of its login screen on a GPU that tiles the screen's buffer |
| Thumbnail of the sign-in and lock screens | Yes, UAC prompts too | Lock screen yes, while its display is on; not the login window on macOS 27 | X11, KDE and wlroots yes; GNOME Wayland's login screen where its buffer is linear, as in virtual machines; not GNOME Wayland's lock screen |
| [Alerts](alerts.md) | Yes | Yes | Yes |
| [Service monitors and restarts](monitors.md) | Service Control Manager, by name or display name | launchd system domain only | systemd units |
| Process monitors and ending processes | Yes | Yes | Yes |
| Event log monitors | Event Log, with event IDs | Unified log, no event IDs | systemd journal, no event IDs |
| Ping, TCP port, website and certificate monitors | Yes | Yes; IPv6 ping without a time limit of its own | Yes |
| Script check monitors and self-healing scripts | PowerShell and Command Prompt | Shell (zsh) | Shell (bash) |
| [Jobs and automation policies](automation.md) | PowerShell and Command Prompt scripts, files, updates | Shell (zsh) scripts, files, updates | Shell (bash) scripts, files, updates |
| [Relay Wake-on-LAN packets](wake-on-lan.md) | UDP | UDP | UDP and Ethernet frames (0x0842) |
| [Be woken](wake-on-lan.md#what-the-device-needs) | Where firmware and adapter allow; not from Fast Startup's shutdown | Where **Wake for network access** is on | Where firmware and adapter allow (`ethtool … wol g`) |

- **Linux thumbnails** come from the console's graphical session, so a
  server without one has no thumbnail. GNOME Shell refuses screen capture at
  its Wayland login screen and while the screen is locked
  (`agent/src/remote/linux/capture/mutter.rs`). Live sessions get around the
  lock by unlocking it through logind (see below), but thumbnails don't. The
  login screen is read from the display controller instead (see below); a
  thumbnail reads it on the CPU, so only a linearly laid out buffer, as
  virtual GPUs and simple display controllers use, gives one.
  KDE's and the wlroots compositors' login and lock screens are captured as
  their desktops are (see [Remote session video](#remote-session-video)).
- Alerts are judged on the server from the online state, resource usage and
  toolbox runs every Agent reports, so they need nothing from the platform.
  [Monitors](monitors.md) are the exception: the Agent checks them with each
  platform's own service manager, process list and log, without parsing
  localized text on Windows (the Service Control Manager, Event Log and ICMP
  APIs) and with `LC_ALL=C` elsewhere. macOS watches and restarts launchd's
  system domain only, since per-user agents run in each user's own domain;
  its unified log and the journal have no event IDs; and macOS's `ping6`
  has no overall time limit, so the check's own limit stands in.
- Jobs and policies are the server's: each device gets the same toolbox
  command as a run by hand. A device whose platform has no interpreter for
  the script is skipped and counted as skipped, not failed.
  Disk space alerts cover the volumes in the table's Volumes row.
- Any online Agent can [wake](wake-on-lan.md) devices on its networks. The
  UDP magic packet is the same everywhere; on macOS the socket is also bound
  to the interface (`IP_BOUND_IF`), since macOS sends 255.255.255.255 out of
  its primary interface otherwise. Only Linux also sends the raw Ethernet
  frame some adapters wake on, because a raw packet socket is a few lines
  there and needs an NDIS protocol driver on Windows or a BPF device on macOS. Whether a computer
  wakes depends on its firmware and adapter, not on its Agent.
- Each platform counts memory the way its own task manager does: Windows
  leaves out the standby cache, macOS counts app, wired and compressed
  memory, Linux counts the total less `MemAvailable`.

## Hardware and software

| | Windows | macOS | Linux |
|---|---|---|---|
| [Operating system, hardware, disks, adapters](hardware-and-software.md) | Yes | Yes | Yes |
| Serial number | Yes, unless the firmware has only a placeholder | Yes | Yes |
| Domain or workgroup | Yes | Active Directory domain, or the SMB workgroup | Active Directory or FreeIPA domain through SSSD or winbind, or Samba's workgroup |
| DNS servers | Per adapter | System-wide | System-wide |
| Adapter link speed | Yes | Yes | Yes, except most Wi-Fi |
| Time zone | Windows' own name | IANA name | IANA name |
| Signed-in users | Console and Remote Desktop sessions | Console and terminal logins | logind sessions |
| Applications | Uninstall keys, machine-wide and per signed-in user; Microsoft Store apps for every user | `.app` bundles | dpkg, rpm, pacman, Flatpak (system-wide and per user), Snap |
| Application publisher | Yes | From the code signature; none for Mac App Store apps | Package maintainer or vendor |
| Application install date | Yes; for Store apps, their folder's creation date | The bundle's creation date | dpkg and pacman yes; rpm yes; Flatpak and Snap no |

- **Windows** lists what Settings' installed apps shows: the programs in the
  registry's Uninstall keys and the Microsoft Store (MSIX) apps installed for
  any user. Per-user programs in the Uninstall keys show only for users whose
  registry hive is loaded, usually those signed in; Store apps show for every
  user, signed in or not. A Store app's install date is when that version
  first arrived on the computer, which for apps that came with Windows can be
  when the Windows image was built.
- **Windows** reports a domain by its short (NetBIOS) name, as
  `NetGetJoinInformation` gives it; macOS and Linux report the DNS name.
- **macOS** reports the Active Directory domain the Mac is bound to, from
  opendirectoryd's state or the binding's configuration; binding to another
  directory, such as Open Directory or LDAP, is not a domain. An unbound
  Mac reports the NetBIOS workgroup its SMB settings name. A link speed is
  the controller's in IOKit; where an interface has no such controller, as
  Wi-Fi on Apple silicon may not, it is the rate the driver gave the
  kernel, which macOS keeps in 32 bits, so a faster one is left out. Mac
  App Store certificates don't name the developer, so those apps have no
  publisher. An install date is when the bundle was created on this Mac,
  which an archive can set earlier.
- **Linux** reports the Active Directory or FreeIPA domain SSSD serves
  (which `realm join` and `ipa-client-install` set up), or the domain of a
  Samba winbind member (`security = ads` or `domain`); a computer that
  joined neither reports the workgroup Samba's configuration names, if any.
  Most Wi-Fi drivers report no link speed to sysfs. Flatpak apps installed
  per user are read from each home in `/etc/passwd` and `/home`; homes
  elsewhere, such as `/home/DOMAIN/user`, aren't searched. The install date
  is the root file system's creation, which for a cloud image is when the
  image was built. Virtual disks report themselves as rotational, so
  Hyper-V's show as hard disks.

## Security posture

| | Windows | macOS | Linux |
|---|---|---|---|
| [Antivirus](security-posture.md) | Windows Security Center, with Defender's definitions | XProtect and XProtect Remediator, and known endpoint products by process | ClamAV, and known endpoint products by process |
| Real-time protection | Defender; others no | XProtect (always on); Microsoft Defender for Endpoint; others no | ClamAV (`clamonacc`) |
| Firewall | Windows Firewall's three profiles, or another firewall Security Center lists | Application Firewall | firewalld, ufw, nftables or iptables |
| Disk encryption | BitLocker, each fixed drive | FileVault, the startup volume | dm-crypt (LUKS), each mounted local device |
| Recovery key escrow | BitLocker recovery passwords | No | A recovery key MeshRMM adds to each LUKS2 container, when the volume key or a TPM2 can authorize it |
| Local administrators | Administrators group | `admin` group | root, `sudo`, `wheel`, `admin` |
| Secure Boot | Yes | Yes: Apple silicon and T2 startup security; off on an Intel Mac without a T2 | Yes, on UEFI |

- **macOS** escrows no FileVault recovery key, and can't: a personal
  recovery key can't be read back once made, and making a new personal or
  institutional one needs a FileVault user's password or the current
  recovery key, which root doesn't have (see
  [Security posture](security-posture.md#macos)). The website says so on
  the volume. Secure Boot is the startup security policy: Full, Medium
  (T2) and Reduced (Apple silicon) count as on, as each boots only macOS
  Apple signed; Permissive and No Security count as off. Real-time
  protection is known for XProtect, which checks every app as it opens and
  can't be turned off, and for Microsoft Defender, whose tool (`mdatp`)
  says. The Agent doesn't ask other endpoint products' tools, which differ
  by product and some of which need a passphrase of their own, so theirs
  is unknown.
- **Linux** can't read a LUKS passphrase either, so the Agent adds a key
  slot of its own. Adding one without a passphrase takes the volume key
  (readable when the container was opened without the kernel keyring, as
  cryptsetup before 2.0 did) or a TPM2 key slot without a PIN and
  systemd 256. A LUKS2 container opened by a current cryptsetup or systemd
  with neither gets no key, and the website says why. LUKS1 gets none, as
  it has no tokens to mark MeshRMM's slot with. Directory accounts with
  administrator rights through sudoers rules aren't listed.

## Patch management

| | Windows | macOS | Linux |
|---|---|---|---|
| [Scan for pending updates](patch-management.md#scanning) | Yes (Windows Update Agent) | Yes (`softwareupdate`) | APT, DNF, YUM, pacman, zypper |
| Category | Windows Update's classification | Partly: by title | Partly: security or other; Arch: other only |
| Severity | Yes (MSRC) | No | Partly: DNF/YUM advisories and zypper patches |
| Download size | No | Yes | Partly: APT, DNF and pacman; not YUM or zypper |
| Restart pending | Yes | Partly: after updates the Agent installed | Yes |
| Install chosen updates | Yes | Partly: not macOS itself on Apple silicon | Yes; pacman installs everything only |
| Progress per update | Yes | Yes | Per install |
| Restart after installing, with a delay | Yes, with Windows' countdown notification | Yes, with a notice on the desktop as it nears | Yes, with a desktop notification as it nears |

- **Windows** reports no download size: Windows Update's `MaxDownloadSize`
  is the largest of every package variant, tens of gigabytes for a
  cumulative update, so it would mislead.
- **macOS** has no flag a program can read for a pending restart: Apple
  reports a prepared update only to an MDM server. The Agent records the
  updates it installed that need one, until the Mac starts again; one a
  person installed in System Settings and hasn't restarted for isn't seen
  (see [Patch management](patch-management.md#per-platform)). Apple silicon
  Macs install macOS itself through `softwareupdate` only with a volume
  owner's password, which a root Agent doesn't have; other updates install.
  Categories come from update titles, since Apple doesn't classify updates.
- **Linux:** distributions say only whether a package update fixes
  security issues; Arch Linux publishes no advisories at all, and supports
  only upgrading everything at once. Only Red Hat's family's advisories and
  SUSE's patches rate severity; Debian, Ubuntu and Arch publish no rating
  with their packages. zypper reports only a whole transaction's download
  size, not each package's, and YUM's `repoquery` (yum-utils) has no query
  for the upgrades' sizes, so their updates show none. The package managers
  install in one transaction, so progress is per install, not per
  package.
- **macOS and Linux** have no countdown of their own: `shutdown` warns
  terminals (`wall`), and each signed-in user's session helper shows a
  notice when the restart is set (or when they sign in before it) and again
  as it nears, rather than one that counts down live. Linux needs the
  desktop's notification service for it. If the Agent itself restarts during
  the countdown, Linux desktops get no more reminders, and on either platform
  people who sign in after that see none.

## Application deployment

| | Windows | macOS | Linux |
|---|---|---|---|
| [Package managers](application-deployment.md#package-managers) | winget, Chocolatey | Homebrew formulae and casks | Flatpak (system installation), Snap |
| Runs as | SYSTEM | The Homebrew installation's owner | root |
| List installed and outdated | Yes | Yes | Yes; Flatpak updates without a version show as "a newer build" |
| Install a pinned version | Yes | No: holds it back from updates | Snap: the version a channel offers now; Flatpak: a commit. Otherwise holds it back from updates |
| Custom installers | `.msi`, `.exe`, `.ps1`, `.cmd`, `.bat` | `.pkg`, `.sh` | `.deb`, `.rpm`, `.sh`, `.run`, `.bin` |
| Detection rules | Application, file, registry | Application, file | Application, file |
| Uninstall any listed program | Yes: programs installed for every user, with a quiet uninstaller or as a Windows Installer package; Microsoft Store apps for every user who has them, never what Windows marks as non-removable; not programs installed for one user | Yes: with Homebrew for a cask's app, with its installer package's files for a package's, else the bundle alone; never Apple's | Yes, with APT (or dpkg), DNF (or YUM, or rpm), pacman, Flatpak (system-wide, or as the user for their own) or snapd; never what the system needs |

- **Windows:** winget is registered for signed-in users only, so the SYSTEM
  service runs the App Installer package's `winget.exe` directly. Per-user
  programs can't be uninstalled, since they live in a user's registry hive
  and often need that user signed in. A Microsoft Store app is removed for
  every user and deprovisioned; users' data folders may stay, as a Flatpak
  user's do. What `Get-AppxPackage` reports as `NonRemovable` (signed as
  part of Windows, or on Windows' uninstall blocklist) and App Installer are
  refused.
- **macOS:** Homebrew refuses to run as root, so the Agent runs it as the
  owner of its installation with `sudo -n`; a Homebrew owned by root is
  refused, and a cask whose installer asks for a password fails. Homebrew
  installs only its current version, so a pinned version holds the
  application back from updates but can't be installed. Versioned formulae
  (`node@20`) are packages of their own: the library names them as such,
  since `node` pinned to `20.11.1` doesn't name one.
- **macOS uninstalls** cover the bundles the software list has, in
  `/Applications` and users' `~/Applications`. Applications under `/System`,
  protected by System Integrity Protection, on the read-only system volume,
  signed by Apple as part of macOS, or installed by Apple's packages are
  refused, and so is MeshRMM's Agent. A bundle with no cask and no receipt
  is removed alone: macOS records nothing else it installed. On macOS 27 the
  Agent needed neither App Management nor Full Disk Access to remove a cask
  through Homebrew, an unsigned bundle in `~/Applications`, or another
  developer's signed application copied into `/Applications`.
- **Linux:** Flatpak and Snap install their current version, unless the
  library pins one they can install: snapd installs what a channel offers
  (an older revision needs the publisher's access to the store), so a snap
  is installed from the most stable channel that offers the pinned version
  and held from snapd's automatic refreshes, and Flatpak installs commits,
  not versions, so only a pinned commit (64 hexadecimal digits) is
  installed. Snap is used only where `snapd` runs.
- **Linux uninstalls** cover the inventory's dpkg, rpm and pacman packages,
  the system installation's Flatpaks and application snaps. Refused: dpkg's
  essential, protected and required-priority packages, DNF's protected
  packages, pacman's `HoldPkg`, the running kernel's packages, a package
  that owns MeshRMM's Agent, snaps that aren't applications, and any
  package another installed package needs (APT's dry run would remove
  something else, or rpm's or pacman's fails). A Flatpak in a user's own
  installation is uninstalled as that user, outside the systemd scope root's
  package work runs in, so it stops with the Agent's service; the user's
  data in `~/.var/app` stays, as for the system installation's.

## Toolbox

| | Windows | macOS | Linux |
|---|---|---|---|
| Interpreters | PowerShell, Command Prompt | Shell (zsh) | Shell (bash, or `sh` without bash) |
| Run as the signed-in user | Yes, with their unelevated token, on their desktop | Yes, in their login session | Yes, with their groups and session bus |
| Run as the system account | SYSTEM | root | root |
| Nobody signed in | Runs as SYSTEM | Runs as root | Runs as root |
| Timeout stops everything the script started | Yes | Yes (process group) | Yes (process group) |
| [Custom fields](custom-fields.md) as `MESHRMM_FIELD_*` variables | In the environment block | Exported by lines at the top of the script file | Exported by lines at the top of the script file |
| `meshrmm-agent field set` from a script | Yes | Yes | Yes |
| File delivery, user's folder | `Documents\MeshRMM Transferred Files` | `~/Documents/MeshRMM Transferred Files` | `~/Documents/MeshRMM Transferred Files` |
| File delivery, shared folder | `C:\Users\Public\Documents\…` | `/Users/Shared/…` | `/srv/…` |

- The Agent reports its operating system when it enrolls, and the server
  refuses a script for another platform's interpreter. The website and the
  viewer offer each device only the scripts it can run.
- Custom fields reach Mac and Linux scripts through the script file
  because `sudo`, which starts a Mac script as the signed-in user, drops
  the environment; a shell script's error messages count those lines.
  Script check monitors get no fields on any platform.

## Remote terminal

| | Windows | macOS | Linux |
|---|---|---|---|
| [Terminal](terminal.md) | ConPTY | Pseudo-terminal | Pseudo-terminal |
| Shells | Windows PowerShell, Command Prompt, PowerShell 7 where installed | Login shell, bash, zsh, sh | Login shell, bash, zsh, sh, where installed |
| As the system account | SYSTEM, in Session 0 | root | root |
| As the signed-in user | Yes, with their unelevated token, in their session | Yes, through `login` | Yes, with their groups and session bus |
| Nobody signed in | Only as SYSTEM | Only as root | Only as root |
| Closing ends everything the shell started | Yes (job object) | Yes, except programs that leave the session | Yes, except programs that leave the session |
| Notification for the computer's user | Yes | Yes | Yes, as a notification; none without a notification service |

- **Windows** shells run on a pseudoconsole, which turns the console API
  into VT sequences. A job object holds the shell and what it starts, so it
  needs no session bookkeeping.
- **macOS and Linux** end a terminal by hanging up the shell's session, so a
  program that starts a session of its own (`setsid`, daemons) survives, as
  after an SSH session. On a Mac the user's shell goes through `login`, which
  puts it in the user's launchd context: `open`, the pasteboard and the
  keychain work as over SSH.

## File browser

| | Windows | macOS | Linux |
|---|---|---|---|
| [File browser](files.md) | Yes | Yes | Yes |
| Starts at | Drive letters, with labels and free space | `/` and the volumes in `/Volumes` | `/` and the volumes under `/media`, `/mnt` and `/run/media` |
| Signed-in user's folders | Known folders, wherever redirected (OneDrive, shares) | `~/Desktop`, `~/Documents`, `~/Downloads` | The XDG user folders, in the desktop's language |
| As the system account | SYSTEM | root | root |
| As the signed-in user | Impersonating their (unelevated) token | `pthread_setugid_np`, groups from the directory service | Per-thread user, groups and no capabilities |
| Hidden entries | Hidden flag; system flag shown separately | Dot names and the hidden flag | Dot names |
| Delete to the user's bin | Recycle Bin of the item's drive; Explorer restores it | `~/.Trash`, or the volume's `.Trashes/<uid>`; no **Put Back** | The freedesktop.org Trash (`~/.local/share/Trash`, or `.Trash-<uid>` on other volumes); file managers restore it |
| Delete as the system account | Permanent | Permanent | Permanent |
| New files' owner as the system account | Inherited permissions | The folder's owner and group | The folder's owner and group |
| Moving links to another volume | Refused | Copied as links | Copied as links |
| Downloaded and uploaded files marked | Mark of the Web on uploads | Quarantine on uploads | — |
| Privacy protection | — | Root needs **Full Disk Access** for Desktop, Documents, Downloads and app data | — |

- **Windows** puts a deleted item in the Recycle Bin the way Explorer does:
  renamed to `$R…` in `<drive>\$Recycle.Bin\<user's SID>`, beside a `$I…`
  record of its size, deletion time and original path, which Explorer
  lists and restores from. Network drives have none, so a delete there is
  permanent or refused. SYSTEM's own Recycle Bin is no one's to look in, so
  as SYSTEM a delete is permanent.
- **macOS** keeps no record of where a trashed item came from that the
  Agent can write (Finder keeps its own, privately), so Finder shows it in
  the Trash but can't put it back by itself. Root reads what any user can
  except for privacy-protected folders, which need the Agent to have Full
  Disk Access, granted by the Mac's user in **System Settings → Privacy &
  Security** or by a configuration profile; without it those folders are
  denied, and the page says why.
- **Linux** writes a `.trashinfo` record beside each trashed item, as the
  freedesktop.org Trash specification says, so GNOME Files, Dolphin, Thunar
  and `gio trash --restore` put it back.
- Every platform keeps a hidden partial file beside an upload until it's
  checked, and the Agent's own record of them to delete abandoned ones.

## Remote tools

| | Windows | macOS | Linux |
|---|---|---|---|
| [Processes](remote-tools.md#processes) | Yes | Yes | Yes |
| Read with | Toolhelp, process handles | libproc, `KERN_PROCARGS2` | `/proc` |
| Session | Windows session | — | — |
| Memory | Working set | Resident | Resident |
| Ending | `TerminateProcess` | `SIGTERM`, then `SIGKILL` | `SIGTERM`, then `SIGKILL`, through a pidfd |
| A reused process ID never ended in its place | Yes, checked on the handle that ends it | Checked just before; a narrow race remains | Yes, on Linux 5.3 and newer |
| [Services](remote-tools.md#services) | Service Control Manager | launchd system domain | systemd |
| Startup types | Automatic, Automatic (Delayed Start), Manual, Disabled | Enabled, Disabled | Enabled, Disabled (on demand), Masked; static units fixed |
| Account | Logon account | The running job's user | `User=` |
| Description | The service's | The job file's path | `Description=` |
| As the system account | SYSTEM | root | root |
| [Registry](remote-tools.md#registry) | Yes | — | — |

- **Windows** session numbers are Windows's own: 0 for services, 1 and up
  for signed-in users. macOS and Linux have no equivalent to list.
- **macOS** has no process handle to check and signal in one step, so the
  Agent checks the start time just before each signal; in the instant
  between, a process that exits and whose ID is reused could be signalled.
  The system reuses IDs slowly, so this is unlikely, not impossible. Only
  the system domain is listed: each user's agents (`gui/<uid>`) come and go
  with their sessions, and launchd describes jobs in no more words than
  their labels and job files.
- **macOS and Linux** have no registry; their settings are files, which
  the [file browser](files.md) reaches.
- **Linux** services are systemd's alone: on a distribution without it,
  the services tool answers with what running `systemctl` failed with. A
  unit's startup is its unit file state; `static`, `indirect` and
  `generated` units start only when something else asks, so they can't be
  changed.

## Remote session video

| | Windows | macOS | Linux |
|---|---|---|---|
| Capture | DXGI Desktop Duplication; GDI for rotated monitors and All displays | ScreenCaptureKit | X11 MIT-SHM; Mutter or KWin screencast over PipeWire; wlr-screencopy |
| Hardware encoding | Yes (Media Foundation) | Yes (VideoToolbox, software where the Mac has none) | Yes (NVENC on NVIDIA, VA-API on Intel and AMD) |
| H.265 | Yes | Yes | Partly: with NVENC or VA-API |
| 4:4:4 chroma | Yes, where the GPU can | No | Partly: with NVENC, where the GPU can |
| Software fallback | H.264 4:2:0, 30 FPS | VideoToolbox's own | OpenH264 H.264 4:2:0, 30 FPS |
| Frame rate | 60 FPS | 60 FPS | Partly: 60 FPS in hardware, 30 FPS in software |
| Largest picture | What the encoder accepts | What the encoder accepts | What the hardware encoder accepts; 3840 × 2160 in software, larger displays scaled down |
| Live bitrate changes | H.264 live; H.265 restarts the encoder | H.264 live; H.265 restarts the encoder | H.264 live; H.265 restarts the encoder |
| Static screen sharpened after a keyframe | Yes | Yes | Yes |
| Quality presets (Auto, Sharp, Smooth) and bandwidth limit | Yes | Yes | Yes |
| Picture scaled down on a slow network (Auto, Smooth) | Yes: D3D11 video processor, or CPU for software H.264 | Yes: ScreenCaptureKit | Yes: GPU or CPU conversion |
| Choose a monitor | Yes | Yes | Yes |
| All displays in one view | Yes | Yes | X11, GNOME, KDE and wlroots, at mixed scales too |
| Sessions offered | Console, each active Remote Desktop session, Background | Console | Console, and each session with a display server of its own: xrdp, VNC, a user's own X server, GNOME remote login and headless, KWin, sway and Hyprland off the console, another seat's |
| Follows the user to sign-in, lock and UAC screens | Yes | Lock screen yes; not the login window on macOS 27 | X11, KDE and wlroots yes; GNOME Wayland's login screen from the display controller, its lock screen by unlocking |
| Follows a switch of user at the console | Yes | Yes | Yes |
| Virtual monitor when none is connected | Yes (SudoVDA), x64 only | Yes (`CGVirtualDisplay`), not run on a Mac | Partly: GNOME, KDE and sway; not X11 |
| Cursor shape shown in the viewer | Yes | Partly: standard AppKit cursors | Partly: theme cursors; none on wlroots |
| User's own pointer drawn into the video while they move it | Yes | Yes | X11 only |
| Display menu marks the monitor with the user's pointer (`➤`) | Yes | Yes | X11 only |

- **Linux encodes in hardware with NVENC or VA-API.** The Agent loads NVENC
  from NVIDIA's proprietary driver, version 520 or later, when a stream
  starts (`libnvidia-encode.so.1` and `libcuda.so.1`; nothing is linked at
  build time), and encodes H.264 or H.265, in 4:4:4 where the GPU can, at up
  to 60 FPS (`agent/src/remote/linux/encoder/nvenc.rs`). While it encodes,
  it holds one more NVENC session, of the smallest picture, opened before
  the others and closed after them: NVIDIA's drivers since 520 crash a
  process that closes the first of its open sessions while another is open
  (NVIDIA's bug 6610402). Without NVENC it tries VA-API (`libva.so.2` and `libva-drm.so.2`, also loaded at runtime)
  on each render node, which reaches Intel's and AMD's encoders, for H.264
  or H.265 4:2:0 at up to 60 FPS (`agent/src/remote/linux/encoder/vaapi.rs`).
  Without either, and for any profile a hardware encoder once failed on in
  that session, the Agent encodes H.264 4:2:0 with the bundled OpenH264 at
  up to 30 FPS, as the Windows software fallback does; a start that asks
  for H.265 or 4:4:4 then fails, and the session moves on to H.264 4:2:0
  (`agent/src/remote/linux/encoder.rs`). The Linux viewer decodes H.264
  4:2:0 only, so H.265 and 4:4:4 from a Linux Agent reach the Windows and
  macOS viewers.
- **VA-API needs a driver that takes the Agent's headers.** VA-API's
  sequence parameters have no field for the colour description, so the
  Agent writes the H.264 and H.265 parameter sets itself, saying the stream
  is BT.709, and hands them to the driver as packed headers. A driver that
  writes its own parameter sets instead, as older Mesa releases do, is
  passed over for software. VA-API encodes 4:2:0 only: the Agent does not
  ask it for 4:4:4.
- **The VA-API encoder has not run on an Intel or AMD GPU in development.**
  Its headers are checked against ffmpeg's parsers, and its driver
  parameters follow ffmpeg's VA-API encoders, but none of its tests has
  had a VA-API encoder to run on; they pass by skipping without one.
- **Wayland frames stay on the GPU where the encoder allows.** On GNOME
  and KDE Plasma on Wayland, and at a login screen read from the display
  controller, the Agent takes DMA-BUF frames, imports them into EGL on the
  GPU that drew them and converts them to YUV with OpenGL ES
  (`agent/src/remote/linux/encoder/gpu.rs`). With NVENC the planes are
  copied into CUDA memory NVENC reads. With VA-API they are drawn straight
  into the encoder's own surface, exported as DMA-BUFs
  (`vaExportSurfaceHandle`), so no frame passes through the CPU. With
  OpenH264, or when that fails, the YUV planes are read back into memory;
  the GPU still does the conversion, and the EGL display comes from the
  buffer's DRM render node, so this works on any GPU with an EGL driver.
  The first frame on each path is also converted on the CPU and compared;
  a path that fails or differs beyond the conversion's rounding is logged
  and dropped for the rest of the process, for the next one down. A
  DMA-BUF no path imports renegotiates the screencast to shared memory.
  X11 (MIT-SHM) and wlroots compositors (wlr-screencopy) still deliver
  frames in shared memory, converted to YUV on the CPU. On NVIDIA, the
  driver marks linear DMA-BUFs external-only, so only tiled modifiers are
  offered. VA-API's path into its surfaces has not run on an Intel or AMD
  GPU in development: its first-frame check keeps a wrong picture from
  being sent, and its test (`cargo test -p meshrmm-agent -- --ignored
  vaapi_encodes_dmabuf_frames`) needs such a GPU.
- **Linux scales displays larger than the encoder's largest picture** down
  to fit, keeping their shape. NVENC and VA-API report their own limits.
  NVENC's are 4096 × 4096 for H.264 and 8192 × 8192 for H.265 on current
  GPUs, so a 5K display streams at full size in H.265 and at 4096 × 2304 in
  H.264; a VA-API driver that reports none is held to 4096 × 4096. In
  software a 5K or 8K display streams at 3840 × 2160
  (`agent/src/remote/linux/encoder.rs`).
- **4:4:4 on macOS.** VideoToolbox has no 4:4:4 hardware encoder, so Mac
  Agents encode 4:2:0 only.
- **H.265 bitrate on macOS** restarts the encoder at every step, because the
  shared rate control never changes H.265 bitrate live, a rule written for
  Windows hardware encoders that accept the change and then fail
  (`agent/src/remote/bitrate.rs`). VideoToolbox may not need it.
- **All displays** is built on Windows' GDI capture of the whole virtual
  desktop, and on X11 capture of the root window's area around every
  monitor (`agent/src/remote/linux/display.rs`), scaled down to fit the
  encoder's largest picture when larger (3840 × 2160 in software). A Mac captures each display in its own
  ScreenCaptureKit stream, scaled to its place in one picture that fits
  3840 × 2160, and draws them together (`agent/src/remote/macos/capture.rs`).
  Wayland compositors capture one output at a time, so a Wayland session
  captures each output in its own stream (Mutter screencast, KWin
  screencast or wlr-screencopy), in memory rather than GPU memory, and
  draws them on the CPU into one picture laid out as the outputs are, at
  the finest scale any is captured at and scaled down to fit 3840 × 2160
  (`agent/src/remote/linux/capture/composite.rs`). GNOME records every
  output in one screencast session, so a session offered as one of its own
  points through Mutter's remote desktop session on the stream of the
  output under the pointer (`mutter.rs`); others take the uinput pointer
  over the whole desktop as for one display. Only GNOME is tested end to
  end; KDE and wlroots share the compositing and are unit-tested.
- **Sessions.** The background desktop is a Windows concept. A Linux
  Agent offers, beside the console (logind's active session on `seat0`),
  every session whose display server draws while it is not on the console,
  as Windows offers Remote Desktop sessions, named by user and kind, such
  as `alice (xrdp :10)`: xrdp and VNC sessions, an X server a user runs
  outside logind (`Xvfb`, a `vncserver` started from a shell), GNOME remote
  login and headless sessions (Wayland with no seat), a KWin, sway or
  Hyprland session off `seat0` (a headless sway or a `kwin_wayland
  --virtual` started over SSH, KRdp's), and the active session of another
  seat, named by compositor and socket, such as `alice (sway wayland-1)`.
  Their helpers capture them as any session, and inject the viewer's input
  into their display server, which reads no uinput device: XTEST on X11,
  Mutter's remote desktop session on GNOME, a `zwp_virtual_keyboard_v1`
  and a `zwlr_virtual_pointer_v1` on sway and Hyprland, and
  `org_kde_kwin_fake_input` on KWin, which KWin lends the Agent because its
  desktop file asks for it (`agent/src/remote/linux/sessions.rs`,
  `agent/src/remote/linux/xtest.rs`,
  `agent/src/remote/linux/wayland_input.rs`). A logind session of type
  `tty`, as greetd's greeters start one for a typed command and `startx`
  leaves one, counts as the Wayland or X11 session whose compositor or X
  server runs in it (`agent/src/remote/linux/compositors.rs`).
  Not offered: the other sessions on `seat0`, which wait on their virtual
  terminals and draw nothing until switched to; a login screen off
  `seat0`; Wayland sessions off `seat0` of other compositors, such as
  Weston, which have no way in for input; and X servers run as root. As for Remote
  Desktop sessions, audio and Ctrl+Alt+Del are the console's, and close
  actions act on the console's user.
  A Mac offers only the console. WindowServer composites only the session
  on the console: a fast-user-switched session's helper gets no frames
  from ScreenCaptureKit, which captures displays that exist and creates
  none, and events it posts go nowhere. macOS 14's High Performance Screen
  Sharing builds its virtual displays with private CoreGraphics interfaces
  only Apple's Screen Sharing uses; Apple documents no API or entitlement
  that creates a display or a login session for another app. Neither is
  reachable without private interfaces, so no other Mac session is
  offered.
- **GNOME on Wayland** refuses capture while locked and at its login screen.
  A locked session is unlocked through logind for the session and locked
  again when it ends, and the banner tells the user; a lock during the
  session is caught within a second and unlocked the same way, rather than
  shown, since GNOME captures no lock screen and the technician could not
  type the user's password anyway. The login screen (GDM)
  has no session to unlock, so the root coordinator reads it from the
  display controller through DRM/KMS, as `kmsgrab` does, and passes the
  screen's buffer to the login screen's helper while that login screen
  holds the console (`agent/src/remote/linux/kms.rs`); the coordinator's
  uinput keyboard and pointer drive it as they drive any screen. Its frames
  come at the stream's rate when the screen changes. While GDM is shown it
  is kept from going idle, a screen it blanked is turned on, and a tap of
  Shift lifts its idle curtain. Each monitor is read from its own CRTC, so
  every display and All displays work. A
  linearly laid out buffer is read on the CPU; another layout, such as
  NVIDIA's or Intel's tiled ones, is imported on the GPU through EGL and
  converted there for whichever encoder runs, NVENC, VA-API or OpenH264. The
  pointer, on a plane of its own, is drawn in only on the CPU path, and a
  monitor GNOME turns is turned back on the CPU path; a turned monitor with
  a GPU-only buffer fails with a message saying so. The same
  reading serves a Wayland login screen whose compositor has no capture
  interface the Agent can use, or KDE's when KWin still refuses. Other
  Wayland compositors without Mutter's, KWin's or wlroots' interfaces can't
  be captured at all without asking the user each time. A remote session at
  a login screen the display controller can't be read for fails as before:
  the viewer says someone has to sign in at the device first.
- **KDE and wlroots login and lock screens** are viewed and driven like
  their desktops. Plasma's lock screen is part of the session's KWin, and
  swaylock and other `ext-session-lock` lockers draw through the session's
  wlroots compositor, so the session's helper captures them. SDDM's Wayland
  login screen runs a KWin of its own as the `sddm` user, which lends its
  screencast interface only to a program its service cache lists. That
  cache lists applications only through `${XDG_MENU_PREFIX}applications.menu`;
  SDDM sets no prefix and Kubuntu ships only `plasma-applications.menu`, so
  KWin found no desktop file and refused the Agent. The login screen's
  helper writes an `applications.menu` that lists every application into
  the greeter user's `~/.config/menus` and removes the stale cache, and
  KWin lends the interface once it has rebuilt it
  (`agent/src/remote/linux/kde_menu.rs`); uninstalling removes that file.
  greetd's greeters run in a wlroots kiosk such as cage or sway and are captured with wlr-screencopy. A Wayland
  login screen's helper leaves its Xwayland alone: cage 0.2.1 aborts when
  an X client destroys a window there, as the clipboard's X fallback does,
  and greetd restarts the greeter in a loop
  (`agent/src/remote/linux/sessions.rs`). Plasma's notification service
  waits for a Plasma shell that never starts at the login screen or in
  sway, so a notification that has no answer within three seconds is
  dropped, and the helper sends that session no more
  (`agent/src/remote/linux/ui.rs`). Tried on Ubuntu 26.04 with Plasma 6.6.7
  and SDDM 0.21 on Wayland, and with greetd 0.10.3 and gtkgreet 0.8 in
  cage 0.2.1 and in sway 1.11, and swaylock 1.8.4: video, thumbnails,
  input, following the user from the login screen into their desktop, and
  filling gtkgreet and swaylock. Hyprland 0.53.3 with hyprlock 0.9.2 and
  hypridle 0.1.7 works the same way: video and thumbnails through
  wlr-screencopy, input, filling hyprlock, approval while it locks, and
  keeping the session awake. Without a GPU hyprlock draws only black, but
  it still locks and takes the password. ReGreet 0.5.0, built from source
  and run in sway, is followed and filled like gtkgreet; gtklock 4.0.0 is
  recognised, approves a connection while it locks and is filled; waylock
  1.5.0, built from source with Ubuntu's Zig 0.15 (later releases need Zig
  0.16 or 0.17, which Ubuntu 26.04 doesn't package), is recognised and
  filled. Off the console, a headless sway 1.11 and a `kwin_wayland
  --virtual` of Plasma 6.6.7, each started over SSH, were viewed, driven
  and filled: swaylock, gtklock and waylock in the sway, Plasma's lock
  screen in the KWin. KWin lends a session started that way its screencast
  only with OpenGL compositing, which this GPU-less VM got only from Mesa's
  software renderer, and its fake input only once the user's KService cache
  lists the Agent's desktop file, which `kbuildsycoca6` builds only with
  Plasma's `XDG_MENU_PREFIX`: a Plasma session sets both. Hyprland
  couldn't start off the console without a GPU, so its virtual keyboard
  and pointer were tried only through sway's. Plasma started from
  gtkgreet's typed command, and Plasma on X11 from `startx`, both logind
  `tty` sessions, were viewed and their lock screens filled. When SDDM's KWin
  refuses its screencast, the login screen is read from the display
  controller as GDM's is, each monitor placed and scaled as KWin places it
  (`agent/src/remote/linux/capture/kms.rs`). All displays and the pointer on each monitor were checked on
  Plasma, sway and Hyprland with two monitors, one at scale 1.5 or 2. sway
  with swayidle at 60 seconds didn't lock while Prevent idle lock was on,
  and locked within 75 seconds once it was off.
- **Virtual monitor.** Windows adds one through SudoVDA, an Indirect
  Display Driver the Agent bundles. A Mac's session helper adds one with
  CoreGraphics' private `CGVirtualDisplay` classes, which need nothing
  installed; that code is built and linted but has not run on a Mac. On
  Linux the compositor adds it: Mutter's `RecordVirtual` on GNOME, KWin's
  `stream_virtual_output` on KDE, and sway's `create_output`, all at the
  viewer's size. Mutter and KWin remove theirs whenever the stream stops,
  so a paused or restarted stream adds it again. Other wlroots compositors
  have no way to add an output that the Agent uses, X11 can't make a monitor
  at all, and a computer with no graphical session has nothing to add one
  to: the Agent does not start a session. The viewers offer the size setting
  for every device ([video](video.md#computers-without-a-monitor)).
- **Cursors on Linux.** X11 (through XFixes) names the current cursor.
  Mutter and KWin send only its image, beside the frames while the viewer
  draws its own pointer, and the Agent names it by matching the image's
  shape against the session's Xcursor theme
  (`agent/src/remote/linux/cursor.rs`); a cursor an application draws
  itself shows as the arrow. wlr-screencopy sends no cursor image, so
  wlroots compositors show the arrow. In X11 sessions,
  XInput 2 raw events name the device behind each key and pointer event,
  which tells the viewer's uinput devices from the user's own, and the X
  server tells where the pointer is (`agent/src/remote/linux/pointer.rs`).
  Wayland compositors tell clients neither, so on Wayland the Agent always
  reports that the technician controls input: the user's own pointer is
  drawn into the video only while the technician records, and the display
  menu never marks the user's monitor.
- **Cursors on macOS** are matched to AppKit's standard cursors by image;
  any other cursor shows as the arrow (`agent/src/remote/macos/cursor.rs`).

## Input

| | Windows | macOS | Linux |
|---|---|---|---|
| Keyboard, mouse and wheel | Yes (`SendInput`) | Yes (Quartz events) | Yes (uinput virtual devices) |
| Input at the sign-in and lock screens | Yes | Lock screen not tried; not the login window on macOS 27 | Yes |
| Windows key | Windows | Command | Super |
| Type clipboard | Yes, any character, about 40 a second | Yes, any character | X11: Yes, any character. Wayland: Partly, the characters of the session's layout |
| Send Ctrl+Alt+Del | Yes | No | No |

- **Type clipboard on Windows** sends each character through `SendInput` as
  `VK_PACKET` keys, one for each UTF-16 unit, and line breaks and tabs as
  Enter and Tab, a key at a time: 15 ms after a letter or digit and 50 ms
  after any other character (`agent/src/remote/input.rs`). Windows 11
  Notepad, with its default spell check, inserts a typed character some
  time after it reads the key, so keys sent faster come out wrong: line
  breaks first, then one character repeated, and characters lost after the
  ends of words. Windows PowerShell 5.1's PSReadLine in a classic console
  window ignores `VK_PACKET` keys, so only line breaks and tabs reach it
  there; cmd, Windows Terminal and PowerShell without PSReadLine take every
  character.
- **Type clipboard on Linux** presses keys through uinput, which sends key
  codes, not characters; the display server turns them into characters with
  the session's keyboard layout. The session's helper reads that layout (X11:
  the X server's keymap through `xkbcomp`, and the active layout from the XKB
  extension; Wayland: the keymap the compositor sends its clients) and works
  out each character's keys with libxkbcommon: Shift, AltGr and Level 5
  included, and dead-key sequences from the locale's compose table, such as
  ´ then e for é (`agent/src/remote/linux/layout.rs`,
  `agent/src/remote/linux/keyboard.rs`). On X11 a character the layout lacks
  is bound to a spare keycode while it is typed, as `xdotool` does. A Wayland
  compositor offers its clients no way to change the keymap, so there such
  characters are skipped and logged. A Wayland compositor also tells only
  the focused client which layout is active: the Agent asks KDE Plasma over
  D-Bus and works it out from GNOME's input source settings (not for IBus
  sources); with several layouts on other compositors it types with the
  first. Without libxkbcommon, or where the layout can't be read, it presses
  a US keyboard's keys, as before. Windows and macOS send Unicode characters
  directly.
- **Ctrl+Alt+Del** is Windows' secure attention sequence. macOS's login
  window needs none, and on Linux the keys would only open a desktop's log
  out dialog, so the viewer leaves the button out for both
  (`agent/src/remote/secure_attention.rs`).

## Audio, clipboard, files and chat

| | Windows | macOS | Linux |
|---|---|---|---|
| System audio | Yes | Partly: needs macOS 13 | Yes, through PulseAudio or `pipewire-pulse` |
| Clipboard: text, HTML, images | Yes | Yes | Yes |
| Clipboard: copied files | Yes | Yes | Yes |
| Device-side picker for **Receive files** | Files and folders | Files and folders | Files or folders, with zenity or kdialog |
| Dropped files land at the drop position | Yes (OLE drag and drop) | Yes (AppKit drag) | Partly: X11 (XDND); Wayland uses the transfer folder |
| Progress window on the device | Yes | Yes | Yes, with zenity or kdialog |
| Received files marked as downloaded | Mark of the Web | Quarantine attribute | No |
| Chat on the device | Notification-area icon and chat window | Menu bar item and popover | Tray icon and chat window |

- **macOS audio** uses a ScreenCaptureKit option added in macOS 13; see
  [Platforms and installation](#platforms-and-installation).
- **Linux audio** needs `libpulse-simple` and a sound server; without them
  sessions have no audio.
- **Drops** are a real drag at the drop position on each platform, and a
  target that declines the files leaves them in the transfer folder: an OLE
  drag on Windows (`crates/file-transfer/src/windows.rs`), an AppKit drag
  that the Agent starts with a press, as the viewer's input, on a small
  panel of its own at the point on macOS (`macos/dragging.rs`), and an XDND
  drag on X11 (`linux/xdnd.rs`). A Wayland compositor starts a drag only
  from a press on the dragging client's own surface; the session helper has
  none under the user's pointer, and the protocol that could put one there
  (`wlr-layer-shell`) is missing from GNOME, so drops in a Wayland session
  go to the transfer folder. A Mac drop also goes there when another
  window that takes presses is above the Agent's panel.
- **The Linux picker** uses zenity or kdialog, neither of which picks files
  and folders in one dialog, so it first asks which to send. kdialog picks
  one folder at a time.
- **The Linux progress window** is zenity's or kdialog's progress dialog
  (`crates/file-transfer/src/linux.rs`). Without either, only the viewer
  shows the transfer's progress.
- **No Linux download marking.** Linux has no quarantine mechanism for
  downloads that file managers or the shell honour.
- **Chat on Linux** is a window the session helper draws itself, on X11
  and Wayland alike: egui lays it out and draws it on the CPU into
  softbuffer's shared memory, so it needs no GPU
  (`agent/src/remote/linux/window.rs`, `chat_window.rs`). The tray icon and
  the banner's **Chat** button open it, and a message from the technician
  opens it without taking the keyboard focus. Wayland lets no program raise
  its own window, so there a message only asks the desktop for attention
  when the window is already open behind others. The window draws with
  egui's built-in fonts, which lack most emoji and non-Latin scripts; those
  show as boxes. When the window can't be shown, a message is a
  notification with no way to answer.

## Company policy and maintenance controls

| | Windows | macOS | Linux |
|---|---|---|---|
| Session banner | Yes | Yes | Partly: a persistent notification |
| Connection notification | Yes | Yes | Yes, as a notification |
| Connection approval | Yes | Yes | Yes |
| Connection approval: the administrator chooses what no answer does | Yes | Yes | Yes |
| Approval doesn't wait for an answer when locked and idle | Yes, the login screen counts as locked | Yes | Yes, the login screen and an empty console count as locked |
| Each other desktop's own user is asked before it is shown | Yes, Remote Desktop sessions and whoever takes the console | Yes, whoever takes the console: a Mac offers no other session | Yes, xrdp, VNC and the other [offered sessions](linux-agent.md#other-sessions), and whoever takes the console |
| A disconnected session counts as nobody answering at once | Yes | Not needed: only the console is offered | No: an xrdp or VNC session looks the same without a client, so the prompt waits out its time |
| Border on the viewed monitor | Yes | Yes | No |
| Annotations | Yes | Yes | No |
| Black out the screens | Yes, Windows 10 2004 or newer | Yes | No |
| Block the user's keyboard and mouse | Yes | Yes, needs Accessibility; the pointer still moves on screen | Yes |
| Prevent idle lock | Yes | Yes | Yes |
| Hide wallpaper | Yes | Yes | Partly: GNOME, KDE Plasma, Unity and Xfce |
| On close: lock | Yes | Yes | Partly: needs the desktop's screen locker |
| On close: log out | Yes | Yes, apps with unsaved work can still ask | Yes |
| On close: clear the clipboard | Yes | Yes | Yes |

- **Border, annotations and blackout** each need a window the user sees but
  the capture leaves out. Windows has `WDA_EXCLUDEFROMCAPTURE`, and macOS
  windows can be left out of a ScreenCaptureKit stream; X11 and Wayland
  display servers have no such window (`agent/src/remote/linux/local.rs`).
  The Agent refuses each of them with an error, and the viewers show
  **Highlight viewed monitor** unchecked and disabled for Linux devices.
- **Blackout on Windows** needs `WDA_EXCLUDEFROMCAPTURE`, added in Windows
  10 2004 (`agent/src/remote/blackout.rs`).
- **The Linux session banner** is a notification that stays until the
  session ends, with a **Chat** button. A banner window at the top of the
  screen needs a place and a layer above other windows that only X11 and
  wlroots' layer-shell offer; GNOME's Wayland session has neither.
- **Linux approval** is a window of the session helper's own, like its chat
  window, kept above other windows on X11; Wayland lets no program do that.
  With no helper on the console, or no X11 or Wayland display to show it
  on, nothing asks, so it waits out the timeout and then does what the
  administrator chose for no answer. Escape and closing the window deny. A
  login screen counts as locked, and seat0 with no session at all counts as
  locked and idle. Greeters report no idle time to logind, so X11 sessions
  use the X server's and GNOME's Wayland sessions Mutter's; another Wayland
  greeter that sets no idle hint keeps asking
  until the timeout (`agent/src/remote/linux/approval.rs`). swaylock and
  the other `ext-session-lock` lockers (gtklock, hyprlock, waylock), and on
  X11 i3lock and xsecurelock, tell logind nothing, so the session also
  counts as locked while one of them runs in it. That means a copy that
  root installed, run by the session's user, connected to the session's
  compositor or X server, and running for at least a second
  (`agent/src/remote/linux/screen_locker.rs`). Plasma's lock screen sets
  logind's hint on Wayland and X11 alike. light-locker hands the lock to
  LightDM's greeter, which is a login screen. wlroots compositors
  and Hyprland set no idle hint either, so a Wayland session also counts
  the input idle time its compositor reports through `ext-idle-notify-v1`
  (`agent/src/remote/linux/wayland_idle.rs`). A compositor counts that from
  the moment the prompt asks for it, so there an idle time longer than the
  timeout doesn't shorten the wait.
- **Prevent idle lock on Linux** asks GNOME's session manager or the
  freedesktop screensaver interface to inhibit idleness, and on X11 without
  either resets the X screen saver. sway offers neither, and Hyprland offers
  the screensaver interface only while hypridle runs. On those compositors
  the helper maps a surface of its own instead: one transparent pixel on
  the background layer through `wlr-layer-shell`, which takes no input,
  with an `idle-inhibit-unstable-v1` inhibitor on it. Idle daemons such as
  swayidle and hypridle then don't run their timeouts, so they don't start
  the locker. The inhibitor is made once the surface is mapped, because
  Hyprland ignores an inhibitor that was made on a surface not yet visible
  (`agent/src/remote/linux/wayland_idle.rs`). A Wayland login screen
  doesn't lock and needs nothing (`agent/src/remote/linux/keep_awake.rs`).
- **Hide wallpaper on Linux** is set through `gsettings` (GNOME, Unity) or
  `xfconf-query` (Xfce), and on KDE Plasma by switching each desktop to the
  plain color wallpaper through a Plasma shell script. The wlroots
  compositors leave the wallpaper to whichever program draws it, such as
  swaybg, so the Agent reports an error there.
- **Lock on close on Linux** asks logind, which asks the desktop's screen
  locker; a desktop without one, such as Xfce without light-locker or
  xfce4-screensaver, stays unlocked.
- **Block input on macOS** uses an event tap, which can block only with
  Accessibility. Apps get none of the user's movement, clicks or keys, but
  macOS still moves the pointer on screen. A helper that started before the
  user allowed control blocks as soon as they do.

## Local administrator passwords

| | Windows | macOS | Linux |
|---|---|---|---|
| [Managed local administrator password](local-admin-passwords.md) | Yes | Yes | Yes |
| Built-in Administrator (RID 500) | Yes | No such account | No such account |
| Create the account if missing | Yes | Yes | Yes |
| Enable a disabled account | Yes | Yes | Yes |
| Accounts refused | All, on a domain controller | Accounts with a SecureToken | `root`; accounts not in `/etc/passwd` |
| Fill the managed password into a prompt | Yes | Yes | Partly: not GNOME's polkit dialog |

- **Domain controllers** have no local accounts: the NetUser API would
  change domain accounts, and RID 500 is the domain's Administrator, so the
  Windows Agent refuses.
- **SecureToken.** The Agent runs as root and sets a password without the
  old one, which on macOS leaves FileVault and the login keychain with the
  old one. An account that can unlock FileVault would no longer unlock the
  disk at startup, so the macOS Agent refuses it; manage a dedicated
  account the policy creates instead.
- **Linux** manages local accounts only; LDAP and SSSD accounts belong to
  the directory.
- **Filling** the password into a prompt is [credential
  passthrough](credential-passthrough.md); see the next table.

## Restart and Windows-only features

| | Windows | macOS | Linux |
|---|---|---|---|
| Restart from the viewer | Yes | Yes | Yes |
| Restart into Safe Mode with Networking | Yes | No | No |
| Session survives the restart | Yes | Yes | Yes |
| Approval answer kept across the restart | Yes | Yes | Yes |
| [Background mode](background-mode.md) | Yes | No | No |
| [Credential passthrough](credential-passthrough.md) | Sign-in, lock screen and UAC prompts | Login window, lock screen and authorization dialogs | Partly: login and lock screens, and polkit dialogs other than GNOME's |
| [Credential autofill](credential-autofill.md) | Yes | Yes | Yes, filling only the prompts of the user who typed it and login screens |
| Tray icon while the Agent runs | Yes | Yes, in the menu bar | Yes, where the desktop shows StatusNotifierItems |
| [Request help and self-service](request-help.md) | Tray menu | Menu bar menu | Tray menu, and the MeshRMM support application |

- **Safe Mode.** Apple silicon Macs enter Safe Mode only from the startup
  options a person holds the power button for, and the Agent would not run
  there. Linux has no Safe Mode the Agent could start in. Both refuse the
  request, and the viewer leaves the item out (`agent/src/power.rs`).
- **Background mode** is a private desktop in Windows Session 0. A Mac or
  Linux computer has no desktop the technician could work on without the user
  seeing it, so the Agent refuses a background session
  (`agent/src/remote/session.rs`), the server refuses to start one, and the
  website offers **Connect** > **Background** only on Windows devices.
- **Credential passthrough** sets the credential on the prompt's password
  field through each platform's accessibility interface: UI Automation, the
  macOS Accessibility API, and AT-SPI. GNOME Shell shows polkit's dialog
  alike the keyring's password prompt, which any program in the session may
  open and which hands what is typed back to it, so the Linux Agent fills
  only GNOME's login and lock screens and refuses its dialogs. Qt prompts
  (SDDM, KDE's polkit agent) are on the accessibility bus only while a
  screen reader is on; at SDDM's login screen the helper turns the bus's
  screen reader flag on for the fill and off again, and KDE's polkit dialog
  is filled only while the desktop's accessibility support is on. The
  lockers of wlroots compositors and Hyprland (swaylock, gtklock, hyprlock,
  waylock) and X11's i3lock and xsecurelock aren't on the bus at all, and
  Plasma's lock screen can't be told from other programs there: the Agent
  types the password into them and presses Enter, once the coordinator has
  checked the locker's process as root, through uinput on the console and
  through the session's display server off it (XTEST, a virtual keyboard,
  KWin's fake input). Linux lock
  screens and polkit agents run as the signed-in user, as does the helper
  that fills them, so that user could read a credential filled there; on
  Windows and macOS they can't. See [credential
  passthrough](credential-passthrough.md#linux).
- **Credential autofill** keeps a credential the person at the computer
  typed: Windows asks in its own credential dialog, checks it with
  `LogonUserW` and encrypts it with DPAPI; macOS and Linux ask in a dialog
  of the session's helper, check it with PAM as root (`checkpw` and
  `login`) and keep it in a file only root reads. It fills the prompts
  passthrough fills. Since a Linux lock screen or polkit dialog runs as
  the signed-in user, a Linux computer fills the saved credential only into
  the prompts of the user who typed it, and login screens. See [credential
  autofill](credential-autofill.md#macos-and-linux).
- **Tray icon.** The Windows Agent runs a notification-area icon for each
  signed-in user. Each Linux session helper shows a StatusNotifierItem
  (`agent/src/remote/linux/tray.rs`), which KDE Plasma, Ubuntu's GNOME
  (through its AppIndicator extension) and other StatusNotifierItem trays
  show; GNOME without the extension shows none. A click, or its menu's
  **Chat** item, opens the chat window during a session. Each Mac user's
  helper keeps a menu bar item, which opens the chat during a session
  (`agent/src/remote/macos/ui.rs`); the login window shows none.
- **Request help and self-service.** Every tray has the same menu
  (`agent/src/remote/support/menu.rs`). A GNOME without the AppIndicator
  extension shows no tray, so the Linux installer adds a MeshRMM support
  application (`agent/src/remote/linux/support_window.rs`) with the same.

## Quick Support

| | Windows | macOS | Linux |
|---|---|---|---|
| Download from the public page | One program, signed when the server signs its builds | Terminal command that downloads, checks, runs and removes the app | One program, run with a command |
| Sees and controls the user's desktop, as the user | Yes | Yes, once the user allows Screen Recording and Accessibility | Yes, as the Linux Agent does |
| Administrator access: elevation prompts, lock and sign-in screens | Yes, a temporary service through UAC, with Ctrl+Alt+Del | No | No |
| Keep the computer managed | Yes | Yes | Yes, with `pkexec` |
| Removes itself after a crash | Yes | Yes | Yes |

See [Quick Support](quick-support.md#what-it-leaves-behind) for what is left
when both of its processes are killed, or the computer restarts.

## Features only some platforms have

- **Linux:** a locked GNOME session is unlocked for the session and locked
  again afterwards; copied files are offered in GNOME's clipboard format, the
  only one Thunar, Caja and Nemo paste; servers without a desktop are
  supported for monitoring, the terminal, the file browser, scripts and
  files.
