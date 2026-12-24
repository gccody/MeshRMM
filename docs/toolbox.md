# Toolbox

The toolbox keeps the scripts and files a technician uses on devices.
Scripts are written and edited on the website's **Toolbox** page. They run on
a device from the website, or from the viewer's toolbox while connected, and
on many devices at once as a [job](automation.md). Library files are uploaded
on the same page; the viewer's toolbox sends them to the connected device,
and a job sends them to many.

Each script and file is private to the user who added it, or shared with
everyone. Users with `scripts.run` keep their own private scripts and run
those and the shared ones; `files.deliver` does the same for files. Sharing an
item, and changing or deleting a shared one, needs `scripts.manage_shared` (or
`files.manage_shared`). A private item stays private, even from
administrators.

## Scripts

A script has a name, an optional folder and description, an interpreter
(PowerShell or Command Prompt for Windows; Shell for Macs, which run it with zsh, and Linux, which run it with bash), a timeout from 10 to 3600 seconds (300 by
default), and its source, up to 128 KiB. Folders are names separated by `/`,
up to eight levels deep, so `Maintenance/Disk` nests `Disk` in `Maintenance`.

Each run chooses the account:

- **Signed-in user** runs the script as the user signed in to the console, or
  to an active Remote Desktop session when nobody is at the console. It runs
  with their limited (unelevated) token and environment, on their desktop.
  When nobody is signed in, it runs as SYSTEM instead, and the result says so:
  `NT AUTHORITY\SYSTEM (nobody was signed in)`.
- **SYSTEM** runs it as the Agent's LocalSystem account in Session 0.

On a Mac, the signed-in user is the one at the console, and the script runs
in their login session with their home folder as its working folder; the
system account is root, with `/` as the working folder. Linux works the same
way, with the user of the console's graphical session (logind's active session
on `seat0`), their groups and their session bus; on a server nobody is signed
in, so scripts run as root. The server refuses to run a script on a device
without its interpreter, and the website and the viewer offer each device
only the scripts it can run.

The script's input is empty, so a prompt for input ends or fails instead of
waiting. When the timeout passes, the Agent stops the script and everything it
started, and reports **Timed out** with the output so far. Programs a script
starts in the background keep running after the script exits normally.

