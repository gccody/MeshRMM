# Audit log export

The server keeps the [audit log](self-hosting.md#monitoring-and-logs) in its
database and can send every event to other places as well: files with a line
of JSON for each event, and syslog collectors over UDP, TCP, TLS or the local
syslog socket. A SIEM can then collect the log, and what happened stays on
record somewhere the website's administrators can't reach.

The website shows how they are doing under **Audit log**.

## Set it up

On the **Server** page, under **Audit log**, choose **Add an output**. That takes
the `server.manage` permission, and so does removing one: to keep an output out
of reach of everyone on the website, set it in the server's [configuration
file](self-hosting.md#configuration-file) instead. The website shows an output
from there and can't change it.

In the file, each output is a table under `audit_export`, with a name of your
choosing and either `file` or `syslog`. Any number may be on at once:

```toml
[audit_export.archive]
file = "/var/log/meshrmm/audit.jsonl"

[audit_export.siem]
syslog = "tls://logs.example.com:6514"
ca_file = "/etc/meshrmm/collector-ca.pem"
```

| Setting | |
|---|---|
| `file` | The absolute path of a file. Its directory must exist. |
| `syslog` | `udp://host:port` or `tcp://host:port` (port 514 unless given), `tls://host:port` (6514), or a local socket such as `unix:///dev/log`. |
| `framing` | How messages are told apart over TCP and TLS: `octet_counting` (the default; RFC 5425 and RFC 6587) or `newline`, for collectors that read lines. rsyslog and syslog-ng take both. |
| `ca_file` | A PEM file of the certificates that may vouch for a TLS collector's. Without it, the operating system's trusted roots. |
| `certificate`, `private_key` | PEM files of a client certificate and its key, for a TLS collector that asks for one. |

A name has up to 64 lowercase letters, digits, `-` and `_`. Environment
variables work as for every setting: `MESHRMM_AUDIT_EXPORT__SIEM__SYSLOG`.
`meshrmm-server check-config` reads the certificates and says where events
will go. Restart the server to apply a change to the file; it reads renewed certificate
files by itself.

An output starts with the whole log, from the server's first event. Its
progress is saved in the database under its name, so changing its address
goes on where it was, taking it out and putting it back later sends what
happened between, and a new name starts from the beginning.

## Delivery

The server delivers from the database, not from memory. Nothing an output
does slows down or fails the action being recorded, and an output that is
down holds up no other. It is tried again after 1 second, then 2, up to every
minute, and gets everything it missed, in order, however long it was away and
whether or not the server restarted meanwhile. Events reach a working output
within a second or two.

The audit log is never purged, so events wait as long as it takes.

**Delivery is at least once.** An event may come twice, after an output or
the server failed between taking events and saving that they arrived. Repeats
carry the same `id`; keep the first and drop the rest. A repeat is always of
the most recent batch, at most 500 events.

What counts as delivered:

- **File:** the lines are on the disk, in the file the path names then.
- **TCP and TLS:** syslog has no acknowledgements, so each batch of up to 500
  events gets a connection of its own. The server ends its side after the
  last message, and the batch counts once the collector has closed the
  connection normally, which it does after reading everything. If the
  collector resets the connection, or doesn't close it within 30 seconds,
  the batch is sent again. A load balancer or relay in between answers for
  itself, not for the collector behind it.
- **Local socket:** the socket took the messages. What the syslog service
  then does with them, rate limits included, is up to it.
- **UDP:** the messages were sent. Only a computer that answers that nothing
  listens on the port is noticed, so **UDP loses events silently** when the
  network or the collector drops them. Use it only where nothing better is
  offered, and watch for gaps in `sequence`.

`sequence` counts events from 1 without gaps, so a missing number is a
missing event. Two things reuse numbers, with new `id`s: restoring a backup
(the events since the backup are gone from the server, though the outputs
still have them, and new ones take their numbers), and a power failure that
costs the database its last moments.

## Health

The **Audit** page shows each output's state, how many events wait for it,
when it last took some and, while it fails, since when and why. So does
`GET /v1/audit/exports`, for users and [API tokens](api.md) with
`audit.view`:

```json
{"outputs": [{"name": "siem", "destination": "tls://logs.example.com:6514",
  "pending": 12, "last_delivered_at": 1798761600123,
  "failing_since": 1798761660456, "error": "could not connect: Connection refused (os error 111)"}]}
```

`failing_since` and `error` are `null` while deliveries succeed. The server
logs when an output starts failing, once an hour while it stays that way, and
when it works again. One that fails on and off is logged at most every 10
minutes.

## Events

Every output sends the same JSON object, whose fields are those of
`GET /v1/audit` after two more, `sequence` and `time`:

```json
{"sequence":42,"time":"2027-01-01T00:00:00.123Z","id":"019b7646-…","actor_user_id":"…","actor_label":"alice@example.com","action":"user.create","target_type":"user","target_id":"…","metadata":{"email":"bob@example.com"},"ip":"203.0.113.9","api_token":null,"created_at":1798761600123}
```

Events come in the order they were committed. Two that happened at the same
moment may differ by a few milliseconds from the order of their `time`.

The log holds no passwords, tokens, keys or invitation links: it records that
one was made, changed or revealed, never what it is, and secret script
parameters and custom fields appear as `********`. It does hold what people
typed elsewhere, such as names, paths, reasons, plain script parameters and
installers' arguments, besides email and IP addresses, so give the outputs
the protection the audit page has. Over UDP and TCP anyone on the network
path can read and change them.

### Files

A new file is readable by the server's user only (mode `0600`). An existing
one keeps its owner and mode, so to let a log shipper read it, create it with
the mode you want or have logrotate do so. The systemd unit makes
`/var/log/meshrmm` for the server; elsewhere, allow writing with a
`ReadWritePaths=` line (see the unit). In Docker, put the file on a volume.

Each line is a whole event. If the server is killed or the disk fills in the
middle of a line, the server removes the piece before it writes the line
again. It can't on a file set append-only (`chattr +a`): there it ends the
piece with a newline, and a reader skips the one line that isn't JSON.

The server opens the file by its path for each batch, so logrotate needs no
signal or `postrotate` script:

```
/var/log/meshrmm/audit.jsonl {
    weekly
    rotate 52
    compress
    missingok
    notifempty
    create 0640 meshrmm adm
}
```

If the file is replaced while the server writes to it, it writes the batch
again to the new one, so an event may be in both but is never only in a file
being compressed. Don't use `copytruncate`, which loses what is written
between its copy and its truncation.

### Syslog

Over UDP, TCP and TLS messages are in RFC 5424 format:

```
<110>1 2027-01-01T00:00:00.123Z rmm.example.com meshrmm-audit - user.create [meta sequenceId="42"] {"sequence":42,…}
```

- The priority is facility 13 (log audit), severity 6 (informational).
- The host name is `public_url`'s, the application `meshrmm-audit`, and the
  message ID the event's action.
- The message is the event's JSON in ASCII, other characters escaped as
  `\uXXXX`.

The local socket gets the format of the system's own programs,
`<110>meshrmm-audit: {…}`, to which the syslog service adds the time and host.
journald, which listens there on most distributions, shows them with
`journalctl -t meshrmm-audit`.

An event that doesn't fit a datagram (65,000 bytes) goes over UDP or the
local socket with `"metadata":{"omitted":"too large for a datagram"}`.
Collectors have limits of their own, over TCP and TLS too: rsyslog cuts
messages at 8 KiB unless `global(maxMessageSize="1m")` comes first in its
configuration.

TLS is 1.2 or 1.3, and the collector's certificate must be valid for the host
in `syslog`.

An rsyslog collector that takes TLS and writes the events' JSON to a file. It
needs rsyslog's OpenSSL driver (the `rsyslog-openssl` package on Debian and
Ubuntu), and on Ubuntu, AppArmor lets rsyslog read certificates only below
`/etc/rsyslog.d`:

