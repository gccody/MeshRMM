# Application deployment

MeshRMM installs, updates and uninstalls third-party applications with each
platform's package managers, or with installer files from the
[toolbox](toolbox.md). Agents scan for the applications those managers have
installed and outdated. The website shows them on each device and for the
whole fleet, and keeps an application **library** of what to deploy.
Installs, updates and uninstalls run on one device or as
[jobs](automation.md) on many. [Policies](automation.md#policies) keep
applications installed and up to date, and [alert rules](alerts.md) watch
for failed installs and updates left pending.

Operating system updates are [patch management](patch-management.md)'s, so
APT, DNF and pacman packages aren't listed here; they can still be
uninstalled from the device's software list
([below](#uninstalling-from-the-software-list)).

## Package managers

| Platform | Sources | Runs as |
|---|---|---|
| Windows | winget, Chocolatey | SYSTEM |
| macOS | Homebrew formulae and casks | The user who owns the Homebrew installation |
| Linux | Flatpak (the system installation), Snap | root |
| Any | A custom installer: a toolbox file | SYSTEM or root |

A device uses the managers it has. MeshRMM doesn't install a package manager
itself; a device without one lists no packages.

- **winget** comes with the App Installer package, which registers it only
  for signed-in users. The SYSTEM service runs the `winget.exe` in the newest
  `Microsoft.DesktopAppInstaller_*` folder under `WindowsApps`, from that
  folder. The folder's name must end in Microsoft's publisher ID,
  `8wekyb3d8bbwe`, so another publisher's package of that name is never
  run. Every command gets `--accept-source-agreements` and
  `--disable-interactivity`, and installs and upgrades get `--exact`,
  `--silent` and `--accept-package-agreements` too. Installs ask for machine
  scope (`--scope machine`). A package with no machine-scope installer falls
  back to its default installer. winget's `--exact` matches case, so
  updates and uninstalls use the ID as the device's scan lists it. An
  install whose ID winget doesn't find as written is tried again with the
  ID `winget show` gives it.
- **Chocolatey** is `bin\choco.exe` in `%ChocolateyInstall%`, else in
  `%ProgramData%\chocolatey`. Any user may create folders in ProgramData, so
  the SYSTEM service uses Chocolatey only when Windows' own accounts control
  it. That shim, the `choco.exe` it runs, and every folder from them up to
  the Chocolatey folder must be owned by SYSTEM, Administrators or
  TrustedInstaller, and must not let any other account change them or add
  entries. The folders above it, up to the drive's root, must not let any
  other account rename or replace their entries. None of them may be a
  junction or symbolic link. Chocolatey's installer leaves its folder this
  way. A Chocolatey that fails these checks is treated as not installed,
  and the Agent's log gives the reason at each scan. Commands get
  `-y --no-progress -r`. Chocolatey 1 is listed with `list -l`, Chocolatey 2
  with `list`.
- **Homebrew** refuses to run as root. The Agent finds `brew` at
  `/opt/homebrew/bin/brew` or `/usr/local/bin/brew` and runs it as the owner
  of that file:
  - It uses `sudo -n -u #<uid> -H`, which never asks for a password.
  - It runs from `/private/tmp`, with `HOMEBREW_NO_AUTO_UPDATE`,
    `HOMEBREW_NO_INSTALL_CLEANUP`, `HOMEBREW_NO_ENV_HINTS`,
    `HOMEBREW_NO_ANALYTICS` and `NONINTERACTIVE` set.
  - It refuses an installation that root owns.
  - Package names are given to it in lowercase, as Homebrew writes them.
  - A cask whose installer needs an administrator's password fails, as it
    would for that user without a terminal.
- **Flatpak** works on the system installation (`--system`). When several
  remotes have the application ("Multiple remotes have refs matching"), the
  install is tried with each system remote in turn, Flathub first, skipping
  those that don't have it. `flatpak remote-ls --updates` gives the newer
  version only when the remote's appstream data has one, which Flathub
  generally doesn't, so a Flathub update generally shows as "a newer build"
  with no version.
- **Snap** is used when `/run/snapd.socket` exists. An install that the
  store says needs classic confinement is tried again with `--classic`.
  Only application snaps are listed: the Agent asks snapd (`GET /v2/snaps`
  on its socket) for each snap's type and apps, and leaves out `base`,
  `os`, `snapd`, `kernel` and `gadget` snaps, and snaps of type `app`
  with no apps, such as the content snaps `gnome-46-2404` and
  `gtk-common-themes`, which only provide libraries and themes to other
  snaps. If snapd can't be asked, `snap list`'s notes column still drops
  the system types and disabled revisions, but content snaps are listed.
- Flatpak and snap run in the `C.UTF-8` locale, so their output is in
  English without losing non-ASCII names; the Agent uses `C` where
  `locale -a` doesn't list `C.UTF-8`.

## Scanning

A scan lists every package each manager has installed, with its version,
and the newer version the manager offers when it's outdated:

| Source | Commands |
|---|---|
| winget | `winget list` (the Available column gives the newer version) |
| Chocolatey | `choco list -r` and `choco outdated -r` |
| Homebrew | `brew update --quiet` (a failure is ignored), `brew list --formula --versions`, `brew list --cask --versions` and `brew outdated --json=v2` |
| Flatpak | `flatpak list --system --app` and `flatpak remote-ls --system --updates --app` |
| Snap | `snap list` and `snap refresh --list` |

Agents scan:

- with every [update scan](patch-management.md#scanning), so on the same
  schedule (**Settings → General**, 24 hours by default);
- when a user chooses **Scan now** on a device's **Applications** tab;
- before and after every install, update and uninstall.

Each manager's scan has 15 minutes for all its commands together, and the
whole scan 30 minutes; a manager still scanning then fails. A manager whose
scan fails keeps the packages from its last scan, and the device's tab shows
the error. The server keeps each device's latest list and remembers when
each package was first found outdated, which the fleet view and alert rules
use. Most scans find what the last one did: the server keeps a hash of what
the stored scan wrote (the packages of the managers whose scan worked, in
any order, and which those were) and, when a scan hashes the same, writes
only its status (when it ran and arrived, and each manager's version and
error) and leaves the packages alone. A scan the Agent hasn't reported 45 minutes after it was asked for is
lost.

winget's table is read by the positions of the header's labels, which are
in the device's language. Output that can't be read as a table fails the
scan rather than passing for an empty list. A package whose installed
version winget lists as Unknown isn't outdated, as plain `winget upgrade`
sees it: **Update all** leaves it alone, it doesn't count toward
[Application updates pending](#alerts), and updating it must be asked for by
name.

## The library

**Applications → Library** lists the applications to deploy. Each one has:

- a name, unique ignoring case, and a description;
- one to 12 **ways to install**, each one of:
  - a winget, Chocolatey, Homebrew formula, Homebrew cask, Flatpak or Snap
    package ID, for that manager's platform;
  - a **custom installer**, made of:
    - a shared toolbox file and the platform it is for;
    - its silent install arguments;
    - an optional uninstall command;
    - a **detection rule** (below).
- an optional **pinned version**:
  - winget and Chocolatey install exactly that version;
  - Snap installs it from the most stable channel (`stable`, then
    `candidate`, `beta`, `edge`) that offers exactly that version now, as
    `snap info` lists them, then holds the snap from snapd's automatic
    refreshes (`snap refresh --hold`). snapd can't install an older
    revision without the publisher's access to the store, so a version no
    channel offers fails, listing the versions they do. The hold stays until
    `snap refresh --unhold`;
  - Flatpak installs commits, not versions: a pinned version of 64
    hexadecimal digits is a commit, which the install moves the
    application to with `flatpak update --commit`. A version number
    installs the current commit;
  - Homebrew installs a formula's or cask's current version only. A
    versioned formula such as `node@20` is a package of its own, to add to
    the library by that name;
  - updates leave the application alone everywhere: it shows as **Pinned**,
    isn't chosen by **Update all**, and doesn't count toward
    [Application updates pending](#alerts) or the **Outdated** tab's
    totals;
  - updating it by name skips it ("It is pinned to 2.10 in the library").
    A request in which everything chosen is pinned is refused
    (`409 application_pinned`, "GNU Hello is pinned to 2.10 in the
    library; unpin it to update it").

A device installs an application with the first way listed for its platform
that it can use: a custom installer, or a package whose manager the device
has. The library also shows how many devices have each application installed
and how many have it outdated, of the devices in reach. A device's package belongs to a library
application when it matches one of the application's package sources.

Package IDs match as their manager reads them. winget, Chocolatey and
Homebrew ignore case, so the library's `mozilla.firefox` is a device's
`Mozilla.Firefox` for counts, pins, updates, the fleet view and alerts.

### How the fleet's outdated packages are counted

The server keeps a summary, `outdated_packages`: for each package (by
source and its ID as the manager compares it, `package_key`, lowercase where
the manager ignores case) how many devices have it outdated and the newest
version a scan offered. A scan that changes a device's packages changes the
summary in the same transaction, by the difference between the outdated
packages the device had and those it has now, and deleting a device takes
its packages out. So the **Outdated** tab reads one page of the summary and
its counts in two statements, however many devices there are: the counts
read one row per outdated package, never every device's packages. A page
of one package's devices, and a job where packages are outdated, look the
package up in `idx_device_packages_outdated_key`, which holds only outdated
rows, in device ID order. Library applications and pins are matched to the
page's packages only. A device whose deletion was asked for counts until
its packages are removed, which deleting it does at once.
Flatpak IDs match case exactly, and snap names are lowercase.

### Custom installers

| Platform | Files | Run as |
|---|---|---|
| Windows | `.msi` through `msiexec /i` (`/qn /norestart` when no arguments are given), `.exe` with the arguments, `.ps1` through Windows PowerShell, `.cmd` and `.bat` through `cmd.exe` | SYSTEM |
| macOS | `.pkg` through `installer -pkg … -target /`, `.sh` through `/bin/sh` | root |
| Linux | `.deb` through `apt-get` (or `dpkg`), `.rpm` through `dnf`, `yum`, `zypper` or `rpm`, and `.sh`, `.run` and `.bin`: a program (ELF) runs itself, a script runs through `/bin/sh` | root |

A detection rule tells whether the application is installed:

| Rule | Installed when |
|---|---|
| Installed application | The device's [software list](hardware-and-software.md) has an application of that name (`*` matches any text), at least the minimum version if one is given. |
| File or folder | The path exists. Windows paths may use `%ProgramFiles%` and other environment variables. |
| Registry key (Windows) | The key exists in `HKLM`, `HKCU`, `HKU` or `HKCR`, in either registry view, with the named value if one is given. |

An install that the rule already finds does nothing. An installer that exits
with 0 (3010 and 1641 mean done, needing a restart) while the rule still
doesn't find the application fails.

The uninstall command runs in `cmd.exe` on Windows and `/bin/sh` elsewhere.
An uninstall that the rule still finds afterwards fails. Without an uninstall
command, the library can't uninstall that way of installing. The program can
still be uninstalled from the device's software list (below).

Adding a custom installer to the library, or changing one (its file,
platform, arguments, uninstall command or detection rule), needs
`scripts.run` as well as `applications.manage` (`403 permission_denied`
otherwise), for a user and for a limited API token alike. Its commands run
as SYSTEM or root on every device a policy installs it on. Without
`scripts.run`, the editor shows custom installers but can't change them;
package manager sources, the rest of the application, and removing a custom
installer stay `applications.manage`'s.

On Windows, an installer or uninstall command that exits with 1618 (another
installation is in progress) is run again up to three times, half a minute
apart.

The Agent downloads the installer from the server for that run only. It saves
it in a folder only its own account can use, checks its size and SHA-256 on
the way, and removes it afterwards. The server serves a run's installers only
while the run is pending, and only the files the run's install names. A
toolbox file that the library uses can't be deleted or unshared
(`409 file_in_use`).

## Installing, updating and uninstalling

On a device's **Applications** tab:

- **Install from the library…** chooses library applications for the
  device's platform.
- **Update all** updates every outdated package except pinned ones, up to
  50 at a time; the rest wait for the next update.
  **Update** on a package, or **Update N selected**, updates only those.
  The run's own scan says what is outdated, so a manager whose scan fails
  then fails the update, as one item ("winget updates") or, for chosen
  packages, as each one of its packages chosen, saying what the scan
  couldn't do; the run doesn't read as though there were nothing to update.
- **Uninstall** on a package, or **Uninstall N selected**, uninstalls with
  the package's manager.
- **Uninstall a program…** chooses programs from the device's
  [software list](hardware-and-software.md), whatever installed them
  ([below](#uninstalling-from-the-software-list)).

On the **Applications** page, **Install on devices** (a library application)
starts a job on chosen devices, companies, tags or every device, which waits
for offline devices or skips them. The job's page follows every device, and
**View application result** opens that device's exact run and installer
output. Closing the result keeps the current list and outcome filter.

The **Outdated** tab lists the fleet's outdated packages a page at a time,
on the most devices first: each with its source and ID, the newest version a
scan offered, and how many devices have it outdated. The search (by name,
ID or library application) asks the server after a pause in typing. Opening
a package lists its devices, a page at a time. The tiles count the packages
that aren't pinned and the updates they make (a device and a package it has
outdated).

Searching keeps previously selected packages. The selection bar counts
the hidden ones and lets you remove them. Before starting a job, use
**Review applications** to check the names, sources and package IDs.
**Update on their devices…** (chosen packages) and **Update
all…** start a job that runs **where it is outdated**: the server finds the
devices where a chosen package, or for **Update all…** any package that
isn't pinned, is outdated as the job starts, so a device updated since the
page loaded isn't part of it and the browser sends no device list. The
dialog also offers chosen devices, companies, tags or every device instead.

### Uninstalling from the software list

The request names each program as the software list does: its name, the
source that found it (`windows`, `windows_store`, `macos_app`, `dpkg`,
`rpm`, `pacman`, `flatpak`, `flatpak_user` or `snap`), its version, where
the source records one its architecture, and for `flatpak_user` the user
the list names (`400 invalid_application_run` without one; other sources'
programs are sent without it). Each program goes to devices on its source's
platform.
Everything that would break the system is refused before anything is
removed, and the item fails with the reason.

**Windows** programs installed for every user: the Agent runs the
program's quiet uninstaller, or `msiexec /x {product code} /qn /norestart`
for a Windows Installer package. It waits up to two minutes for the program
to leave the list, since some uninstallers hand the work to a copy of
themselves and exit at once. A program with neither fails. Programs
installed for one user (`windows_user`) are refused (`400
invalid_application_run`): they live in their user's registry hive and
often need that user signed in.

**Microsoft Store** apps (`windows_store`), with Windows' package manager
(`Windows.Management.Deployment.PackageManager`), as SYSTEM:

1. The packages are found as the software list finds them, by name, version
   and architecture. Packages of several families under one name fail,
   naming the families; none is removed.
2. Refused: what `Get-AppxPackage` reports as `NonRemovable`, decided the
   way it decides it: a package signed as part of Windows
   (`SignatureKind` `System`), or a family on Windows' uninstall blocklist,
   as `IsPackageFamilyInUninstallBlocklist` in `appxalluserstore.dll`
   answers (Windows Security and App Installer are on it). That export isn't
   documented; where it is missing, Windows' own refusal decides. App
   Installer (`Microsoft.DesktopAppInstaller_8wekyb3d8bbwe`) is refused in
   any case: MeshRMM's winget comes with it.
3. A family Windows provisions (`FindProvisionedPackages`), installing it
   for each new user, is deprovisioned first
   (`DeprovisionPackageForAllUsersAsync`), so a user signing in meanwhile
   doesn't get it again.
4. Each package is removed for every user who has it
   (`RemovePackageAsync` with `RemovalOptions.RemoveForAllUsers`). Nothing
   asks Windows to delete users' data: a user's folder in
   `%LOCALAPPDATA%\Packages` stayed when this was tried with a user not
   signed in at the console.
5. A failure gives Windows' own text and its error code ("Deployment
   DeStage operation … failed with error 0x80070032. See
   http://go.microsoft.com/fwlink/?LinkId=235160 … (0x80070032)"). An
   operation still running at the item's time limit is cancelled. A package
   still installed for any user afterwards fails the item.

**Linux**, as root, without asking anything:

| Source | Found by | Dry run | Removed with |
|---|---|---|---|
| dpkg | Name and architecture in `/var/lib/dpkg/status` | `apt-get -s remove name:arch` must remove nothing else | `apt-get remove -y -q -o DPkg::Lock::Timeout=300 name:arch`, or `dpkg --remove` without APT |
| rpm | `rpm -q name-version-release.arch`, so one of several kernels can be chosen | `rpm -e --test` must find no package that needs it | `dnf remove -y`, else `yum remove -y`, else `rpm -e` |
| pacman | `pacman -Q name` | `pacman -Rsp` must find no package that needs it | `pacman -Rs --noconfirm` |
| Flatpak | Name or ID, and version, in `flatpak list --system --app` | | `flatpak uninstall --system --noninteractive -y` |
| Flatpak, a user's own (`flatpak_user`) | Name or ID, version and architecture, among the applications deployed in the user's `~/.local/share/flatpak`, read as the [software list](hardware-and-software.md) reads them | | `flatpak uninstall --user --noninteractive -y app/<id>/<arch>/<branch>`, as the user (below) |
| Snap | `snap list name` | | `snap remove` |

- Refused: dpkg's `Essential: yes`, `Protected: yes` and `Priority:
  required` packages; the packages in DNF's `/etc/dnf/protected.d` (and
  YUM's); pacman.conf's `HoldPkg`; the packages that own the running
  kernel's image, its modules' folder or their index (`/boot/vmlinuz-…` and
  `/lib/modules/…`, from `/proc/sys/kernel/osrelease`); the package, if
  any, that owns the Agent's program; and snaps that aren't applications
  (bases, the core, snapd, kernels, gadgets and content snaps, as for
  [scans](#package-managers)).
- A removal that would take other packages with it is refused. APT's names
  the first of them ("Removing it would also remove ubuntu-desktop-minimal,
  ubuntu-session and xdg-desktop-portal-gnome, which depend on it"), rpm's
  and pacman's give the manager's complaint. Remove them together with a
  script if that is meant.
- DNF and pacman (`-Rs`) also remove the dependencies nothing else needs
  and that weren't installed by name. APT leaves them for `apt-get
  autoremove`, which would remove every package nothing needs, not only
  these. Configuration files stay (no purge).
- Names, versions and architectures are limited to the characters the
  managers use, starting with a letter or digit, so none reads as an
  option. Only the system's own `/usr/bin`, `/usr/sbin`, `/bin` and
  `/sbin` are searched for the managers.
- A package still installed afterwards fails the item. Several Flatpaks with
  the name fail, naming their IDs: uninstall the one meant from the
  device's packages.
- A Flatpak in a user's own installation is removed by Flatpak running as
  that user: the account the list names, looked up by name (or by ID, when
  the list names it by ID) in the user database, with its groups, its home
  folders' installations (homes it owns, from `/etc/passwd` and `/home`),
  and an environment of its own (`HOME`, `USER`, `LOGNAME`, `PATH`, the
  locale, `FLATPAK_USER_DIR` set to the installation the list read, and its
  `XDG_RUNTIME_DIR` and session bus where `/run/user/<uid>` is the
  account's). An account the user database doesn't know fails. It runs
  outside a systemd scope, so it stops with the Agent's service. The ref
  is built from where the app's `current` link points, and only from an
  architecture and branch of letters, digits, `.`, `_` and `-` not starting
  with `-` or `.`. The user's data in `~/.var/app/<id>` stays
  (no `--delete-data`), as for the system installation and APT.

**macOS**, as root, for the bundles the software list has under the name
(and version), in `/Applications` and users' `~/Applications`, looking at
every copy before removing any:

1. Refused: bundles whose real path (symbolic links resolved) is under
   `/System`, that System Integrity Protection guards (`restricted`), that
   are on a read-only volume such as the system volume, that Apple signed
   as part of macOS (`Software Signing`, which includes Xcode), or that a
   `com.apple.` package installed; and MeshRMM's Agent (bundle identifier
   `com.meshrmm.agent`, or the bundle the Agent runs from).
2. A bundle a Homebrew cask installed (an `app` or `suite` artifact in
   `brew info --json=v2 --installed --cask`, in an Applications folder) is
   uninstalled with `brew uninstall --cask`, as the installation's owner
   (see [Homebrew](#package-managers)).
3. A bundle with installer package receipts (`pkgutil --file-info`) is
   removed with each package's files outside it, from `pkgutil --files`
   under the receipt's volume and location: files and symbolic links only,
   never one another receipt lists, nor anything under `/System`, `/usr`
   (outside `/usr/local`), `/bin`, `/sbin`, `/Library/Apple` or
   `/var/db`. Launch daemons among them are stopped first (`launchctl
   bootout system`). The package's folders that are a vendor's own are
   removed when empty: three levels deep or more, such as
   `/Library/Application Support/Vendor`, four under `/usr/local`, or a
   folder in `/Applications`. Then `pkgutil --forget`. A package
   that also installed other applications keeps its files and receipt:
   only the chosen bundle goes, and the item says so.
4. Any other bundle is removed, without following links inside it, since
   macOS records nothing else it installed.

A bundle the list found through a symbolic link is removed where it is, and
the link with it. An item whose bundle is still listed afterwards fails.

### How a run works

A device does one scan or run at a time, on its own thread, so the control
connection never waits for a package manager. The server refuses a second
run while one is in progress (`409 application_run_running`), and the
database holds at most one pending run and one pending scan per device, so
two requests at once can't both start one. A job holds a device's part back
until the device is free.

1. The Agent scans, so it knows what is installed and outdated.
2. It works through the applications one at a time, reporting progress. Each
   has 30 minutes, and all of them four hours: one started near the end gets
   only what is left, and whatever is left after that fails. A program that
   runs too long is stopped with what it started: a process group on macOS
   and Linux, and on Windows a job object the program is put in before it
   runs. Windows Installer does its work in its own service (`msiserver`),
   outside the job, so an `.msi` install can go on after its time is up.
3. It scans again, so the website shows the result.

Each application ends as one of:

| Outcome | Meaning |
|---|---|
| Done | Installed, updated or uninstalled. |
| Nothing to do | Already installed, already up to date, or not installed. |
| Skipped | Not for this device: none of its ways to install is for the device's platform or uses a package manager the device has, or it's pinned in the library. The reason says which. |
| Failed | The manager or installer failed or timed out; the error and the end of the output say why. |

The run is skipped when every application was, succeeds when nothing
failed, partly fails when some did, and fails when all those not skipped
did or it couldn't start. A skipped run is not a failure: it raises no
alert, and its job's device shows as **Skipped** with the reasons. The
server also skips a job's device without asking it when the device's last
scan found none of the package managers the applications install with
("The device has no Flatpak, which the application installs with"), and
refuses such a run on one device (`400 not_applicable`).

A run's row in the device's **History** counts what it did ("2 done,
1 failed"), or says it had nothing to do ("Nothing to do: 2 applications
already up to date"). The job's page lists, under each device, the
applications that failed or were skipped and why, the first three inline
and the rest behind **N more**. A run that needs a restart says so. MeshRMM
doesn't restart for applications; use [patch management](patch-management.md)
or a script for that. An [Agent update](devices.md#agent-updates) waits for
a run until its result is stored, and for a scan until it reaches the
server; on Linux the package managers run in a systemd scope of their own,
so even an Agent that stops anyway doesn't cut one off. The Agent keeps a
run's result on disk until the server has it (posted to
`/v1/agents/{id}/application-runs/{run}/result`, and retried for up to a
week), so a run that finishes while the device is offline, or before the
Agent or the device restarts, is still reported. A run that hasn't reported
five hours and 15 minutes after it started is lost, and a result that
arrives after that replaces **lost**: the run did happen. A scan whose
report three connections in a row fail to send is dropped, and left out of
what the Agent says it still owes on the next connection.

Each application keeps the last 16,384 characters of its output, and a run
1 MiB of output in all, shared evenly between its applications, so a result
always fits a message to the server.

Every time the Agent connects, it first says which scans and runs it is
doing or has yet to report, including runs whose results it holds from
before a restart, and it says so again a minute later. Any other the server
asked for before that connection is lost at once ("The device's Agent
restarted, or the device did, before it finished"): the Agent restarted,
the device rebooted, or the connection dropped before the Agent got it. (One
asked for within the last 30 seconds may be on its way on the new
connection, so what the Agent says a minute later settles it.) The device is
free for
the next run, and **Scan now** asks for a new scan.

## Policies

Two policy actions, under **Jobs → Policies**:

- **Install applications** installs chosen library applications. It runs on
  its schedule, and also on each newly enrolled device it covers, whatever
  its trigger, so new devices get the standard applications. Devices that
  have them already are left as they are. Devices that can't use any of the
  applications' ways to install (another platform, or no package manager
  they install with) are skipped with the reason, not failed.
- **Update applications** updates every outdated application, only chosen
  ones, or every one except chosen ones. The chosen ones are library
  applications, and other packages written as `source:id` (such as
  `winget:Mozilla.Firefox`). Pinned applications are never updated.

A policy reads the library each time it runs, so changing an application
changes what its policies do next. A library application that a policy names
can't be deleted (`409 application_in_use`). Saving one of these policies
needs `automation.manage` and `applications.deploy`.

## Alerts

| Condition | Raised when | Resolved |
|---|---|---|
| Application install failed | An install or update of applications, by hand, in a job or by a policy, failed partly or entirely, or never reported back. Each failed application gets its own alert; a lost run gets one. | Never: a person resolves it. |
| Application updates pending | The device's last scan lists outdated applications, other than pinned ones, that have been outdated for more than N days. | When none has been outdated that long. |

An "Application updates pending" rule can [heal itself](monitors.md#self-healing)
with a shared script that updates the applications, since its alert clears once
they're updated. "Application install failed" can't: a person has to look.

## Permissions and audit

| Permission | Allows | Technician |
|---|---|---|
| `applications.view` | Seeing the library, devices' packages, the fleet's outdated ones and the application history, and asking devices to scan. | Yes |
| `applications.deploy` | Installing, updating and uninstalling on devices, one at a time or as jobs (whole companies, tags or every device need `jobs.run_wide`), and saving application policies. | Yes |
| `applications.manage` | Adding, changing and deleting library applications. Adding or changing a custom installer, which runs as SYSTEM or root with the arguments and commands as written, needs `scripts.run` too. | No |

Personal [API tokens](api.md#api-tokens) work with every route. The audit
log records:

- `application.create`, `application.edit` and `application.delete`, with
  the application's sources;
- `application.scan`, `application.install`, `application.update` and
  `application.uninstall` for each run on one device, with what it covers;
- jobs as `job.start`, whose metadata includes `applications`.

## Security

- Package IDs reach a manager's command line as their own arguments, never
  through a shell. They are limited to the characters each manager uses,
  start with a letter or digit, never contain `..`, and can't be read as an
  option. Versions are limited the same way. The server checks them when an
  application, request or policy is saved, and the Agent checks them again.
- A custom installer's arguments and uninstall command are passed as
  written: they are commands that run as SYSTEM or root. That is why
  changing the library needs `applications.manage`, which the Technician
  role doesn't have, and adding or changing a custom installer `scripts.run`
  too, the permission to run scripts as SYSTEM or root. They must fit on one
  line of at most 2,000 characters.
- The Agent fetches installers with its own credentials, only for a pending
  run that names them, and checks their SHA-256 against the toolbox's.

## API

| Route | |
|---|---|
| `GET /v1/applications` | The library: each application's `sources`, `pinned_version`, `installed` and `outdated` device counts, and the `policies` that use it. |
| `POST /v1/applications`, `PUT /v1/applications/{id}` | `{name, description, pinned_version, sources: [{source, package_id}` or `{source: "custom", platform, file_id, install_arguments, uninstall_command, detection}]}`, where `detection` is `{kind: "application", name, min_version}`, `{kind: "file", path}` or `{kind: "registry", key, value}`. `409 application_name_taken`; `403 permission_denied` for adding or changing a custom installer without `scripts.run`. |
| `DELETE /v1/applications/{id}` | `409 application_in_use` while a policy names it. |
| `GET /v1/agents/{id}/packages` | `{device_id, status: {managers, scanned_at, received_at}, scanning, running, packages}`: each package's `source`, `package_id`, `name`, `version`, `available_version`, `outdated_since`, `application_id`, `application_name` and `held`. |
| `POST /v1/agents/{id}/packages/scan` | Asks the online device to scan; returns the scan's run, or the scan already asked for. |
| `POST /v1/agents/{id}/application-runs` | `{action: "install", application_ids}`, `{action: "update", mode: "all"}` or `{action: "update", mode: "only" or "except", application_ids, packages}`, or `{action: "uninstall", application_ids, packages, inventory: [{name, source, version, architecture, user}]}`, with packages as `source:id` and inventory programs as the [software list](hardware-and-software.md) gives them (`source` other than `windows_user`; `user` for `flatpak_user` only). Returns the run. `409 device_offline`, `409 application_run_running`, `409 application_pinned` when everything an update names is pinned, `400 not_applicable` when nothing is for the device. |
| `GET /v1/application-runs?device_id=&action=&limit=` | Runs, newest first (50 by default, at most 200). |
| `GET /v1/application-runs/{id}` | A run with each application's `outcome`, `version`, `exit_code`, `error` and `output`. |
| `GET /v1/packages/outdated?query=&limit=&offset=` | A page of the fleet's outdated packages, on the most devices first, then by name: `{packages, matching, totals}`. Each package has `source`, `package_id`, `name`, `application_id`, `application_name`, `held` (pinned), `available_version` (the newest a scan offered) and `devices` (how many have it outdated). `query` matches part of the name, the ID or the library application's name, in any case; `matching` is how many packages it matches. `totals` is `{packages, updates}` of the packages that aren't held, whatever the search: how many, and how many devices have each outdated, added up. `limit` is 100 by default and at most 200; 0 returns only the counts. |
| `GET /v1/packages/outdated/devices?package=&limit=&after=` | A page of the devices with `package` (`source:id`) outdated, in device ID order: `{devices: [{device_id, device_name, version, available_version, outdated_since}], next}`. `next` is the `after` of the next page, `null` on the last. `limit` is 100 by default and at most 200. |
| `POST /v1/jobs` | `{applications: {…as for a run…}}` with the [job's target](automation.md#api). An update can also have `target: "outdated"` with `packages` (`source:id`, at most 50): the devices where any of them is outdated as the job is created, or with none, the devices with any package outdated that the library doesn't pin. It needs `applications.deploy` but not `jobs.run_wide`, since it only updates what devices have outdated; a script, file, install or uninstall can't use it (`400 invalid_job`), and neither can a policy or an alert rule. `409 application_pinned` as for a run. Each of the job's devices (`GET /v1/jobs/{id}/devices`) has `applications`: `[{name, outcome, error}]` for those that failed or were skipped. |

A run reads `{id, device_id, device_name, action, summary, status, progress,
requested_by, policy_name, job_id, error, succeeded, unchanged, skipped, failed,
reboot_required, created_at, completed_at, items}`, where `action` is `scan`,
`install`, `update` or `uninstall`, `status` is `pending`, `succeeded`,
`partial`, `failed`, `skipped` or `lost`, and each item's `outcome` is
`succeeded`, `unchanged`, `skipped` or `failed`. A skipped run's `error`
gives the reasons.

```sh
# Install Firefox (a library application) on one device.
curl -sH "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"action": "install", "application_ids": ["'"$FIREFOX"'"]}' \
  "$MESHRMM/v1/agents/$DEVICE/application-runs"

# Update everything outdated on every device in a company, waiting a day for offline ones.
curl -sH "Authorization: Bearer $MESHRMM_TOKEN" -H "Content-Type: application/json" \
  -d '{"applications": {"action": "update", "mode": "all"}, "target": "companies",
       "device_ids": [], "company_ids": ["'"$COMPANY"'"], "tag_ids": [], "offline": "wait", "wait_hours": 24}' \
  "$MESHRMM/v1/jobs"
```

## Retention

Runs and their applications' results are kept for a year, as each device's
application history. A deleted device's packages go with it; its runs stay.

## Limits

- Per-user programs on Windows (installed for one user only) aren't offered
  for uninstalling; neither are programs with no quiet uninstaller that
  aren't Windows Installer packages.
- A pinned version installs with winget, Chocolatey and Snap (a version a
  channel offers now), and with Flatpak when it is a commit. Homebrew
  installs its current version, as does Flatpak for a version number;
  pinned applications are held back from updates everywhere.
- macOS uninstalls haven't been run on a Mac: removing another developer's
  application may need the Agent to have the App Management or Full Disk
  Access permission (granted by an MDM profile), and otherwise fails with
  "Operation not permitted". A cask whose uninstaller asks for a password
  fails, as installs do.
- A Linux package that another installed package needs isn't uninstalled
  from the software list, even when that one is a meta package such as
  `ubuntu-desktop`.
- An existing device first lists its applications at its next update scan,
  or on **Scan now**. With the update scan interval at 0, devices list
  applications only when asked, around a run, or in the scan after a restart
  an update scan said was pending.
- Alerts name the failed application, but don't link to its run; the
  device's **Applications** tab has the history.

## How it's built

- `crates/protocol-types/src/applications.rs`: the wire types, the package ID
  and version rules, and the limits and timeouts.
- `agent/src/remote/applications.rs`: scans and runs on their own thread, one
  at a time, and the results queue that outlives reconnects. The files in
  `agent/src/remote/applications/` are:
  - `windows.rs`, `macos.rs` and `linux.rs`: the managers and installers;
  - `linux/inventory.rs`, `macos/inventory.rs` and `windows/store.rs`:
    uninstalling from the software list;
  - `removal.rs`: what those read and refuse, and the command lines they
    and pinned installs run, tested on every platform;
  - `parse.rs`: the managers' output, tested on captured output in
    `fixtures/`;
  - `download.rs`: installer downloads.

  `agent/src/remote/process.rs`, shared with update scans and installs,
  runs programs with timeouts and the scan's or run's deadline.
- `server/src/applications/`:
  - `library.rs`: the library and its checks;
  - `store.rs`: devices' packages;
  - `outdated.rs`: the fleet's outdated packages, a page of one's devices,
    and the devices a job where packages are outdated covers;
  - `runs.rs`: runs and their lost and history sweeps;
  - `jobs.rs`: what a run or job does on each platform;
  - `policies.rs`: application policies;
  - `mod.rs`: the engine's task and the Agent's reports.
- The API is `server/src/api/applications.rs`. The alert rules are
  `server/src/alerts/applications.rs`.
- Tables: `applications` and `application_sources` (the library),
  `device_application_status` and `device_packages` (each device's last
  scan), `application_runs` and `application_run_items` (the history),
  `application_jobs` and `application_policies` (what a job or policy does).
- The website is `dashboard/features/applications/`.

## Tests

- `cargo test -p meshrmm-agent applications` parses winget, Chocolatey,
  Homebrew, Flatpak and Snap output, and for uninstalls from the software
  list dpkg's status, APT's dry run, `snap info`'s channels, Homebrew's
  casks and `pkgutil`'s receipts, the refusals and the command lines. `--
  --ignored` scans the computer it runs on, read-only.
- `cargo test -p meshrmm-protocol-types` covers package ID and version
  rules, version comparison and name matching.
- `cargo test -p meshrmm-server --test integration applications::`, on SQLite and
  PostgreSQL, covers:
  - the library's checks and permissions, including `scripts.run` for
    custom installers;
  - package IDs that differ in case;
  - two requests at once, and runs a restarted Agent no longer has;
  - scans, installs, updates and uninstalls on a device, including software
    list programs sent to their own platform;
  - jobs and policies, including enrollment;
  - alerts and lost runs;
  - API tokens.
- `npm test` in `dashboard` covers the library editor (including which
  changes touch a custom installer), the policy and alert models, and
  which pages show.
