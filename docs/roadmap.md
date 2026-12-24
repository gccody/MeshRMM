# Roadmap

What MeshRMM builds before 1.0, in the order to build it. Decided on
2026-12-21 from the [competitor research](competitor-research.md), which
says what each item is, what other products do, and where MeshRMM stands
today. Strike an item through once it ships.

## Why these

Each release must migrate the database of the one before it
([upgrades](self-hosting.md#upgrades)). That was to start with 1.0.0, and
started with 0.8.1 instead. So 1.0 waits for two kinds of work:

- what a real fleet needs to run safely;
- what reshapes permissions, the database or what a result means, which is
  cheaper before migrations are promised.

Everything else in the competitor research comes after 1.0.

## Before 1.0

1. ~~**Scheduled server backups**
   ([Q5](competitor-research.md#q5-smaller-items)): encrypted backups of the
   database and instance key on a schedule, with retention, a last-backup
   status and a `restore` command. First, because every upgrade from 1.0 on
   starts with a backup, and today it is done by hand.~~ Done: see
   [backups](self-hosting.md#backups).
2. ~~**Session permissions**
   ([Q3](competitor-research.md#q3-view-only-clipboard-and-file-direction-permissions)):
   view-only versus control, and clipboard and file transfer per direction,
   enforced by the Agent. Before Quick Support and Request help, whose
   sessions must honour them.~~ Done: see [what a session may
   do](remote-sessions.md#what-a-session-may-do).
3. ~~**Patch exclusions and restart postponement**
   ([Q5](competitor-research.md#q5-smaller-items)): a blocklist of updates
   per company or tag, approval after N days, and letting the user postpone
   a restart a set number of times. Without them a scheduled patch policy
   can't hold back a bad update.~~ Done:
   [update rules](patch-management.md#update-rules).
4. ~~**Script check severity**
   ([Q5](competitor-research.md#q5-smaller-items)): exit codes mapped to
   info, warning or critical, instead of any non-zero exit failing.~~ Done:
   see [script check exit codes](monitors.md#script-check-exit-codes). The
   chart of each check's value can wait until after 1.0.
5. ~~**Audit log export** ([Q5](competitor-research.md#q5-smaller-items)): to
   syslog or a JSON-lines file, besides the API.~~ Done: see
   [audit log export](audit-log-export.md).
6. ~~**Latency breakdown**
   ([Q4](competitor-research.md#q4-latency-breakdown-in-the-diagnostics-overlay)):
   round trip, decode, queue wait, present time and capture-to-present in
   the diagnostics overlay, to measure and tune video before the release.~~
   Done; see [latency](video.md#latency).
7. ~~**Request help in the tray**
   ([B4](competitor-research.md#b4-request-help-and-self-service-in-the-tray-menu)):
   help requests into a queue technicians claim, approved scripts and apps
   the user can run, and the device's name and IP.~~ Done: see
   [request help and self-service](request-help.md).
8. ~~**Quick Support without enrollment**
   ([B3](competitor-research.md#b3-quick-support-without-enrollment)): a
   portable signed build that joins by code or link. Last because it is the
   largest; if 1.0 slips, this is the item that moves to 1.1.~~ Done: see
   [Quick Support](quick-support.md).