```
global(maxMessageSize="1m"
  defaultNetstreamDriverCAFile="/etc/rsyslog.d/tls/ca.pem"
  defaultNetstreamDriverCertFile="/etc/rsyslog.d/tls/collector.pem"
  defaultNetstreamDriverKeyFile="/etc/rsyslog.d/tls/collector.key")
module(load="imtcp")
input(type="imtcp" port="6514" ruleset="meshrmm" streamDriver.name="ossl"
  streamDriver.mode="1" streamDriver.authMode="anon")
template(name="json" type="string" string="%msg:R,ERE,1,DFLT:(\\{.*)--end%\n")
ruleset(name="meshrmm") {
  if $programname == "meshrmm-audit" then
    action(type="omfile" file="/var/log/meshrmm-audit.jsonl" template="json")
}
```

## Where it is

Server: `server/src/audit_export/` (`mod` numbers events and runs the
outputs, `file` and `syslog` deliver), `server/src/api/audit_log.rs`. Website:
`dashboard/features/audit/`. Table: `audit_exports`, and
`audit_events.sequence`.

Events are numbered by one task once they are committed, instead of being
followed by ID or time, because transactions don't commit in the order of
their events' IDs and a position among those would skip late ones.

## Tests

- `cargo test -p meshrmm-server --lib audit_export` covers the message
  format, framing and the file: modes, interrupted lines and rotation.
- `cargo test -p meshrmm-server --test integration audit_export::` runs
  outages, restarts, late commits, collectors that hang up early, TLS with
  and without the right certificates, datagrams, and the health route.