The result records the account the script ran as, its exit code, and its
standard output and error, up to 512 KiB each. Both interpreters are asked to
write UTF-8: PowerShell through `[Console]::OutputEncoding`, Command Prompt
through `chcp 65001`. Output a program writes in the OEM code page is decoded
as such. A run the device never reports on, for example because it went
offline or restarted, shows **No result** two minutes after its timeout; the
alert engine then stores it as `lost`, and a report arriving later is
refused. Failed, timed-out and lost runs can raise
[alerts](alerts.md#rules).

### Running a script

- **Website:** choose **Scripts** on a device's tile on the Devices page.
  Pick the script and the account. The dialog follows the run and shows its
  output when it finishes. **Run** on a script in the Toolbox, **Run on
  devices** at the top of it, and **Run script** for the devices ticked on
  the Devices page start a [job](automation.md) instead, on one or many
  devices, whole companies or every device. **Run history** lists the last 50
  runs started on one device (a job's runs are on its page); users see their
  own, and users with `audit.view` see everyone's. Runs and their output are
  kept for 30 days.
- **Viewer:** open the toolbar's toolbox button (beside Files), choose a script
  in its folder, then **As the signed-in user** or **As SYSTEM**. While it
  runs, the button is highlighted and its tooltip says so. When it finishes, a
  window opens with the outcome and output, which can be selected and copied.
  Runs from the viewer also appear in the website's run history.

A script reads the device's [custom fields](custom-fields.md) that
scripts may read as `MESHRMM_FIELD_<KEY>` variables, and sets the ones
they may write with `meshrmm-agent field set <key> <value>`, recorded as
its run's change.

Every run also gets `MESHRMM_DEVICE_ID` (the device's ID in MeshRMM),
`MESHRMM_DEVICE_NAME` and, when the device belongs to one,
`MESHRMM_COMPANY_NAME`. [Script checks](monitors.md) don't: their result
must depend on the device alone.

### Parameters

A script can ask for up to 20 values each time it runs. The script editor's
**Parameters** section declares each one:

- a **name**: a lowercase letter, then up to 63 lowercase letters, digits and
  underscores. The script reads it as `MESHRMM_PARAM_<NAME>`, so `days` is
  `$env:MESHRMM_PARAM_DAYS` in PowerShell, `%MESHRMM_PARAM_DAYS%` in Command
  Prompt and `"$MESHRMM_PARAM_DAYS"` in a shell;
- an optional **label** (up to 80 characters) and **description**, which the
  forms show;
- its **type**:

  | Type | Value |
  | --- | --- |
  | Text | Any one line. |
  | Number | Digits with an optional sign and decimal point, such as `30`, `-1` or `2.5`. |
  | Yes or no | `true` or `false`. |
  | Choice | One of up to 50 options, up to 120 characters each. |
  | Secret | Any one line, never stored with the script or in saved automation. |

- an optional **default**, used when a run gives no value (secrets have
  none), and whether it is **required**.

A value is at most 1,024 bytes, leading and trailing spaces are dropped,
and an empty value counts as none. A
parameter that gets no value and has no default has no variable, so a script
can tell an unset value from an empty one.

**Run script**, a [job](automation.md), a
[policy](automation.md#policies), a [script check](monitors.md) and
[self-healing](monitors.md#self-healing) ask for the values, with the
defaults filled in. The server checks them against the parameters when the
run starts, fills in the defaults, and refuses a run that gives a parameter
the script doesn't have, a value that doesn't suit its type, or no value for
a required one (`400 invalid_parameters`). The viewer's toolbox can't ask, so
it lists only scripts whose required parameters all have defaults.

Secrets are for values a technician types for one run or job, such as a
password for a domain join. The Agent replaces each secret value of four
characters or more with `********` in the run's output and error before it
reports them, and the audit log records secret values as `********`. A job
keeps its values, encrypted with the server's instance key, until its runs
have started. Policies and alert rules run on their own long after they are
saved, so they keep no secrets, and the website won't save one for a script
with a required secret. Have such a script read a secret
[custom field](custom-fields.md) instead.

A policy or rule saves its values and the server checks them again every time
it runs, so a value that no longer suits the script shows as the policy's or
rule's problem instead of running. Changing the parameters of a shared script
that a policy or rule gives values that would then break is refused
(`409 script_in_use`) and names them; change those first.

## Files

Library files are uploaded from the browser into a folder, private or shared,
up to `toolbox.max_file_bytes` each (95 MiB by default; `GET /v1/toolbox`
reports it). A file's name must be one Windows allows. The browser computes
each file's SHA-256, the server refuses an upload whose content does not
match, and the Agent checks it again before saving. Files can be renamed,
moved to another folder, shared or unshared, downloaded, and deleted. Their
content cannot change; upload a new file instead.

The website sends a file to devices as a [job](automation.md): **Send** on a
file in the Toolbox, or **Send file** for the devices ticked on the Devices
page, choosing the signed-in user's folder or Public Documents. One device's
delivery is `POST /v1/agents/{id}/file-deliveries`. In the viewer, the
toolbox's **Send a file to Documents** section lists the library by folder.
Choosing a file sends it to the connected device:

- Viewing a user's session: the signed-in user's
  `Documents\MeshRMM Transferred Files`, where the viewer's own file transfers
  go.
- On the background desktop: `C:\Users\Public\Documents\MeshRMM Transferred
  Files`. The desktop runs as SYSTEM, which has no Documents of its own.
- With nobody signed in: Public Documents too.

On a Mac, the user's file goes to `~/Documents/MeshRMM Transferred Files`,
written as the user, and the background or nobody-signed-in file goes to
`/Users/Shared/MeshRMM Transferred Files`, which the Agent uses only while
it owns that folder. Linux does the same with `/srv/MeshRMM Transferred Files`
in place of the shared folder.

A file with the same name gets a number, as in `setup (2).exe`. The toolbar
tooltip and the toolbox menu show where the file was saved; a failure opens an
error message.

## Data path

```text
Website (session cookie) ─┐                 ┌─ Viewer (session client token)
  /v1/toolbox/...         │                 │  /v1/remote/sessions/{id}/toolbox
  /v1/agents/{id}/script-runs               │  /v1/remote/sessions/{id}/script-runs
  /v1/agents/{id}/file-deliveries           │  /v1/remote/sessions/{id}/file-deliveries
                          ▼                 ▼
                        server ── database: toolbox_scripts, toolbox_files,
                          │                 script_runs, file_deliveries
                          │       data_dir: toolbox/{file_id}
                          ▼
            Agent control connection ──WebSocket──▶ Agent coordinator (Session 0)
                                                   run_script / deliver_file
                                                     own thread per job
            Agent ──HTTPS (Agent credential)──▶ server
              GET  /v1/agents/{id}/file-deliveries/{delivery}/content
              POST /v1/agents/{id}/script-runs/{run}/result
              POST /v1/agents/{id}/file-deliveries/{delivery}/result
```

Nothing crosses the WebRTC session, so the toolbox works on the background
desktop and with nobody signed in, where the viewer's own file transfers
cannot. The viewer's toolbox acts for the user who started the session: the
session record keeps their user ID, and the server checks the viewer's client
token before serving that user's toolbox with their current permissions. A run or delivery starts only on an
undeleted, connected device; an offline device fails it at once.

Uploads are written to a hidden partial file in `toolbox/`, checked, flushed
and renamed into place, so a file is never visible half-written. Deleting a
file removes its row first, then its content. The maintenance task removes
partial files a stopped server left behind.

On the Agent:

- Script files live in a new folder under
  `%ProgramData%\MeshRMM\Agent\scripts\{run_id}` that only SYSTEM and
  administrators can change. A script that runs as the user can read and
  execute its folder but not change it. The folder is deleted after the run,
  or when the Agent next starts if a restart cut the run off.
- Downloads are staged in `%ProgramData%\MeshRMM\Agent\deliveries` and checked
  against their size and SHA-256 before they are saved. While a user is signed
  in, the Agent creates the transfer folder and the file with their token, so
  the user owns them and a folder they control cannot redirect a SYSTEM write.
  The Agent never writes through a transfer folder that is a link or junction,
  and removes a file whose final path shows the folder was swapped for one
  while it was being saved.
- On a Mac, a script is written to a new folder in the temporary folder that
  only the account it runs as can read, and zsh runs it in its own process
  group, which a timeout stops as a whole. Downloads are staged in the
  Agent's root-only support folder. Linux does the same with bash, keeping
  root's scripts in `/var/lib/meshrmm-agent/scripts`.
- An Agent runs at most 8 scripts and 4 downloads at once and refuses more.
- The Agent writes each result to its private `results` folder, beside its
  configuration, before it first sends it, and removes it once the server
  answers with a success; it reads the folder again when it starts. Server
  errors (5xx, 401, 408, 429) and an unreachable server are retried, a
  little later each time up to 10 minutes apart and at once when the control
  connection comes back, for up to a week; any other refusal is final. It
  keeps at most 1,000 results and 64 MiB, dropping the oldest. The server
  answers a result it already has with a success and changes nothing, and
  one for a run it already counted as lost replaces that.

Every script change, upload, run and delivery is recorded in the audit log (`toolbox.script_*`, `toolbox.file_*`, `script.run`,
`file.deliver`); a job is recorded once, as `job.start`. The scheduled
maintenance task deletes runs, deliveries and jobs older than 30 days.

A shared script that an [automation policy](automation.md#policies) or an
[alert rule](monitors.md#whose-access-it-runs-with) runs, as a script check
or to heal its alerts, can't be deleted or unshared until the policy or rule
changes or is deleted. A shared file that the
[application library](application-deployment.md#custom-installers) installs
with can't be deleted or unshared either (`409 file_in_use`). A rule's
self-healing runs are ordinary runs with the source `remediation`, recorded
on the alert as well.

## Setup

Nothing to set up: the server creates `toolbox/` in its data directory. Back
it up with the database; a file whose content is lost can't be downloaded or
delivered. Behind a proxy that limits request bodies, keep
`toolbox.max_file_bytes` under its limit.

## Tests

- `cargo test -p meshrmm-protocol-types`, `-p meshrmm-agent` and
  `-p meshrmm-remote` cover validation, the run and delivery helpers, the
  toolbox menu and the output report.
- `cargo test -p meshrmm-server --test integration toolbox::` runs on SQLite and PostgreSQL:
  private and shared items and who may change them, checked uploads,
  downloads, runs and deliveries through a connected Agent, Agent reports,
  and lost runs and deliveries.
- `npm test` in `dashboard` covers the toolbox's form rules and labels.
