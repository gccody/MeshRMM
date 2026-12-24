# Request help and self-service

Whoever sits at a managed device can ask for help from MeshRMM's icon, and
run the scripts and installs an administrator approved for them. A
technician claims the request on the website and connects without the user
being asked a second time.

- [The tray](#the-tray)
- [Requests for help](#requests-for-help)
- [Connecting from a request](#connecting-from-a-request)
- [Self-service](#self-service)
- [Permissions and audit](#permissions-and-audit)
- [Threat model](#threat-model)
- [API](#api)
- [Limits](#limits)

## The tray

| | Where users find it |
| --- | --- |
| Windows | The icon in the notification area: right-click it, or click it outside a session. |
| macOS | The menu bar item. During a session a click opens the chat and a right-click (or Control-click) the menu. |
| Linux | The tray icon's menu, where the desktop shows StatusNotifierItems (KDE Plasma, Ubuntu's GNOME). Also the **MeshRMM support** application in the applications list, the only way in on stock GNOME. |

The menu has **Request help…**, **Self-service**, the links you set, and the
device's name and IP address to read out on the phone. During a session it
also has **Chat…**.

**Configure → Tray and self-service** says what it shows: for every company,
and for a company with settings of its own, which replace the default as a
whole.

- **Request help**, and whether it offers a **screenshot**.
- **The device's name and address.**
- **Links**, up to 10: `https://`, `http://`, `mailto:` and `tel:` addresses
  only. They open as the user.
- The **notification channels** ([alerts](alerts.md#notification-channels))
  that hear of new requests in those companies: email, webhook and the rest.

By default the first two are on, and no channel is told.

Changes reach online devices within a second or so, and others when they
connect. A device keeps its last menu, so it can ask for help while offline.

## Requests for help

The user writes what they need, up to 2,000 characters. If screenshots are
on, they see the picture of their screen that would go with it and can leave
it out. The picture is of what was on the screen before the window opened.

The Agent keeps the request on disk before it says so, and sends it when it
reaches the server: a request survives the device being offline or
restarting. After 7 days without reaching the server it is given up. The
user has one request at a time, and is told when it was received, claimed,
put back and closed. The menu shows where it stands and can cancel it.

On the website, **Help requests** lists the ones waiting, the longest first,
and those claimed. The sidebar counts the ones waiting. A technician can:

- **Claim** one: it's theirs, and the user is told by whom.
- **Put it back** in the queue, theirs or a colleague's.
- **Close** it. The user is told.

Closing, putting back or cancelling a request ends the remote session that
was started from it. Requests are kept for a year.

### Screenshots

A screenshot is a JPEG of at most 1 MiB. The server keeps it encrypted with
the [instance key](self-hosting.md#backups), bound to its request, and
deletes it 7 days after the request ends and 30 days after it came at the
latest. It keeps the 20 newest of each device: another one takes the place of
the oldest, whose request stays without it. It loads only when a technician with `help_requests.screenshots`
asks to see it, and each look is in the audit log. Notifications never carry
it.

On the device, a request that waits for the server, with its screenshot, is
in the Agent's data folder, which only administrators (SYSTEM or root) can
read. It is deleted once the server has it.

## Connecting from a request

The technician who claimed a request connects from it, with the MeshRMM
Remote app or in a browser tab, and the device doesn't show the
[approval prompt](maintenance-controls.md#connection-approval): asking for
help was the approval, and the window says so before the user sends it. The
server and the Agent each check that:

- the request is this device's and not closed or cancelled (the server also
  checks that this technician claimed it);
- it was asked less than 8 hours ago;
- the user who asked is still in the same sign-in as when they asked. After
  they sign out or the computer restarts, the request no longer stands for
  approval;
- the session doesn't start on the background desktop.

If one doesn't hold, the device follows its normal approval policy, so with
prompts on, the user is asked. Everything else is as in any session: it needs
`sessions.connect`, and may do [what the technician's roles
allow](remote-sessions.md#what-a-session-may-do), except that it never shows
the background desktop. The user always sees
the session's banner and the notice that someone connected, even where the
company turned them off.

A request approves only the desktop of the user who asked. With prompts on,
[everyone else is asked](maintenance-controls.md#each-desktops-own-user-is-asked)
before the technician sees theirs, and so is the user who asked once their
request no longer stands for approval.

Users in Remote Desktop and xrdp sessions can ask for help too. With prompts
on, the session then starts on their desktop, without a prompt. With prompts
off, it starts at the console, and the technician chooses the user's session in
the viewer's session menu.

## Self-service

An administrator offers a user a **script** from the shared
[toolbox](toolbox.md) or an **application** from the
[library](application-deployment.md), under **Configure → Tray and
self-service**. An item has the name and description users see, and is for
every device, those of chosen companies, or those with chosen tags. Devices
that can't run it, on another operating system, don't show it.

- A script runs **as the user who asked**, or **as the system account**
  (SYSTEM or root). It never falls back from one to the other: if the user is
  no longer signed in, it fails.
- An application is installed by the Agent for the whole device, as from the
  website.
- A script's parameters get their values in the item. Users neither see nor
  change them. A script that needs a secret parameter can't be offered; have
  it read a secret [custom field](custom-fields.md) instead.

The user confirms, and is told whether it worked. They don't see the
script's output, which may hold what isn't meant for them: it is in the
device's run history and the toolbox's **Recent runs**, with the user's name.

An item runs with the access of **whoever saved it last**, like a policy. It
needs `tray.manage`, and `scripts.run` or `applications.deploy`, in every
company. Once its owner loses one of them, no device is offered the item, and
the page says why. Turning an item off and changing nothing else needs only
`tray.manage`, and leaves its owner as they were.

**Before offering a script as the system account**, read it as an attacker
would. Whoever can run it can run it at any moment, with whatever is in
their own files, and as often as the limits allow. Don't let it read, run or
write anything in a folder users can change (their profile, `%PUBLIC%`,
`C:\Temp`, `/tmp`), or start a window they can use. Remember that whoever may
change the shared script changes what users run.

## Permissions and audit

| Permission | Reach | Allows |
| --- | --- | --- |
| `help_requests.view` | Company | See requests, without their screenshots. |
| `help_requests.respond` | Company | Claim, put back and close them. Connecting also needs `sessions.connect`. |
| `help_requests.screenshots` | Company | See their screenshots. |
| `tray.manage` | Instance | Change what trays show and the self-service items. |

The Technician role has the first three. A request out of reach doesn't
exist for a user: `404`, and no event.

The audit log records `help_request.create` and `.cancel` (by the device's
user, written `PC\ada on RECEPTION-PC`), `.claim`, `.release`, `.close` and
`.screenshot_view`; `tray_settings.update` and `.delete`; and
`self_service_item.create`, `.update` and `.delete`. A self-service run is
a `script.run` or an application run, by the device's user, with the item,
the user's account and SID or user ID, and the item's owner. A session's
events name the help request.

## Threat model

**Who is untrusted.** A user of the device, and any program running as them:
it can do whatever the menu can, without the menu. The tray, the Support
application and their windows run as the user, and decide nothing.

**What the user can reach.** On Windows, a named pipe
(`\\.\pipe\ProtectedPrefix\Administrators\MeshRMM\Agent\Tray`) the SYSTEM
worker owns. Only interactive users may open it, nobody over the network, and
only administrators and services can create a pipe under that prefix, so no
program can pose as it. On macOS and Linux, the socket of the Agent's own
helper in the user's session, which the root coordinator started and handed
to it; a program that takes the helper over gets no more than the helper
has.

**What they can say** is one of three things: *ask for help* (a text and a
JPEG), *take my request back*, and *run the item with this ID*.

| Attack | What stops it |
| --- | --- |
| Run something that isn't approved, or with other arguments | An item is an ID and nothing else; there is nowhere to put a script, parameter or account. The Agent refuses IDs that aren't in this device's menu. The server checks again that the item is enabled, covers this device now, and that its owner may still run it, then builds the run itself. |
| Act as another user | The Agent takes the user from the operating system: the pipe client's token, or the session logind or launchd started the helper for. A message has no field for it. |
| See, cancel or change another user's request | *Take back* names no request: it means the one of the account asking. The Agent sends a tray only its own user's requests, and no tray a screenshot. |
| Use someone else's request to get a session approved | Approval is bound to the account and the sign-in that asked, and covers only that user's desktop. See [above](#connecting-from-a-request). |
| Get SYSTEM or root | The user can only start what an administrator made to run so. Nothing they send reaches it. What that script does with files users can change is the script's own weakness: see [Self-service](#self-service). |
| Read secrets | Parameter values, output and who offers an item never reach the user's session: a tray gets names, descriptions, links and texts. |
| Flood | Per user on the Agent: 1 open request, 5 an hour, 1 running item, 10 in 10 minutes, 8 trays, and bounded queues that drop the rest. Per device on the server: 20 requests an hour, 20 screenshots kept, 30 runs in 10 minutes. |
| Send a file that isn't a picture | The Agent and the server take only what starts as a JPEG, up to 1 MiB. The website shows it as `image/jpeg` with `nosniff`, and it is never stored where it would run. |
| Make the technician's page run something | The text is shown as text, on the website and in notifications. |
| Start a program through a link | Links are the administrator's, and only web, mail and phone addresses with no character a shell reads, checked by the server, the Agent and the tray. |

**What remains.**

- A program running as the user can ask for help in their name, and the
  technician who claims that request then connects without a prompt. The same
  program could click **Accept** in the prompt. It gains no access by it: the
  session is the technician's.
- It can also start the items offered to that user, without their
  confirmation.
- An administrator of the device can read what the Agent keeps, and pose as
  any of its users to the Agent.
- A stolen device credential can post requests and run its device's items as
  any user name. It can't reach another device's.
- Users who share one account share its request.

## API

`GET /v1/help-requests?ended=&device_id=` lists requests, the newest first and
at most 200. `GET /v1/help-requests/{id}` is one; `POST …/claim`, `…/release`
and `…/close` change it, and `GET …/screenshot` is its JPEG. To connect from
one, `POST /v1/remote/handoffs` takes `help_request_id`; it answers `409
help_request_unavailable` when the caller hasn't claimed it or it no longer
stands for approval.

`GET` and `PUT /v1/tray/settings` are the default; `PUT` and `DELETE
/v1/tray/settings/{company_id}` a company's own. `GET` and `POST
/v1/tray/items`, and `PUT` and `DELETE /v1/tray/items/{id}`, are the
self-service items.

`/v1/events` sends `help_request` with each request that comes or changes,
and `help_requests_resync` when some were missed.

## Limits

- The Agent needs a signed-in user to show anything: there is no asking for
  help from the login screen.
- On macOS a screenshot needs the Agent's Screen Recording permission, as
  sessions do. Without it the request goes without a picture.
- A device shows at most 50 self-service items.
- Users can't write more to a request after sending it: the technician
  connects, or chats once connected.
