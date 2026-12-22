# Patch management

Agents scan their computers for pending operating system updates and install
them when asked. The website shows each device's pending updates, last scan
and update history, gives the fleet an overview, installs on many devices at
once as a [job](automation.md), and installs on a schedule with
[automation policies](automation.md#policies). [Update rules](#update-rules)
block a bad update, a policy can [wait](#waiting-before-installing) until
updates have been out for some days, and the user can
[postpone](#postponing-a-restart) the restart. [Alert rules](alerts.md) watch
for updates pending too long, failed installs and restarts left pending.

## Scanning

The coordinator scans as SYSTEM or root, on its own thread, one scan or
install at a time, so the control connection never waits for a package
manager. A scan reports every pending update with:

| Field | Meaning |
|---|---|
| ID | What an install names it by: Windows Update's update ID, a macOS label, a package name (`name.arch` for DNF and zypper), or `patch:` and a SUSE patch's name. |
| Title, KB | The update's title; a Windows update's Knowledge Base article. |
| Version, current version | The version it installs and the one installed now, for packages and macOS updates. |
| Category | Security, Critical, Definition, Driver, Feature pack, Service pack, Update rollup, Upgrade, Tool or Other ([below](#categories)). |
| Severity | Critical, Important, Moderate or Low, where Microsoft or the distribution rates it. |
| Size | The download size, where the platform says. |
| Restart | Installing it may need a restart. |
| Released, source | When it was published, and its repository, pocket (such as `noble-security`) or advisory (such as `ALSA-2025:1234`), where the platform says. |

A scan also says whether the computer has to restart to finish installing
updates. The server keeps the latest scan's list and remembers when each
update was first seen, which alert rules use. A failed scan (no network, a
package manager another program holds) keeps the last list and shows the
error. Most scans list what the last one did: the server keeps a hash of the
stored list and, when a scan's updates (in any order) hash the same, writes
only the scan's status (when it ran and arrived, the manager, the restart
pending) and leaves the list alone.

Agents keep their own scan schedule, by the scan interval (**Settings →
General**, 24 hours by default, 0 to scan only when asked). When an Agent
connects, the server tells it the interval and the last scan it received from
the device (how long ago, and whether it said to restart), and when the
interval is saved changed, it tells every connected Agent the new one. The
server does no periodic work for scheduled scans. The Agent
(`agent/src/remote/updates/schedule.rs`) scans:

- an interval after its last scan, put off by up to a tenth of the interval
  at random, so devices that scanned together drift apart. Any scan counts
  as the last one, whoever asked for it;
- when its last scan is older than the interval as it connects (or it never
  scanned), as a whole fleet's is after the server was down: at a random
  moment from one minute to an hour after connecting (or the interval, if
  shorter), never at once, so 100,000 devices scan about 28 a second;
- when its last scan said to restart and the computer has started since: one
  to five minutes after connecting, so the website sees the restart done,
  even with the interval at 0. A reconnect without a restart follows the
  schedule;
- at once when a user chooses **Scan now**, a scan job runs, or a scan
  policy fires.

Scheduled scans run only while the Agent is connected: one that comes due
while it is offline runs by the schedule the next connection brings. A scan
already running answers any asked for meanwhile. Each scan is also an
application scan ([application deployment](application-deployment.md)).

A scan the Agent hasn't reported 45 minutes after it was asked for is lost.
The Agent gives a scan 30 minutes ([below](#time-limits)), so it reports a
failed scan first. One that a restart ended is lost sooner
([below](#installs-that-a-restart-ends)).

### Per platform

| | Windows | macOS | Linux |
|---|---|---|---|
| Service | Windows Update Agent (`IUpdateSearcher`, `IsInstalled=0 and IsHidden=0`) | `softwareupdate --list` | APT, DNF (4 and 5), YUM, pacman, zypper |
| Categories | Windows Update's classification | By title ([below](#categories)) | Security from the security pocket, advisory or patch, else Other; Other on Arch |
| Severity | MSRC severity | No | DNF/YUM advisories, zypper patches |
| Size | No | Yes | APT, DNF, pacman |
| Release date | Yes | No | DNF 5 advisories, zypper patches |
| May need a restart | Each update's install behavior | `Action: restart` | The patch's restart flag (zypper); kernels, firmware, microcode, glibc, systemd and D-Bus |
| Restart pending | Windows Update's flag, `RebootRequired` and `RebootPending` | Updates the Agent installed that need a restart, until the Mac starts again | `/run/reboot-required` (APT); `needs-restarting -r`, else the newest kernel against the running one (DNF/YUM); the running kernel's modules removed (pacman); `/run/reboot-needed`, as `zypper needs-rebooting` checks (zypper) |

- **Windows** reports no size: `MaxDownloadSize` is the largest of every
  package variant (tens of gigabytes for a cumulative update), not what the
  computer downloads.
- **macOS** has no "restart pending" flag a program can read: an update
  `softwareupdate` has prepared waits on the Update volume, and Apple
  reports that state only to an MDM server
  (`softwareupdate.install-state`). So the Agent keeps its own record. When
  an update it installed needs a restart (`Action: restart`, or
  `softwareupdate` saying "Please restart immediately"), it writes the
  kernel's ID for the running boot (`kern.bootsessionuuid`) to
  `restart-pending` in its folder, and scans say a restart is pending until
  the Mac starts again, when the record is removed. An update a person
  installed in System Settings or with `softwareupdate`, and hasn't
  restarted for, isn't seen. `softwareupdate` can take a minute or more and
  needs Apple's servers.
- **APT** refreshes its lists (`apt-get update`) and simulates
  `dist-upgrade`, so it lists upgrades only (new dependencies install with
  them), and leaves out phased Ubuntu updates as `apt` does.
- **DNF/YUM** runs `check-update --refresh` and reads advisories from
  `updateinfo` (DNF 4) or `advisory list` (DNF 5). DNF's `repoquery
  --upgrades` gives the download sizes; YUM (yum-utils' `repoquery`) has no
  such query, so YUM updates have none.
- **pacman** syncs copies of the databases into a temporary folder, never
  the real ones (a sync without an upgrade would leave Arch partly
  upgraded), through `checkupdates` when installed. Sizes come from
  `pacman -Sup --print-format` against those copies; a package already in
  the cache downloads nothing and shows no size.
- **zypper** (openSUSE Leap and Tumbleweed, SUSE Linux Enterprise) refreshes
  the repositories and reads `list-patches` and `list-updates` in zypper's
  XML output. Each needed patch is an update of its own (`patch:` and its
  name, such as `patch:openSUSE-SLE-15.6-2025-1092`, titled with its summary
  such as "Security update for openssh"), with SUSE's category, severity,
  restart flag and release date. A package a needed patch upgrades to the
  same version (from the patch's conflicts in `zypper info -t patch`) is
  left out, as installing the patch installs it; other package updates,
  such as Packman's, are listed by `name.arch`. zypper reports only a whole
  transaction's download size, not each package's, so zypper updates have
  none. Devices without a supported manager show "no supported update
  manager"; jobs skip them.

### Categories

Windows Update classifies every update. Linux and macOS updates are put in
the categories that matter for choosing what to install:

- **Linux:** an update from a security pocket (`*-security`,
  `Debian-Security`), with a security advisory, or a SUSE patch of the
  `security` category is Security; every other is Other. Arch Linux
  publishes no advisories, so all its updates are Other.
- **macOS:** a newer major macOS is Upgrade; other macOS updates, Background
  Security Improvements and Rapid Security Responses are Security; XProtect,
  MRT, Gatekeeper and configuration data are Definition; everything else
  (Safari, Command Line Tools) is Other.

## Installing

An install chooses chosen updates, the updates in chosen categories, or
every pending update, and what happens afterwards:

- **Restart:** never; if required (an installed update, or the computer,
  says so); or always.
- **Delay:** 1 minute to 24 hours (5 by default) of warning before the
  restart.
- **Postponing:** how many times (none by default, at most 20) and for how
  long each time (5 minutes to 24 hours) a signed-in user may
  [postpone](#postponing-a-restart) it.

[Blocked](#update-rules) updates stay out, and so do those a policy
[waits](#waiting-before-installing) for.

The Agent scans first and installs only what is pending then (chosen updates
no longer pending fail with "It is no longer pending"), reports progress such
as "Installing 2 of 5: …", installs, scans again, and sets the restart. Each
update's outcome is kept: Installed, Failed with the error, or Held back
with why. The install as a whole **succeeded** (every chosen update that
wasn't held back installed, or none was pending),
was **partial**, or **failed** (nothing installed, or it couldn't start, such
as when another program holds the package manager); one the Agent hasn't
reported five hours after it started is **lost**; the Agent gives an install
four hours ([below](#time-limits)), so it reports a failed install first. The
Agent keeps an install's result on disk until the server has it, so one that
finishes while the server is unreachable, or before the Agent or the device
restarts, still arrives, and replaces **lost** if it arrives that late. An
[Agent update](devices.md#agent-updates) waits for an install until its
result is stored, and for a scan until it reaches the server. A
device installs one thing at a time: a second install while one runs fails
at once, and on the device page **Install** is refused (`409
install_running`).

#### Installs that a restart ends

Every time the Agent connects, it first says which scans and installs it is
doing or has yet to report, including installs whose results it holds from
before a restart, and it says so again a minute later. Any other the server
asked for before is lost at once ("The device's Agent restarted, or the
device did, before it finished; it may have done part of it"), such as an
install that was starting as the computer shut down. The device is then free
for the next install, and a job or policy gets its answer. One asked for
within the last 30 seconds may still be on its way to the Agent, so it is
settled by what the Agent says a minute later.

| | Windows | macOS | Linux |
|---|---|---|---|
| How | Download in one batch, then install each update on its own (`IUpdateInstaller`, quiet) | `softwareupdate --install <label>` per update, `--all` for everything | APT: `apt-get install --only-upgrade`, `dist-upgrade` for everything; DNF/YUM: `upgrade <name.arch>`; pacman: `pacman -Syu`; zypper: `install -t patch` and `update <name.arch>`, `patch` then `update` for everything (`dist-upgrade` on Tumbleweed and Slowroll) |
| Chosen updates | Yes | Yes | Yes; pacman only everything |
| Per-update outcome | The installer's result for each | Whether its label is still pending | Whether the new version is installed; for a patch, whether it is still needed |
| Progress | Per update | Per update | Per install |
| Restart notice | Windows' countdown notification with the message | A panel on the desktop, shown again as the restart nears; `shutdown` warns users at a terminal | A desktop notification, shown again as the restart nears; `shutdown` warns users at a terminal (`wall`) |

- **Windows:** once an update says the computer must restart before it can
  install more, the remaining ones fail with that reason. Licence terms are
  accepted.
- **macOS:** on Apple silicon, `softwareupdate` needs a volume owner's
  password to install macOS itself as root, which the Agent doesn't have:
  such an install fails with "On Apple silicon, macOS updates must be
  installed by a user at the Mac". Other updates (Safari, XProtect, Command
  Line Tools) install.
- **Linux:** APT runs non-interactively, keeps changed configuration files,
  waits up to 10 minutes for the dpkg lock, and suspends `needrestart` so it
  can't restart the Agent mid-install. zypper runs non-interactively,
  accepts licences, includes patches that ask for a restart or show a
  message, waits up to 10 minutes for another program's lock
  (`ZYPP_LOCK_TIMEOUT`), and runs again, up to twice, when it first updated
  itself (exit code 103). openSUSE supports only `dist-upgrade` for
  Tumbleweed and Slowroll, so **Install all** runs that there; chosen
  updates still install one by one. Transactional systems (MicroOS, SLE
  Micro) keep the root file system read-only and update through
  `transactional-update`, which the Agent doesn't run: installs there fail
  with zypper's error. Package managers run in a systemd
  scope of their own, so an Agent that stops anyway doesn't cut a
  transaction off ([Linux Agent](linux-agent.md#updates)). Arch Linux
  supports only upgrading everything at once, so pacman devices offer
  **Install all** only (`400 selection_unsupported` otherwise).
- **Restarts** use the platform's scheduled shutdown (`InitiateShutdownW`
  with a grace period on Windows, `shutdown -r +N` on macOS and Linux), so
  the countdown survives the Agent restarting. The message tells the user
  that the computer will restart to finish installing updates from their IT
  administrator, and to save their work. On macOS
  and Linux the coordinator also asks the session helper of every user
  signed in to a desktop (not the login screen's) to show it, with the time
  left and the time of the restart ("Restart in 5 minutes … It restarts at
  14:35."), and tells the helper of anybody who signs in before the
  restart. Each helper shows it again 60, 30, 15, 10, 5, 2 and 1 minutes
  before the restart, replacing the last one
  (`agent/src/remote/restart_notice.rs`):

  - **Linux:** a desktop notification through the session's notification
    service; from 15 minutes before, it stays until the user closes it. A
    desktop without the service shows nothing, and the coordinator logs
    that.
  - **macOS:** a panel in the main display's corner for 15 seconds, like the
    connection notification; the last one stays until the restart.

  The coordinator keeps the restart in memory only: if the Agent restarts
  during the countdown, Linux helpers (which stop with it) show no more
  reminders, and nobody who signs in after that is told. After the restart
  the Agent reconnects and scans within a few minutes, and the website shows
  the restart done.

### Postponing a restart

When the install allows it, whoever is signed in at the screen gets a window
instead of the plain warning: that updates need a restart, how long until it,
**Restart now**, and **Postpone 1 hour** (or whatever the install says) with
how many times are left. It doesn't take the keyboard
focus, and it stays until it is answered or the time is up. The warning is at
least 5 minutes, so there is time to answer.

- **Postpone** closes the window; after that time it comes back with a new
  warning. The website shows the restart's new time and how often it was
  postponed.
- **Nobody answers** by the end of the warning, or it was postponed as often
  as allowed: the operating system counts the last minute, or the whole last
  warning, down with its own notice (**Restarts** above), and the computer
  restarts. So the latest it restarts is the first warning plus, for each
  postponement, its time and another warning.
- **Nobody is signed in** at the screen (or only over SSH, at a terminal, or
  over Remote Desktop, whose sessions the window doesn't reach): there is
  nobody to ask, so the restart goes ahead after the ordinary warning. A
  time already postponed to stands, though, even when the user signs out.
  A user signed in with the screen locked is asked, and gets the whole
  warning to come back.

The Agent (`agent/src/remote/updates/restart.rs`) keeps the restart, what is
left of its postponements and its deadline in `pending-restart.json` in its
folder, with the running boot's ID, so restarting the Agent, updating it or
signing out and in again gains no postponements, and a computer that started
in the meantime isn't restarted again. A computer that slept through the
time asks again with a fresh warning; past the deadline it only warns.
Setting the clock back gains at most one postponement's time. Another
install that has to restart joins the restart already waiting: it never
moves it later or adds postponements, and one that allows none takes over at
once. A running install holds the restart off until it is done. If the
window can't be shown, the ordinary countdown runs.

A [maintenance window](maintenance-windows.md#maintenance-while-installing)
the install set for itself lasts through the postponed restart. A window
that holds back scheduled automation doesn't stop the restart of an install
that already ran, postponed or not.

### Time limits

A scan has 30 minutes and an install, with the scans before and after it, 4
hours (`UPDATE_SCAN_TIMEOUT_SECONDS`, `UPDATE_INSTALL_TIMEOUT_SECONDS`).
Each tool also has its own limit (such as 10 minutes for `apt-get update`
and 3 hours for an install). By the deadline:

- **macOS and Linux:** every tool still running is stopped with whatever it
  started (it runs in its own process group), and output that something it
  left behind holds open isn't waited for.
- **Windows:** the search, download and installs use Windows Update's
  asynchronous calls. Windows Update is asked to stop the one running and
  given a minute to; the run fails with "Windows Update did not finish the
  search within 30 minutes, so it was stopped" (or "… did not stop when
  asked"). Updates the install didn't get to fail with "The install ran out
  of time before it got to this update".

A scan or install that still hasn't returned five minutes after its deadline
(Windows Update not answering at all) is given up on: it is reported failed
("Windows Update did not answer within 4 hours"), the scans asked for during
an install are answered by a scan of their own, and the device takes the
next scan or install. Its thread is left to finish, and until it does no
other scan (for a scan) or install (for an install) starts: another one
waits for it, up to its own deadline, and then fails with "Windows Update
still hasn't finished an earlier install the Agent gave up on; restarting
the computer ends it". So nothing installs while an install given up on
might still be changing the computer, and at most one scan and one install
are left behind. A scan still runs beside an install given up on; it
changes nothing, and Windows Update and the package managers' locks keep the
two apart.

## Update rules

An update rule blocks an update, or approves it early for policies that
wait. Rules are on the **Rules** tab of **Updates** (`/update-rules`), and
the button on a pending update of a device starts one for it. A rule has:

- **What it is about:**
  - a Windows KB number (`KB5034441`);
  - a Linux package by its name without the architecture, for every version
    or one (as the package manager writes it, with the epoch and release:
    `1:3.5.9-1.fc44`);
  - any update by its whole title, in any case, or its ID, for macOS
    updates, Windows drivers and SUSE patches.

  `*` stands for any text in a package's name, a version or a title:
  `linux-image-*`, `3.0.*`, `*Firmware*`.
- **Which devices:** every one, those of chosen companies, or those with
  chosen [tags](devices.md#tags).
- **A note** on why, which everybody who sees the update on a device sees.

A blocked update is **never installed by a policy or a bulk install**. Where
it is pending it shows as **Blocked** with the rule and its note, and it
counts as blocked rather than pending: on the device, on the Updates page
(which can list the devices with blocked updates), in
[alert rules](#alerts) and in [reports](reports.md), whose compliance it
doesn't lower. Changing a rule, or a device's company or tags, changes this
at once. When one rule blocks an update and another approves it, it is
blocked.

A technician who may install updates can still install a blocked one on a
device: **Install** lists the blocked updates among those chosen with their
notes, and only **Install them anyway** includes them. The audit log's
`update.install` then says so and names the updates and rules. **Install
all** leaves them out unless that box is ticked. Other blocked updates stay
out even then, also as dependencies of the ones installed.

Rules can reach every company's devices, so changing them needs
`updates.block`, which only roles over every company grant. Whoever may tag
a device (`devices.edit`) can bring it under a tag's rule or take it out of
one, as with everything tags target.

### How a block holds

The server sends the device's rules with every install, and the Agent
applies them to what it finds pending then, including updates released since
its last scan. Package managers would also pull a blocked package in as a
dependency of another update, so the Agent keeps it out of the whole
transaction, and updates that can't install without it are held back with
it ("Kept back: installing it needs an update that is blocked or waiting").
The computer's own configuration (`apt-mark hold`, `versionlock`, zypper
locks, `IgnorePkg`) isn't changed, and still applies.

| | How | What it can't do |
|---|---|---|
| APT | The Agent simulates the install with preferences of its own that pin each blocked package to its installed version, and installs only if no blocked package would change. | With anything held back, updates that need to *remove* a package wait too (`apt-get upgrade --with-new-pkgs` instead of `dist-upgrade`). |
| DNF, YUM | `--exclude` for the packages, with `best=False` (DNF) or `--skip-broken` (YUM), so what needs them stays back. | |
| zypper | Locks in a file of the Agent's own beside the computer's locks, tried with `--dry-run` first. | A blocked package keeps back every patch that contains it, as a whole, since a patch can't be installed in part. On Tumbleweed, `dist-upgrade` fails with zypper's reason, and changes nothing, when it can't be done without the blocked package. |
| pacman | `--ignore` for the packages and for those that declare they need their new version, planned against a copy of the databases first. | Arch doesn't support partial upgrades. Packages only declare some of the library versions they need, so a blocked *library* can break programs built against its new version: block leaf packages, briefly. With `glibc` blocked nothing is upgraded. When pacman can't upgrade around the blocked package, such as when it was split or replaced, the install fails and changes nothing. |
| Windows Update | Each update installs on its own, so a blocked one is left out. | A later cumulative update contains the blocked one's changes; block it too. |
| macOS | Each update installs by its label, never `--all`. | |

Two things a block doesn't reach: updates installed some other way, by a
person, a script, an [application policy](application-deployment.md) or the
operating system's own automatic updating (Windows Update's schedule,
`unattended-upgrades`, `dnf-automatic`), which stays as the computer has it;
and a package that another update *newly* installs under a different name.

## Waiting before installing

An install policy can wait until updates have been out for a number of days
(0 to 365, 0 by default), with a number of its own for security and critical
updates. A bad update is then usually known, and can be blocked, before it
reaches the devices; a policy on a pilot group can install at once. Updates
that haven't been out for long enough are held back like blocked ones,
dependencies included, but still count as pending.

How long an update has been out counts from **its release date where the
platform gives one** (Windows Update, DNF 5 advisories, zypper patches),
**otherwise from when any device of this server first reported that
version**. A release date in the future counts as none. Each new version of
a package starts over, so on a distribution that updates one often, a long
wait can keep it back for good; for Arch Linux and Tumbleweed, where
everything moves together, leave it at 0. The server remembers when it first
saw a version for a year after a device last reported it.

- **Antivirus definitions** never wait.
- **Approve early**, an [update rule](#update-rules), lets one update
  install without waiting, on every device or some.
- An install a technician starts, on a device or in bulk, doesn't wait.
- The device's clock isn't used: the server sends its own time and the
  updates that are ready. An update the server hasn't seen yet installs only
  if its release date is old enough.

## The website

- **A device's Updates tab** (`/device?id=…&tab=updates`): the update
  manager, last scan, a scan error, a pending restart, the scan or install in
  progress with its progress, **Scan now**, the pending updates by category
  with checkboxes, the blocked ones last with their rule's note, **Install
  selected** and **Install all** with the restart choice, a button to block
  or approve an update for those who may, and the install history with each update's outcome, who or which
  policy started it, and the restart.
- **Updates** in the navigation (`/updates`): every device with its pending,
  security and critical counts, the oldest pending update's age, last scan,
  restart pending and last install; tiles and filters for devices with
  security updates pending, failed installs, restarts pending and devices not
  scanned for three days, a filter for blocked updates, by company, [tag](devices.md#tags) and operating
  system; and, for chosen
  devices, **Scan now** and **Install updates…** as a job. The server
  filters, orders and counts the fleet and sends it 100 devices at a time,
  **Show more** for the next; a search asks 300 ms after the last
  keystroke. Events patch the rows loaded, and the tiles' counts are read
  again at most every 10 seconds while changes arrive. **Choose all**
  chooses the devices loaded, and chosen devices stay chosen as the
  filters change and pages load.
- **Policies** can scan for updates or install them (chosen categories, or
  all, once out for some days, with the restart choice), on any schedule and target policies have,
  tags included: an install policy on a tag such as "Pilot ring" covers the
  devices tagged when it runs. A new install policy lets users postpone the
  restart three times for an hour.
- **Rules** beside it (`/update-rules`): the [update rules](#update-rules).
- Both pages update live from the event socket.

Bulk installs and scans are ordinary [jobs](automation.md): each device's
part is an update run, Succeeded when every chosen update installed, Failed
when some failed, No result when the device never reported, and Skipped when
the device has no supported update manager. A policy's channels get
`job.failed` when its install job has failures.

## Alerts

| Condition | Raised when | Resolves |
|---|---|---|
| Updates pending | Updates of a category (or any) have been pending for N days (1 to 365), by when a scan first listed them; blocked updates don't count | When none is pending that long |
| Update install failed | An install failed, partly or entirely, or never reported | By a person |
| Restart pending | The device has had to restart for N days | When a scan says it no longer has to |

An install job or policy can put each device in
[maintenance](maintenance-windows.md#maintenance-while-installing) while it
installs, so its alerts are held back through the install and its restart;
the install's own failure still alerts. A maintenance window can also let
scheduled update scans run while holding back installs.

## Permissions and audit

| Permission | Allows | Technician |
|---|---|---|
| `updates.view` | Seeing pending updates, scans, history and the fleet page; **Scan now**; scan jobs. | Yes |
| `updates.install` | Installing updates, blocked ones after a warning, and restarting for them; install jobs. | Yes |
| `updates.block` | Seeing and changing [update rules](#update-rules). Only in roles over every company. | No |
| `jobs.run_wide` | Jobs on whole companies, tags or every device. | No |
| `automation.manage` | Policies; saving an update policy also needs `updates.view` (scan) or `updates.install` (install), which it then runs with. | No |

The audit log records `update.scan` and `update.install` (with the
selection, the restart, and any blocked updates it included) against the
device, `update_rule.create`, `update_rule.update` and `update_rule.delete`, `job.start` for jobs, and
`automation_policy.*` for policies.

## Retention

Installs, the update history, are kept for a year; scans users and jobs
asked for, like jobs, for 30 days. A deleted device's status and pending list go
with it.

## API

| Route | |
|---|---|
| `GET /v1/agents/{id}/updates` | `{device_id, status, updates}`: the device's summary (below) with `scanning` (`{run_id, created_at}`) and `installing` (a run) or null, and its pending updates. |
| `POST /v1/agents/{id}/updates/scan` | 202 with the scan's run (an already pending scan's). `409 device_offline`. |
| `POST /v1/agents/{id}/updates/install` | `{update_ids, categories, reboot, reboot_delay_minutes, reboot_postpones, reboot_postpone_minutes, include_blocked}`; IDs win over categories, neither means everything. 202 with the run. `409 update_blocked` when one of the IDs is blocked and `include_blocked` isn't true; blocked updates among categories or everything are left out without it. `409 device_offline`, `409 install_running`, `400 not_scanned`, `400 unsupported`, `400 selection_unsupported`, `400 invalid_install`. |
| `GET /v1/update-runs?device_id=&kind=&limit=` | Runs, newest first (50 by default, at most 200); installs with `items`. |
| `GET /v1/update-runs/{id}` | |
| `GET /v1/updates/devices?query=&company=&tag=&platform=&status=&limit=&offset=` | `{devices, matching, totals}`: a page of enrolled devices' summaries, most security and critical updates first, then most pending, then by name; `matching`, how many devices the filters match; and `totals` (`{devices, pending, security, failed, reboot, stale, blocked}`), the counts of every device the user may see (all of them, or those in the companies their roles reach) whatever the filters. `query` is part of the name in any case, `company` an ID or `none`, `status` one of `pending`, `security` (security or critical), `failed` (the latest install failed, partly failed or never reported), `reboot`, `stale` (supported, and no scan report for three days, or never) and `blocked`. 100 a page by default, at most 200; `limit=0` for the counts alone. Unknown parameters are refused. |
| `POST /v1/jobs` | With `updates: {action: "scan"}` or `{action: "install", categories, reboot, reboot_delay_minutes, reboot_postpones, reboot_postpone_minutes}` instead of a script or file. |
| `POST/PUT /v1/automation-policies` | With `action` `update_scan` or `update_install` (`update_categories`, `reboot`, `reboot_delay_minutes`, `reboot_postpones`, `reboot_postpone_minutes`, `approval_days`, `security_approval_days`). |
| `GET/POST /v1/update-rules`, `PUT/DELETE /v1/update-rules/{id}` | `{action, match, pattern, version, note, target, company_ids, tag_ids, tag_match}`: `action` is `block` or `approve`, `match` `kb`, `package` or `update`, `target` `all`, `companies` or `tags`. `400 invalid_rule`; at most 500 rules (`409 too_many_rules`). |

A summary reads `{device_id, device_name, company_id, platform, connected,
manager, supported, can_select, scanned_at, received_at, scan_error,
reboot_pending, reboot_pending_since, pending, security, critical,
blocked, oldest_pending_at, scanning, installing, last_install}`; `pending`, `security` and `critical` leave out blocked
updates. A device's pending update also has `available_at` (since when it
has been out), `blocked` (`{rule_id, what, note}` or null) and `approved`. A run reads `{id,
device_id, device_name, kind, status, progress, progress_percent, update_ids,
categories, reboot, reboot_delay_minutes, reboot_postpones,
reboot_postpone_minutes, reboot_postponed, include_blocked, requested_by,
policy_name, job_id, error, installed, failed, held, reboot_required,
reboot_scheduled_at, reboot_error, created_at, completed_at, items}`. The event socket sends
`{"type": "device_updates", "device": …}`, `{"type": "update_run", "run": …}`
(without items) and `{"type": "updates_resync"}` to users with
`updates.view`.

## How it's built

- Wire: `crates/protocol-types/src/updates.rs`. The server sends
  `set_update_scan_schedule {schedule: {interval_hours?, last_scan?:
  {received_ms_ago, reboot_pending}}}` (on connecting with the last scan, on
  an interval change without), `scan_updates {run_id}` and `install_updates
  {install}`; the Agent sends `update_activity {run_ids}`, the scans and
  installs it still has, first on each connection and once more a minute
  later, then `update_scan {run_ids, scan}`, `update_progress` and, when a restart is
  postponed, `update_restart {run_id, restart_in_ms, postponed}` on the control
  connection, where they wait in a queue that outlives reconnects; a scan
  three connections in a row fail to send is dropped, and its run is lost.
  An install's result goes to `POST /v1/agents/{id}/update-runs/{run}/result`
  through the Agent's outbox (`agent/src/remote/outbox.rs`), which keeps it
  on disk until the server answers it with a success, and retries server
  errors and an unreachable server for up to a week. The server answers a
  result it already has with a success and changes nothing.
- Rules: `crates/protocol-types/src/update_rules.rs` matches them for both
  the server, which marks each device's stored updates blocked
  (`server/src/updates/rules.rs`), and the Agent, which gets the device's
  rules and wait as an install's `holds`.
- Agent: `agent/src/remote/updates.rs` (one operation at a time, choosing
  what to install, the restart), `restart.rs` (postponing it), `schedule.rs` (when to scan) with
  `windows.rs` (WUA COM), `macos.rs`,
  `linux.rs` and `linux/` (`apt.rs`, `rpm.rs`, `pacman.rs`, `zypper.rs`,
  `reboot.rs`),
  and `process.rs` (tools with time limits, through
  `agent/src/remote/process.rs`, which application runs use too). Restarts
  are `power::schedule_restart`, which on macOS and Linux passes the restart
  to `agent/src/remote/restart_notice.rs`: the coordinator's registry
  (`helper/coordinator.rs`) remembers it and sends each user's helper
  `ShowRestartNotice`, and the helper counts down.
- Server: `server/src/updates/` (`store.rs` for status and pending lists,
  `runs.rs` for runs and their items, `mod.rs` for the engine, reports and
  events) and `server/src/api/updates.rs`. Jobs and policies gained update
  kinds in `server/src/automation/`; the alert conditions are in
  `server/src/alerts/`.
- Tables: `device_update_status` (which also keeps each device's pending,
  security and critical counts and its oldest pending update, written with
  the pending list, and its latest install, written in the transaction that
  starts, finishes, loses or discards it, so the Updates page counts,
  filters and orders the fleet from its devices and status rows alone; a
  latest install older than the install history is left out, as the purge
  removes it), `device_pending_updates`, `seen_updates` (when each version was
  first reported), `update_rules`, `update_rule_companies`,
  `update_rule_tags`, `update_runs`, `update_run_items`; `jobs` and `automation_policies` have the install's
  categories and restart; `alert_rules` has `update_category` and `days`;
  `alerts` has `update_run_id`; `settings` has `update_scan_interval_hours`.
- Website: `dashboard/features/updates/`.

## Tests

- `cargo test -p meshrmm-server --test integration updates::`, on SQLite and PostgreSQL:
  scans, pending lists and first-seen times, scans and installs from the
  website with progress and outcomes, pacman and unsupported devices, update
  jobs and policies, the three alert conditions, lost runs, the setting and
  the schedule Agents are told (on connecting and when the interval
  changes), that the engine's pass does no work per device, and the
  Updates page's fleet: its filters, states, order, counts and pages, and
  that a page costs as many statements for any fleet. `--test query_plans`
  checks the fleet's reads use the status rows' key and read neither
  pending updates nor runs.
- `cargo test -p meshrmm-server --test integration update_rules::`: rules and
  who may change them, what they block as devices move between companies and
  tags, installing a blocked update anyway, what policies hold back and since
  when updates have been out, and postponed restarts with their windows.
- `cargo test -p meshrmm-agent updates` runs the parsers of every platform's
  tool output and the schedule's arithmetic (`updates::schedule`: on time,
  overdue, after a restart, off, changed, the jitter, and 10,000 overdue
  devices spread over the hour), the time limits with stand-ins for the
  update tools (a scan or install that never returns is given up on, the
  next runs, and none of its kind starts while it might still be running),
  Windows Update's job deadlines with stand-in jobs, and that a tool's
  children are stopped with it and never hold it up. The ignored
  `real_scan_is_plausible` tests scan the computer
  they run on (as root or SYSTEM); `real_scan_stops_at_its_deadline` checks
  Windows Update stops a search that runs out of time; `real_install_installs_the_chosen_updates`
  installs on a Linux test machine (`MESHRMM_TEST_INSTALL=ids|all`), and
  `real_install_keeps_blocked_updates_back` with the packages in
  `MESHRMM_TEST_BLOCK=name[=version],…` blocked. `updates::restart` checks
  postponing with a stand-in for the desktop, and `shows_the_restart_prompt`
  shows the window on a Linux desktop.
- `cargo test -p meshrmm-agent restart` (macOS and Linux) checks the restart
  notice: when it shows again, the time left and the restart's time and
  day it says, when it grows urgent, and that the coordinator tells every
  signed-in user's helper and one that connects before the restart, but
  not the login screen's or one that connects after it.
- `npm test` in `dashboard` covers the updates model.
