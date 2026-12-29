# Running a MeshRMM server

A MeshRMM server is one program, `meshrmm-server`, that serves everything a
company needs: the website, the API, the Agents' and viewers' connections,
STUN/TURN for remote sessions, and the Agent and viewer downloads and updates.
It runs on Linux (x86_64 or arm64) and calls no hosted service. One server
serves one company.

This guide covers installing it with Docker or from the release tarball,
choosing how it gets its TLS certificate, opening its ports, backing it up,
and upgrading it.

## What you need

- A Linux machine or VM. One or two CPU cores and 1 GB of memory are enough
  for a few hundred devices. Remote sessions' video goes directly between the
  viewer and the Agent unless it has to be relayed through TURN, which uses
  the server's bandwidth.
- A DNS name for the server, for example `rmm.example.com`, with an **A
  record** to the server's public IPv4 address. Agents and viewers use TURN
  over IPv4 only.
- A database: SQLite (a file the server creates, the default) or
  PostgreSQL 14 or newer. SQLite is enough for one server; choose PostgreSQL
  if you already run and back it up.
- A certificate. The server can get one from Let's Encrypt itself, use one
  you provide, or sit behind a reverse proxy that handles HTTPS. See
  [TLS](#tls). Agents and viewers require **TLS 1.3**.

The server needs no configuration to start. You set it up in the browser: the
[first run](#first-run) creates your account, and the website's **Server** page
has the rest, from its address and certificate to backups and code signing.

## Ports

| Port | Protocol | Used for | Open to |
|---|---|---|---|
| 443 (`http.listen`) | TCP | The website, API, WebSockets, downloads, the Let's Encrypt challenge, and TURN over TLS for the browser viewer | Users, Agents and viewers |
| 3478 (`turn.listen`) | UDP | STUN and TURN | Agents and viewers |
| 23000–24023 (`turn.relay_port_min`–`max`) | UDP | TURN relays | Agents and viewers |

A new server that can't have port 443, because another program such as a
reverse proxy uses it, takes the first free port from 8443 to 8452 and names
it in the setup link. It keeps that port until you choose another under
**Listening address** on the Server page. Without a reverse proxy, forward port
443 of the public address to it: Let's Encrypt's challenge always arrives on
port 443. TURN's UDP ports can't go through the proxy: they must reach the
server directly.

The UDP ports make relayed sessions fast, but a session still connects
without them: a peer that can't reach UDP 3478 relays through port 443
instead (see [TURN](#turn)). The browser viewer does too when the server
handles HTTPS itself, in `acme` or `files` mode. Behind a reverse proxy it
can't, so without the UDP ports it connects only when it can reach the
device directly.

With `ufw`, for example:

```sh
sudo ufw allow 443/tcp
sudo ufw allow 3478/udp
sudo ufw allow 23000:24023/udp
```

Every remote session holds two relay ports, relayed or not, so the default
range of 1,024 ports serves 512 sessions at once. See [sizing the relay
ports](#sizing-the-relay-ports) to change it, and open the same range in your
firewall.

## Install with Docker

The image is `ghcr.io/gccody/meshrmm-server:<version>` (and `:latest`) for
`linux/amd64` and `linux/arm64`. It has the server, the website, and the
release's Agent and viewer builds, and needs no settings to start:

```sh
docker run -d --name meshrmm --restart unless-stopped \
  --network host --user 0:0 \
  -v meshrmm-data:/var/lib/meshrmm \
  ghcr.io/gccody/meshrmm-server:latest
docker logs meshrmm 2>&1 | grep setup   # the first-run setup link
```

Or with Docker Compose:

```yaml
services:
  meshrmm:
    image: ghcr.io/gccody/meshrmm-server:latest
    restart: unless-stopped
    network_mode: host
    user: "0:0"
    volumes:
      - meshrmm-data:/var/lib/meshrmm
volumes:
  meshrmm-data:
```

Then open the setup link ([first run](#first-run)). Everything the server
keeps, the website's settings included, is in `/var/lib/meshrmm`, so keep it on
a volume.

These use the host's network, so the server's ports, including the 1,024 relay
ports, are the host's. Docker publishes a range port by port, and with its
default `userland-proxy` it starts a `docker-proxy` process for each, so
publishing 1,024 ports is slow to start and takes a lot of memory. The image's
own user (UID 65532) can't bind port 443 on the host's network, so the
examples run the container as root (`--user 0:0`). Without it, the server
listens on 8443.

To run the server as its own user, publish the ports instead. Set
`"userland-proxy": false` in `/etc/docker/daemon.json` first, or publish fewer
relay ports and set the same range on the Server page, under **Remote sessions**
(see [sizing the relay ports](#sizing-the-relay-ports)):

```sh
docker run -d --name meshrmm --restart unless-stopped \
  -p 443:443 -p 3478:3478/udp -p 23000-24023:23000-24023/udp \
  -v meshrmm-data:/var/lib/meshrmm \
  ghcr.io/gccody/meshrmm-server:latest
```

In Docker Compose, replace `network_mode` and `user` with:

```yaml
    ports:
      - "443:443"
      - "3478:3478/udp"
      - "23000-24023:23000-24023/udp"
```

Docker's published ports bypass `ufw`; host networking doesn't. To try the
server out, `-p 443:443` is enough: the relay ports only make relayed sessions
faster and more reliable.

Run admin commands in the running container, for example
`docker exec meshrmm meshrmm-server admin reset-password you@example.com`.

TURN relays send traffic from the server's public address, which the server
reads from its name's DNS record. Both host networking and Docker's port
publishing on Linux keep peers' addresses, which TURN needs. Docker Desktop on
macOS and Windows doesn't, so use it only for trying the server out, with
relaying turned off on the Server page or with peers that connect directly.

## Install from the tarball

Each release has `meshrmm-server-<version>-linux-<x86_64|aarch64>.tar.gz`,
with `SHA256SUMS` beside it. The tarball's `install.sh` installs:

- `/usr/bin/meshrmm-server`, a static binary that runs on any Linux
  distribution;
- the Agent and viewer builds in `/usr/share/meshrmm/downloads`;
- `/usr/libexec/meshrmm/rcodesign`, which signs the macOS builds if you
  [set that up](#sign-the-macos-builds);
- a systemd unit, `meshrmm-server.service`, which runs the server as the
  `meshrmm` user with most of the file system read-only, and lets it open
  1,048,576 files (`LimitNOFILE`), enough for a socket per Agent;
- `/etc/meshrmm/server.example.toml`, which describes the optional
  [configuration file](#configuration-file).

```sh
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf meshrmm-server-<version>-linux-x86_64.tar.gz
sudo meshrmm-server-<version>-linux-x86_64/install.sh
sudo systemctl enable --now meshrmm-server
journalctl -u meshrmm-server | grep setup   # the first-run setup link
```

Then open the setup link ([first run](#first-run)).

The unit keeps data in `/var/lib/meshrmm`. If you set `data_dir` elsewhere,
add that directory with `sudo systemctl edit meshrmm-server`:

```ini
[Service]
ReadWritePaths=/srv/meshrmm
```

## First run

When no account exists yet, the server logs a setup link:

```
WARN no accounts exist yet; open this link, with the server's IP address or name in it and past the browser's warning about the certificate, to create the first administrator: https://<this server's address>/setup#token=...
```

1. **Open it**, with the server's IP address or DNS name in place of
   `<this server's address>`. The server has no trusted certificate yet, so the
   browser warns about it; go on past the warning. You can also open just the
   server's address and paste the link there. Without the link nobody can set
   the server up, so someone who reaches it before you can't take it over. It
   stays the same until setup is done.
2. **Name the server and create your account**, the first administrator. To
   keep the data in [PostgreSQL](#postgresql) instead of SQLite, choose that
   here first, under **Use PostgreSQL**: it can't be changed on the website
   afterwards.
3. **Set the server's address** on the **Server** page, which opens next: its
   DNS name, and how it gets its [certificate](#tls). Until then the website
   works, but devices can't be enrolled. Once it is set, go to the website at
   that address.

Then, in the website:

- **Server** holds how the server itself runs; see
  [server settings](#server-settings).
- **Users** invites technicians. With email set up (**Authentication →
  Email**), invitations and password resets are emailed; without it, you copy
  a one-time link and send it yourself.
- **Roles** defines what each role may do. Administrator holds every
  permission; Technician is an editable default.
- **Authentication** sets the sign-in policy (password rules, required
  two-factor), single sign-on with an OIDC provider, and SCIM provisioning
  tokens. Only administrators can change single sign-on, SCIM and email,
  because whoever controls them can sign in as anyone. The server always
  keeps an enabled administrator who can sign in: one with a password or
  passkey, or one linked to single sign-on while it is on. So while every
  administrator signs in only through single sign-on, it can't be turned
  off or removed; give an administrator a password first (a password reset
  link from **Users** sets one). The **Authentication → API tokens**
  tab turns users' [API tokens](api.md) on or off, limits how long they last
  (365 days unless you change it), and lists everyone's tokens for whoever
  holds `api_tokens.manage`.
- **Settings** holds the company's remote-session policy and how long an
  idle [terminal](terminal.md) stays open.
- **Alerts** holds the alert rules and the channels they notify: email,
  webhooks, and chat and push services. Email channels need email set up. See [alerts](alerts.md).
- **Devices → Add device** downloads a Windows installer or shows the macOS
  or Linux install command, each for one computer within 30 minutes. For a
  rollout through Group Policy, an MDM or a script, **Deployment tokens**
  (under Configure) makes one installer and one command that enroll any
  number of computers into a company until the token expires, is revoked or
  runs out. A leaked one enrolls computers the attacker controls into that
  company until then; see [deployment tokens](devices.md#deployment-tokens).

Technicians install the viewer from the website's Remote app menu, in the top bar.
Agents and viewers update themselves from the server.

### Locked out

These commands work on the server even when nobody can sign in. They use the
same configuration as the server and can run while it runs:

```sh
meshrmm-server admin create-user you@example.com --name "You"   # an Administrator by default
meshrmm-server admin reset-password you@example.com             # also re-enables the account
meshrmm-server admin reset-two-factor you@example.com
```

Each prints a link to open in the browser. A running server can't be told
of what they change, so it may take up to 30 seconds to notice (an
account's API tokens working again after `reset-password` re-enabled it,
for example); signing in with the link applies it at once, and the sessions
`reset-two-factor` ends stop working at once. With systemd, run them as the
`meshrmm` user (`sudo -u meshrmm meshrmm-server admin ...`); with Docker, use
`docker exec meshrmm meshrmm-server admin ...`.

## Server settings

The **Server** page, under Administration, holds how the server itself runs:

| Tab | |
|---|---|
| **Address and HTTPS** | The server's address, its [certificate](#tls), and where it listens |
| **Remote sessions** | [Relaying](#turn), and when an abandoned session ends |
| **Backups** | Where [backups](#backups) go, and their passphrase |
| **Audit log** | Files and syslog collectors that also get [every event](audit-log-export.md) |
| **Code signing** | Signing the [macOS](#sign-the-macos-builds) and [Windows](#sign-the-windows-builds) builds with your company's certificates |
| **Limits and logs** | The largest toolbox file, the server's log, and the database's connections |

It opens to administrators and to roles with the `server.manage` permission.
Give that only to people you would trust with the machine: whoever holds it
decides where backups go and who signs the Agent.

The server tries each change before it saves it: that a certificate loads, a
bucket takes files, a password opens its file. It asks before it saves
something that may cut the website off. Then it restarts, which takes a few
seconds; Agents reconnect and remote sessions go on. If it can't start with
the new settings, it goes back to the ones before and the page says why.

Certificates, keys and passwords can be uploaded or typed in. They are kept in
the data directory, readable only by the server's user, and the website never
shows them again. A field can also name a file on the server by its full path,
which suits files that another program renews.

`public_url`, the server's address, is the one everyone reaches it at, and
must be HTTPS. The server gives it to Agents, viewers and invitation links.
Changing it later means enrolling devices again, since Agents keep the address
they enrolled with.

### When a setting locks you out

If a wrong setting keeps everyone out of the website, forget it on the server
and restart:

```sh
sudo -u meshrmm meshrmm-server admin reset-server-settings http.listen tls
sudo systemctl restart meshrmm-server
```

With Docker, `docker exec meshrmm meshrmm-server admin reset-server-settings
...` and `docker restart meshrmm`. Without names, it forgets every setting made
on the Server page. Accounts, devices and other data stay.

### Configuration file

You don't need one. It suits servers that other tools set up, and settings that
the website shouldn't be able to change: what the file sets, the Server page
shows but can't change. That keeps, for example, a copy of the audit log out
of reach of whoever takes over an administrator's account.

The server reads `/etc/meshrmm/server.toml` if it exists (another path with
`--config <file>` or `MESHRMM_CONFIG`). `server.example.toml` explains every
setting. For example:

```toml
public_url = "https://rmm.example.com"

[tls]
mode = "acme"
contact_email = "admin@example.com"
```

Any setting can come from an environment variable instead: `MESHRMM_`, then
the setting's path in capitals with `__` between levels, such as
`MESHRMM_PUBLIC_URL`, `MESHRMM_TLS__MODE` or `MESHRMM_DATABASE__URL`.
Environment variables override the file, and the file overrides the website.
With Docker, pass them with `-e`, or mount a file at
`/etc/meshrmm/server.toml`. The files it names must be readable by the
server's user, UID 65532 in the image.

These can be set only there, because a mistake or someone with a stolen
account could make the server run another program, lose its data or not start:

- `data_dir`, where the server keeps everything, `/var/lib/meshrmm` by default;
- `database.url`, once the first administrator exists;
- `downloads.dir`, the Agent and viewer builds, and the programs the server
  runs: `downloads.rcodesign` and `database.postgres_bin_dir`.

`meshrmm-server check-config` loads the configuration, the website's settings
included, checks the certificate files, the downloads, the backup destinations
and the database, says what it found, and exits without changing anything. It
also prints the address TURN relays will use.

The rest of this guide gives each setting's name in the file. The Server page
has the same ones.

## TLS

Choose how the server gets its certificate, on the Server page under **Address
and HTTPS** or as `tls.mode`. Until you do, it uses a certificate it made
itself: enough to set it up, but browsers warn about it and Agents and viewers
refuse it.

### Let's Encrypt (`acme`)

**Get a certificate automatically** on the Server page.

```toml
[tls]
mode = "acme"
contact_email = "admin@example.com"
```

The server gets a certificate for `public_url`'s host and renews it itself,
answering Let's Encrypt's TLS-ALPN-01 challenge on port 443. Port 80 isn't
needed, but port 443 must be reachable from the internet and the name must
resolve to this server. The account and certificates are kept in
`data_dir/acme`.

Until the first certificate arrives, the server uses the one it made itself.
The Server page and the log (`ACME`) say why an attempt failed. To try the setup without Let's
Encrypt's rate limits, use its staging service first, whose certificates
browsers and Agents don't trust:

```toml
directory_url = "https://acme-staging-v02.api.letsencrypt.org/directory"
```

Delete `data_dir/acme` when you switch back, so the server requests a trusted
certificate. `directory_url` can also point at an internal ACME server, and
`domains` lists the names to request if `public_url`'s host isn't the only one.

### Certificate files (`files`)

**Use my own certificate** on the Server page, where you can upload the files or
name ones on the server.

```toml
[tls]
mode = "files"
cert_path = "/etc/meshrmm/fullchain.pem"
key_path = "/etc/meshrmm/privkey.pem"
```

The server serves the certificate chain and key from PEM files, which suits an
internal CA, certbot, or a Cloudflare origin certificate. It checks the files
every minute and loads them again when either changes, so a renewal needs no
restart. If the new files don't load, it keeps the old certificate and logs a
warning. The files must be readable by the server's user.

Agents and viewers check the certificate against the operating system's
trusted roots. With an internal CA, trust its root on every device and every
technician's computer.

### Behind a reverse proxy (`proxy`)

A new server already works behind a proxy, before you tell it about it: point
the proxy at it over plain HTTP, open the setup link at the proxy's address, and
choose **A reverse proxy has the certificate** on the Server page, which fills
in the address and the proxy it sees. With Docker, publish the server's port 443
only to the proxy, for example `-p 127.0.0.1:8080:443`. The server keeps
listening where it does.

In a configuration file:

```toml
[tls]
mode = "proxy"
trusted_proxies = ["127.0.0.1/32", "::1/128"]

[http]
listen = "127.0.0.1:8080"
```

The server then serves plain HTTP on `http.listen` (by default
`127.0.0.1:8080` when the file sets this mode) for a proxy that handles HTTPS.
The proxy must:

- offer TLS 1.3;
- pass WebSocket upgrades through and leave long-lived connections open;
- pass the `Host` and `Origin` headers through unchanged;
- set `X-Forwarded-For`, which the server believes only from the addresses in
  `trusted_proxies`, for rate limits and the audit log;
- set `X-Forwarded-Proto` to `https`, which a server that hasn't been told of
  the proxy yet needs;
- allow request bodies as large as `toolbox.max_file_bytes` (95 MiB by
  default), so toolbox uploads fit, and at least 64 MiB, the pieces the
  [file browser](files.md#uploads) uploads in;
- stream request and response bodies rather than buffer them, so large
  downloads and uploads flow through as they arrive.

The server leaves HSTS to the proxy in this mode.

Caddy does all of this by default:

```
rmm.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

nginx:

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name rmm.example.com;
    ssl_certificate     /etc/ssl/rmm.example.com/fullchain.pem;
    ssl_certificate_key /etc/ssl/rmm.example.com/privkey.pem;
    ssl_protocols TLSv1.2 TLSv1.3;
    client_max_body_size 100m;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 1h;
        proxy_send_timeout 1h;
        proxy_request_buffering off;
        proxy_buffering off;
    }
}

# In the http block:
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}
```

### Cloudflare in front

You can put the server's name behind Cloudflare's proxy (the orange cloud),
with a Cloudflare origin certificate in `files` mode or with `proxy` mode
behind a tunnel. Then:

- TURN's UDP ports can't go through Cloudflare. Add a **DNS-only** record
  for the server, such as `turn.rmm.example.com`, and set `turn.host` to it.
  Without one, the Agent and the Remote app relay through the HTTPS port,
  which goes through Cloudflare but is slower, and the browser viewer
  connects only directly: Cloudflare carries only HTTP, so the browser can't
  relay through the HTTPS port as it does when it reaches the server
  itself.
- Set the zone's minimum TLS version to 1.2 or 1.3 and keep TLS 1.3 on;
  Agents and viewers use only TLS 1.3.
- Cloudflare limits request bodies (100 MB on the free plan), which caps
  toolbox uploads. Keep `toolbox.max_file_bytes` below that limit. The file
  browser uploads in 64 MiB pieces, so its uploads fit.
- A Cloudflare origin certificate is trusted only by Cloudflare. If you later
  turn the proxy off, Agents can't connect until the server has a publicly
  trusted certificate.
- Cloudflare closes idle WebSockets after about 100 seconds. Agents, viewers
  and the website send heartbeats more often than that.

## TURN

When a viewer and an Agent can't reach each other directly, for example both
behind strict NAT, the built-in TURN server relays their traffic. Peers get
credentials for it with each session, which work only while the session
lasts. It starts once the server has an address, and the Server page's **Remote
sessions** tab says whether it works. It needs:

- `turn.host`: the name or IPv4 address peers reach it at. It defaults to
  `public_url`'s host, which must then have an A record and must not be
  behind an HTTP proxy.
- `turn.public_ip`: the address relayed traffic comes from. It defaults to
  the address `turn.host` resolves to; if that fails, the server tries again
  each minute. Set it when that name
  resolves to a private address, as with split-horizon DNS.
- UDP 3478 and the relay ports open from the internet.

Peers relay over UDP. A peer on a network that blocks outbound UDP, or that
can't reach UDP 3478 because it isn't open, relays through the HTTPS port
instead: before each session it asks the TURN server for its address over
UDP, and if no answer comes within 1.5 seconds it opens a WebSocket to
`/v1/remote/sessions/{id}/relay` that carries its TURN traffic. The session
then works wherever the website does, including through a reverse proxy or
Cloudflare, with more delay when packets are lost, since TCP waits for each
lost packet. The viewer's diagnostics say **TURN relay over HTTPS**, and the
logs `the TURN server didn't answer over UDP`. Its relay is the same as any
other: it holds a relay port, and its media stays encrypted end to end.

The browser viewer can't open that WebSocket, but a browser can speak TURN
over TLS. When the server handles HTTPS itself (`tls.mode` is `acme` or
`files`), port 443 answers TURN over TLS as well as HTTPS, and the browser
viewer gets it as one more TURN server, at `public_url`'s host and port,
with the session's credentials. Where UDP is blocked, the browser relays
through it, with the same delay over TCP. The server tells a TURN client
from a browser loading the website by what it sends first, so nothing
needs configuring. Behind a reverse proxy or Cloudflare, which carry only
HTTP, the browser viewer doesn't get it and needs UDP: to the device, or to
UDP 3478 and the relay ports. The Agent and the Remote app don't use it.

Set `turn.blocked_peers` to keep relays
away from address ranges that no Agent or viewer uses, such as the server's
own internal network. Loopback, link-local, multicast and broadcast addresses
are always refused. Set `turn.enabled = false` to turn TURN off.

### Sizing the relay ports

Both peers of a remote session, the Agent and the viewer, open a relay on the
server while they gather ICE candidates, before anyone knows whether the
session will need one, and each keeps its relay port until it closes: when the
session ends, or, for a peer that vanished without closing, when its relay
expires up to 10 minutes later. So every live session holds two relay ports
whether or not its traffic goes through the relay, and the range serves half
as many sessions as it has ports. A tunnel or TLS connection through the HTTPS
port gives its relay back as soon as it closes. One session can't take the
range: past 16 relays over UDP, or 16 over the HTTPS port, its oldest closes.
The default, `turn.relay_port_min = 23000`
to `turn.relay_port_max = 24023`, is 1,024 ports for 512 sessions at once.

To size it, double the most remote sessions you expect at once and add some
room. For up to 1,000 sessions, for example, 2,500 ports:

```toml
[turn]
relay_port_min = 23000
relay_port_max = 25499
```

Only relayed sessions use the server's bandwidth. Keep the range clear of
`turn.listen`'s port (the server refuses to start otherwise) and of the ports
other programs on the machine use. The default sits below Linux's ephemeral
ports (32768–60999), which outgoing connections take their ports from; keep a
wider range below them too if you can. Open the new range in your firewall,
and publish it if Docker doesn't use the host's network.

At startup the log says how many sessions the range serves (`serving STUN and
TURN; the relay ports serve 512 remote sessions at once`), and so does
`check-config`. When the range is full, new sessions' peers get no relay;
they still connect if they can reach each other directly. The server logs
`every TURN relay port is in use` with the range and, in `refused`, how many
relays it refused since the last such line, at most once a minute.

## Database

### SQLite

The default. The server creates `meshrmm.db` in `data_dir` and uses it in WAL
mode. To put it elsewhere:

```toml
[database]
url = "sqlite:///srv/meshrmm/meshrmm.db"
```

SQLite lets one connection write at a time, so the server writes through one
connection and reads through a pool of read-only ones. Writes wait their turn
in the server; reads don't wait for writes.
`max_connections` sets the number of readers, by default twice the CPUs, at
least 4 and at most 32. Each connection maps up to 256 MiB of the file, which
the operating system shares between them, and caches up to 8 MiB of pages
(64 MiB for the writer).

### PostgreSQL

Create a database and a user that owns it:

```sh
sudo -u postgres createuser --pwprompt meshrmm
sudo -u postgres createdb --owner meshrmm meshrmm
```

Then enter its address, `postgres://meshrmm:<password>@db.internal/meshrmm`,
during the [first run](#first-run) under **Use PostgreSQL**. The server keeps it
in `database.toml` in the data directory. Or set it in the configuration file
or as `MESHRMM_DATABASE__URL`:

```toml
[database]
url = "postgres://meshrmm:<password>@db.internal/meshrmm"
```

Add `?sslmode=require` to the URL if PostgreSQL is on another machine.

The server opens up to `max_connections` connections, by default four times
its CPUs, at least 10 and at most 50. Together with anything else that uses
the PostgreSQL server, they must fit its `max_connections` (100 by default).

On either backend, a request that finds every connection it could use busy for
`acquire_timeout_seconds` (5 by default), or a SQLite write that waits for the
writer for `write_timeout_seconds` (10), does nothing and is answered
`503 Service Unavailable` with `Retry-After`. Opening a new connection counts
toward the wait.

Both backends hold the same data; choose one at install. The server creates
its tables on first start and applies any new migrations when an upgraded
server starts ([upgrades](#upgrades)). There's no tool to move an install
from one backend to the other.

## Sign the macOS builds

Releases sign the macOS Agent and viewer only ad hoc, so no certificate vouches
for them. They work, with two drawbacks:

- macOS blocks a viewer downloaded with a browser the first time it's opened,
  until the technician allows it in **System Settings → Privacy & Security →
  Open Anyway**. The website's commands install the viewer and the Agent from
  Terminal, which macOS doesn't block.
- macOS ties the Agent's Screen Recording and Accessibility permissions to
  its signature, so the Mac's user has to grant them again after every Agent
  update.

To avoid both, have the server sign them with your company's Developer ID. You
need an Apple Developer Program membership. Set this up before you enroll
Macs: a Mac installed with an ad-hoc signed Agent or viewer keeps updating to
ad-hoc builds until you reinstall it.

1. Create a **Developer ID Application** certificate in your Apple Developer
   account, and export it with its private key from Keychain Access as a
   `.p12` file.
2. Convert it to the form rcodesign reads, which holds only that certificate
   and uses legacy encryption. On a machine with OpenSSL 3:

   ```sh
   openssl pkcs12 -legacy -in Exported.p12 -clcerts -nodes -out identity.pem
   openssl pkcs12 -export -legacy -in identity.pem -out developer-id.p12
   rm identity.pem
   ```

3. To notarize the builds, which macOS needs before it opens the viewer
   without asking, create an App Store Connect API key (**Users and Access →
   Integrations → App Store Connect API**, with the Developer role), download
   its `.p8` file, and combine it with the key's issuer ID and key ID:

   ```sh
   /usr/libexec/meshrmm/rcodesign encode-app-store-connect-api-key \
     -o notary-api-key.json <issuer-id> <key-id> AuthKey_<key-id>.p8
   ```

4. On the Server page, under **Code signing**, tick **Sign the macOS builds**,
   upload `developer-id.p12` and `notary-api-key.json`, and enter the
   certificate's password. The server checks that rcodesign opens the
   certificate and that it's a Developer ID Application certificate before it
   saves them.

   Or set them in the configuration file, with the password in a file of its
   own, all readable by the server's user:

   ```toml
   [downloads.macos_signing]
   certificate = "/etc/meshrmm/developer-id.p12"
   certificate_password_file = "/etc/meshrmm/developer-id.password"
   notary_api_key = "/etc/meshrmm/notary-api-key.json"
   ```

   `meshrmm-server check-config` checks them the same way.

The first time the server starts a release, it signs and notarizes the macOS
builds in the background, which usually takes a few minutes. The Server page and
the log say when it's done. Until then the macOS installers answer "still signing" and Macs
wait for their update. Later starts reuse the signed builds in
`<data_dir>/developer-id` until the release or the certificate changes. The
server needs outbound access to Apple: `http://timestamp.apple.com` for the
signature's timestamp, and HTTPS to Apple's notary service to notarize.

Your Developer ID vouches only for MeshRMM's own builds: the server signs a
build only if the MeshRMM release key signed it, and signs a copy it has
checked is still that build. A build without that signature, such as one
you built yourself without a release key of your own (see
[releases](releases.md#local-and-development-builds)), stays unsigned, the
server logs why, and its download answers 503.

A Mac signed with your Developer ID only takes updates signed by the same
team. A renewed certificate from the same team works; a different team's
means reinstalling the Macs and viewers.

## Sign the Windows builds

Releases ship the Windows Agent and viewer unsigned. They work, with two
drawbacks:

- SmartScreen warns about the downloaded installer and viewer, and the
  administrator approval prompt names an unknown publisher.
- Security software that trusts programs by their publisher can't tell your
  Agent from anyone else's copy of MeshRMM.

To avoid both, have the server sign them with your company's code signing
certificate. The server signs them itself, in process, so it needs no
Windows, signtool or Java. Set this up before you enroll Windows computers:
an unsigned Agent moves to the signed build at its next update, but the
viewers and installers people already downloaded stay unsigned.

The server signs with one of:

- **Azure Trusted Signing**, Microsoft's signing service. Code signing
  certificates that public certificate authorities issued since June 2023
  keep their private key in a hardware token or a cloud HSM, which won't
  export it to a file. The server can't use a hardware token either: it's a
  static binary, which can't load the PKCS #11 module a token needs. So for a
  publicly trusted signature, use Trusted Signing.
- **A certificate file**, PKCS #12 or PEM, with its private key: one from your
  company's own certificate authority, which your computers trust through
  Group Policy or Intune, or an older certificate whose key you have.

### With Azure Trusted Signing

1. In the Azure portal, create a Trusted Signing account, validate your
   organization's identity, and create a **Public Trust** certificate
   profile.
2. In Microsoft Entra ID, register an application for the server, and add a
   client secret to it. Give the application the **Trusted Signing
   Certificate Profile Signer** role on the certificate profile (or on the
   account).
3. On the Server page, under **Code signing**, choose **Azure Trusted
   Signing** and enter the account's endpoint and name, the profile, and the
   application's IDs and secret.

   Or set them in the configuration file, with the secret in a file of its own
   that the server's user can read:

   ```toml
   [downloads.windows_signing.trusted_signing]
   # The account's regional endpoint, from its Overview page.
   endpoint = "https://eus.codesigning.azure.net"
   account = "contoso"
   certificate_profile = "contoso-public"
   # The application's directory (tenant) ID and application (client) ID.
   tenant_id = "00000000-0000-0000-0000-000000000000"
   client_id = "00000000-0000-0000-0000-000000000000"
   client_secret_file = "/etc/meshrmm/trusted-signing.secret"
   ```

   For an account in another cloud than Azure's public one, also set
   `authority` to that cloud's Microsoft Entra sign-in service, such as
   `https://login.microsoftonline.us`.

Trusted Signing's certificates last three days. That's fine: each signature
carries a timestamp, so it stays valid after its certificate expires, and the
server doesn't sign again when the certificate is renewed.

### With a certificate file

1. Export the certificate with its private key, as a PKCS #12 (`.pfx`) file
   with a password, or as PEM.

   The server opens PKCS #12 files encrypted with AES or Triple DES, as
   Windows and OpenSSL 3 export them, but not the legacy RC2 encryption of
   OpenSSL 1.1 and older. Convert such a file with OpenSSL 3:

   ```sh
   openssl pkcs12 -legacy -in old.pfx -nodes -out identity.pem
   openssl pkcs12 -export -in identity.pem -out code-signing.pfx
   rm identity.pem
   ```

2. On the Server page, under **Code signing**, choose **A certificate file**,
   upload it and enter its password.

   Or set them in the configuration file, with the password in a file of its
   own, both readable by the server's user:

   ```toml
   [downloads.windows_signing]
   certificate = "/etc/meshrmm/code-signing.pfx"
   certificate_password_file = "/etc/meshrmm/code-signing.password"
   ```

   A PEM `certificate` holds the certificate, then any intermediate
   certificates, and the private key, or `private_key` names the key's file.
   `certificate_password_file` is then the password of an encrypted key.

### Then

`timestamp_url` names the RFC 3161 time-stamping service that dates each
signature. Unless you set another, it's DigiCert's,
`http://timestamp.digicert.com`, for a certificate file, and Microsoft's,
`https://timestamp.acs.microsoft.com`, for Trusted Signing. DigiCert's
service has no HTTPS address, so anyone between the server and it could
answer in its place. The server keeps a timestamp only if it dates that
signature, answers the server's request, is within a day of the server's
clock, and is signed by a time-stamping authority whose certificate the
signed timestamp names, and which chains, through at most four certificate
authorities whose certificates the timestamp includes, to a root the server
trusts for timestamps: DigiCert Trusted Root G4 or Microsoft Identity
Verification Root Certificate Authority 2020, which Windows trusts too. Every
certificate in that chain, the root's included, must be valid at the time the
timestamp gives, and allow as many certificate authorities below it as the
chain has. The service's answer may be at most 64 KB and carry at most eight
certificates; DigiCert's carries three, and Microsoft's two.

To use another service, such as your certificate authority's (on the Server
page, under **Time stamps and other options**), also set `timestamp_roots` to a PEM file of the root certificates that vouch for it;
the server refuses the configuration without it. The server reads that file
when it starts, as `check-config` does, and if it can't read a certificate in
it, it names that certificate and doesn't start. Windows must trust those
roots too: it checks each timestamp again, with its own roots, when it checks
the signature.

```toml
[downloads.windows_signing]
timestamp_url = "http://timestamp.sectigo.com"
timestamp_roots = "/etc/meshrmm/timestamp-roots.pem"
```

Before it saves these settings, the server signs a test value with the
certificate, as `meshrmm-server check-config` does, checks that the certificate is for code signing and valid now,
says when it expires, and gets a timestamp for it, checked as the server
checks every timestamp: it names the time-stamping authority that signed it
and the root its certificate chains to.

The first time the server starts a release, it signs the Agent and viewer
builds in the background, which takes a few seconds (longer with Trusted
Signing). The Server page and the log say when it's done. Until then the Windows installers and
viewer answer "still signing", and signed Agents wait for their update. If
signing fails, the server logs why and tries again after a minute, then
twice as long each time, up to an hour, and meanwhile the downloads say so.
Later starts reuse the signed builds in `<data_dir>/authenticode` until the
release, the certificate file, the Trusted Signing profile or `public_url`
changes. The server needs outbound access to the time-stamping service (HTTP
to DigiCert's, HTTPS to Microsoft's), and HTTPS to Microsoft Entra and the
Trusted Signing endpoint if it uses them.

The server signs only while the certificate is valid. From 30 days before a
certificate file's certificate expires, it logs a warning when it starts and
when it signs, at most once a day: renew it and upload the new one, or replace
the file, and the server signs its builds again with the new one. Builds signed before it expired stay valid, since their
signatures are timestamped, but a new release can't be signed until then.

Your certificate vouches only for MeshRMM's own builds: the server signs a
build only if the MeshRMM release key signed it, and checks again just before
signing that the file is still that build. A build without that signature,
such as one you built yourself without a release key of your own (see
[releases](releases.md#local-and-development-builds)), stays unsigned, the
server logs why, and its download answers 503.

What signing changes:

- **Installers stay signed.** The website writes each installer's enrollment
  into an unsigned part of its signature, made for it, so the installer
  people download keeps a valid signature. It installs the Agent without its
  enrollment, byte for byte the build the server signed.
- **Your signed Agent works only with your server.** The server's address,
  from `public_url`, is part of what the certificate signs. A signed
  installer enrolls only with that server, and a signed Agent refuses to
  start with a configuration that names another, so nobody can point your
  signed Agent at their own server by changing its configuration. That's a
  check the Agent makes, not something the signature enforces: someone who
  can change the executable can get around it.
- **Changing `public_url` means enrolling the Windows devices again.** The
  server then signs its builds for the new address, but Agents installed
  before stay bound to the old one, and stay on their version, since they
  take only builds signed for it. Keep the old address working, and move
  each device: delete it on the website while it's online, which uninstalls
  its Agent (or [uninstall it on the computer](devices.md#removal)), then
  enroll it again from the new address.
- **Signed stays signed.** A signed Agent or viewer updates only to a build
  its server signed, and only if Windows trusts its signature, so every
  computer must trust your certificate. Revocation isn't checked, so a
  computer that can't reach the certificate authority still updates. With
  signing turned off, signed Agents and viewers stay on their version until
  it's turned on again or you reinstall them. An unsigned Agent moves to
  your signed build at its next update.
- **A viewer keeps its signer.** Technicians open the viewer from whichever
  MeshRMM server they use, so the viewer takes an update only if it's signed
  with a certificate for the same subject as its own (the name the
  certificate is issued to, such as `CN=Contoso Ltd, O=Contoso Ltd`), and an
  unsigned viewer takes only MeshRMM's own unsigned build. No server can make
  it another publisher's. The subject must match field for field, as the
  certificate encodes it: a renewal that keeps every field, in the same order
  and encoded the same way, is fine, as your certificate authority's renewals
  usually are. A certificate from another certificate authority, or one with
  a field added, dropped, reordered or encoded differently, is another
  publisher's, even with the same company name, and so is one issued to a new
  name when your company is renamed: viewers stay on their version and log
  why, so download the viewer again from the website. Compare the subjects
  before you switch, for example with `openssl x509 -noout -subject -nameopt
  RFC2253,show_type` on both certificates. Viewers installed before you turned
  signing on also need downloading again, to become signed. Agents don't
  check the subject: their server controls them anyway.

The release's own signature still covers every signed build: the release key
signs what Authenticode signs, which signing doesn't change, so an Agent
checks that a signed update is the code MeshRMM released whichever
certificate signed it.

## Backups

The server backs itself up: its database and everything in the data
directory a restore needs, in one encrypted file, to a directory, an
S3-compatible bucket or both. One command restores a working server from
that file on a new machine.

### Turn backups on

On the Server page, under **Backups**:

1. Tick **Back up this server**, and choose where the copies go: an S3 bucket,
   a folder on the server, or both.

   A folder should be on another disk or a network mount, or the backup is
   lost along with the server. It must exist and belong to the server's user:
   the server never creates it, so that a disk that isn't mounted is a failed
   backup and not one on the wrong disk. With Docker, mount it in the container
   (`-v /mnt/backup/meshrmm:/backup`) and enter its path there. The systemd unit
   keeps the file system read-only, so allow writing there with `sudo systemctl
   edit meshrmm-server`:

   ```ini
   [Service]
   ReadWritePaths=/mnt/backup/meshrmm
   ```

   A bucket's access key must be able to list the bucket and to read, write
   and delete objects in it.
2. Enter a passphrase, and **keep a copy somewhere other than this server**,
   such as a password manager. A backup can't be opened without it, by
   anyone, and a server that is gone can't tell you what it was.
   `openssl rand -base64 32` makes a good one.
3. Save. The server checks each destination first.

The same in the configuration file:

```toml
[backups]
passphrase_file = "/etc/meshrmm/backup-passphrase"
directory = "/mnt/backup/meshrmm"

# A bucket, besides the directory or instead of it.
[backups.s3]
bucket = "acme-backups"
region = "eu-west-1"
# For a service other than Amazon S3:
# endpoint = "https://s3.example.com"
prefix = "meshrmm"
access_key_id = "AKIA..."
secret_access_key_file = "/etc/meshrmm/s3-secret"
```

From then on it makes a backup every day at 03:00 UTC and keeps them for 30
days. **Backups**, under Administration in the website, shows the last one
that worked, its size, the latest failures and why, and **Back up now**. The
schedule, how long backups are kept, and who hears of failures are set
there, by users with the `backups.manage` permission. Where backups go is
changed only on the Server page, and no page shows the passphrase again.

A backup has the settings made on the website and the files uploaded there. If
you use `server.toml`, take a copy of it and the files it names, too: they
aren't in the backup.

### What to expect

- **Failures are heard of.** When a backup fails, or none has succeeded for a
  day longer than the schedule allows, the server tells the [notification
  channels](alerts.md#notification-channels) chosen on the Backups page. With
  none chosen it emails every administrator, which needs email set up. It
  says so again when backups work again, and the website shows a warning on
  every page meanwhile.
- **Old backups are deleted** once they are older than the days set, after a
  backup that succeeded. The newest three always stay, whatever their age,
  and only files named like this server's own backups are touched, so
  several servers can share a bucket or directory.
- **No half backups.** A backup is put together in the data directory, which
  needs free space for the database and the finished file, and gets its name
  at the destination only once it is whole. One that is cut short, or that
  would leave less than 64 MB free, fails and is cleaned up. One the server
  stopped during is listed as failed when it starts again, as the scheduled
  or manual backup it was. A file that was damaged later doesn't restore.
- **One at a time**, whether the schedule, the website or the command line
  asks.
- The file, `meshrmm-<host>-<time>.tar.gz.age`, is a compressed tar archive
  in the [age](https://age-encryption.org) format: ChaCha20-Poly1305 under a
  key scrypt derives from the passphrase. It holds the database, the
  instance key, the Server page's settings and uploads, the toolbox library,
  generated reports and the Let's Encrypt account and certificate. Screen thumbnails, which Agents send again, and
  signed copies of the Agent and viewer builds, which the server makes
  again, are left out. Without MeshRMM, `age -d <file> | tar xz` opens it.
- Whoever holds a backup **and** the passphrase has every secret the server
  stores. Whoever controls the server can delete its backups, so for
  protection against that, turn on versioning or object lock in the bucket.
- An upload the server was stopped during can leave parts in the bucket
  that cost money and aren't listed. A lifecycle rule that aborts incomplete
  multipart uploads after a day or two removes them.

### PostgreSQL

Backing up and restoring a PostgreSQL database runs `pg_dump`, `pg_restore`
and `psql`, which must be at least as new as the PostgreSQL server. The
Docker image has version 18's. Otherwise install them, on Debian and Ubuntu
the `postgresql-client-<version>` package from PostgreSQL's own
repository, and if the right version isn't first on the server's `PATH`:

```toml
[database]
postgres_bin_dir = "/usr/lib/postgresql/17/bin"
```

A backup that can't find them, or finds ones that are too old, fails and
says so, as does `meshrmm-server check-config`.

### From the command line

These use the server's configuration and work whether or not it runs. With
systemd, run them as the `meshrmm` user (`sudo -u meshrmm meshrmm-server
...`); with Docker, use `docker exec meshrmm meshrmm-server ...`.

```sh
meshrmm-server backup create                          # to the configured destinations
meshrmm-server backup create --output /tmp/now.age    # only to this new file
meshrmm-server backup list                            # what the destinations hold
meshrmm-server backup verify latest                   # decrypts and checks all of it
```

`backup create` exits with an error if any destination failed. Verify a
backup now and then, and try a restore on a spare machine: a backup nobody
has restored is a guess. The restored server has the real one's settings, so
run `meshrmm-server admin reset-server-settings backups` before you start such a
trial, or it adds its own backups to the real ones, and keep Agents from
reaching it.

### Restore

On the new machine:

1. Install the server ([Docker](#install-with-docker) or the
   [tarball](#install-from-the-tarball)), the same release as the backup's or a
   newer one, but don't start it.
2. Put `server.toml` back if you had one. With PostgreSQL, create an empty
   database and set `MESHRMM_DATABASE__URL` or `database.url` to it, for the
   restore and from then on. A backup restores into the kind of database it was
   made from.
3. Copy the backup's file to the machine, put the passphrase in a file, and
   restore:

   ```sh
   sudo -u meshrmm meshrmm-server restore /tmp/meshrmm-rmm.example.com-20261221T030000Z.tar.gz.age \
     --passphrase-file /tmp/passphrase
   ```

   In Docker, with the same volume as the server:

   ```sh
   docker run --rm -v meshrmm-data:/var/lib/meshrmm -v /tmp/restore:/restore:ro \
     ghcr.io/gccody/meshrmm-server:<version> \
     restore /restore/<file> --passphrase-file /restore/passphrase
   ```

   Where the configuration file or the environment names the backup's
   destination, or the server still has its settings, `restore latest` or a
   backup's name there is enough.

4. Start the server. Users sign in as before, and Agents connect by
   themselves once the server's name points at the new machine.

Everything is decrypted and checked before anything is changed: a wrong
passphrase, or a file that is damaged or cut short, changes nothing. A
restore refuses to run while the server does, and refuses to replace a
server that already has data unless told to with `--replace`. Then the old
instance key, files and SQLite database are kept in a `replaced-<time>`
folder beside the new ones, to delete once the server works. The tables of a
PostgreSQL database are replaced, all or none, in one transaction; back it
up first if you may want them again. If a restore is cut off while it puts
things in place, the server refuses to start until it is run again with
`--replace`.

The restored server goes on from the moment of the backup: jobs that were
waiting or scheduled then may run again. The Backups page lists the backup it
came from, and the schedule goes on from the restore, so the next scheduled
backup is made at its usual time rather than at once.

Devices enrolled after the backup was taken, and Agents whose credentials
were rotated since, can't sign in with the restored database, and the server
can't tell them to uninstall. On each of those computers, uninstall the Agent
by hand ([removal](devices.md#removal) says how), delete any entry the
website still lists for it, and enroll it again with a new installer from
**Add device**. A new installer doesn't replace an Agent that is still
installed: it keeps the enrollment it finds for the same server.

## Upgrades

A release updates the server, the website, and the Agent and viewer builds
together. The server applies database migrations when it starts, so there's
nothing to run by hand.

Every release migrates the database of any release from 0.8.0 on, so you can
skip releases. The layout wasn't settled before 0.8.0: a later server refuses
to start on such a database, logs `database migration failed`, and leaves it
as it was. Either go back to the old release, or start the new one on an
empty database:

- Before upgrading, delete every device on the old release's website while
  its Agent is online, so that each Agent uninstalls itself. A new installer
  doesn't enroll a computer whose old Agent is still installed: it keeps the
  enrollment it finds for the same server, which the empty database doesn't
  know. Uninstall the Agent of a device that was offline by hand, as
  [removal](devices.md#removal) describes.
- Start the new release on an empty database: with SQLite, move
  `meshrmm.db` and its `-wal` and `-shm` files out of the data directory;
  with PostgreSQL, point `database.url` at a new, empty database.
- Create the first administrator again from the link the server logs, and
  enroll every device again with a new installer from **Add device**, or a
  [deployment token](devices.md#deployment-tokens) for many at once.

To upgrade from 0.8.0 or later:

1. Back up: **Back up now** on the website's Backups page, or
   `meshrmm-server backup create` ([backups](#backups)).
2. Install the new release:
   - Docker: `docker pull ghcr.io/gccody/meshrmm-server:<version>`, then
     recreate the container with the new image (`docker compose up -d` with
     Compose) and the same volume.
   - Tarball: unpack the new tarball, run its `install.sh`, then
     `sudo systemctl restart meshrmm-server`. The installer leaves
     `server.toml` alone.

   After 0.8.3, two keys of `server.toml` moved, and the server names the old
   ones when it refuses to start: `backups.postgres_bin_dir` is now
   `database.postgres_bin_dir`, and `downloads.macos_signing.rcodesign` is
   `downloads.rcodesign`.
3. Check `https://rmm.example.com/healthz` and the log.

The server restarts in a few seconds. Agents reconnect by themselves, each
within about two minutes of the server coming back and spread out at random
so they don't all arrive at once, and remote sessions that were open resume where the viewer and Agent can.

Agents then update themselves from the server: each asks the server for its
update when it starts and every six hours, and installs a newer build that
carries a valid release signature. By default every device is offered the new
release at once. To try it on a few devices first, choose **Some devices
first** under **Settings → Agent updates** before upgrading: the new release
then starts at the first share (10 percent unless changed), and you advance,
pause or resume it there. A change reaches each device at its next check, up
to about six and a half hours later, and pausing doesn't undo installs; see
[staged rollouts](devices.md#staged-rollouts). Viewers check when a session
starts. An
Agent or viewer never installs a build without the release signature, whatever
the server offers, except that a Mac app signed with your Developer ID installs
only builds signed by the same team instead. With macOS signing set up, Macs
update once the server has signed the new release's builds.

Don't run an older release against a database a newer one has migrated: the
server refuses to start, and `check-config` reports the mismatch. To go back,
restore the backup taken before the upgrade.

## Connections

Each Agent keeps one WebSocket open to the server, and every connection,
from Agents, browsers, terminals, file transfers, TURN relays and the
database alike, takes one of the process's open files. Past the limit the
server can accept no more, and logs `could not accept a connection` with
`Too many open files`, at most once every 10 seconds. When it starts, the
server raises its limit as far as it's allowed to. The systemd unit allows
1,048,576; Docker allows as many as its own service has, unless you set
`--ulimit nofile=1048576:1048576`. If the limit stays below 65,536, the server
logs a warning naming it.

The server closes connections that stall before they make a request:

- 10 seconds for the TLS handshake;
- 15 seconds for HTTP to start once the connection is open, and 15 seconds
  for a request's headers to arrive. An HTTP/1 connection that sends no new
  request for 15 seconds is closed too, so a reverse proxy that keeps
  connections to the server open between requests should let them go
  sooner;
- HTTP/2 connections are pinged every 30 seconds and closed if an answer
  doesn't come within 20.

Nothing limits how long a request may take once its headers are in, so
WebSockets, the event stream, and large downloads and uploads run as long
as they need. TCP keep-alive probes a connection that has been silent for a
minute, and closes it after three unanswered probes 10 seconds apart, which
finds a peer that vanished without closing its connection.

A browser's TURN connection on the HTTPS port isn't HTTP, and once its first
bytes show that, the limits above no longer apply. Instead it must name a
live session within 15 seconds, it closes when that session ends, and it
closes after 11 minutes without a message from the browser, which renews its
relay well within that.

Agents and viewers that reconnect resume their TLS session instead of
making a full handshake, with tickets whose keys the server keeps in memory
and changes every 6 hours. After a restart each client makes one full
handshake again.

## Monitoring and logs

- `GET /healthz` returns `200 {"status":"ok","schema_version":N}` while the
  database answers and has the schema this release expects, and `503`
  otherwise.
- The server logs to standard error: `journalctl -u meshrmm-server` or
  `docker logs meshrmm`. The Server page's **Limits and logs** tab makes it
  JSON for a log collector, or more detailed to investigate a problem;
  `log.level` in the configuration file also takes a tracing filter such as
  `meshrmm_server=debug,info`. If whatever reads standard error falls behind, the
  server drops lines rather than wait for it, and logs how many it dropped
  once it catches up.
- **Audit** in the website lists sign-ins, account and role changes, setting
  changes, enrollments, remote sessions, script runs and file deliveries,
  and names the API token when someone acted with one. The server can also
  send every event to a file or a syslog collector: see
  [audit log export](audit-log-export.md).
- API tokens, session cookies and Agent credentials travel in headers,
  which the server doesn't log, so they never appear in its logs.
- On `SIGTERM` the server stops taking new connections and gives open
  requests 10 seconds to finish.

## Troubleshooting

- **The browser says the certificate is invalid, or Agents can't connect.**
  In `acme` mode, check the log for `ACME` errors: the name must resolve to
  this server and port 443 must reach it from the internet. In `files` mode,
  check that the file has the full chain. In every mode the certificate's
  name must match `public_url`, and whatever terminates TLS must offer TLS 1.3.
  If the log says `could not accept a connection` with `Too many open
  files`, raise the open-file limit (see [connections](#connections)).
- **Sign-in or saving settings fails with 403.** The page's origin isn't
  the server's. Open the server at its address, and make sure a reverse proxy
  passes `Host` and `Origin` through.
- **Nobody can open the website after a change on the Server page.** See [when
  a setting locks you out](#when-a-setting-locks-you-out).
- **Remote sessions relay through the HTTPS port from every network.** The
  viewer's diagnostics say **TURN relay over HTTPS** and its log says `the
  TURN server didn't answer over UDP` even where UDP isn't blocked: UDP 3478
  isn't reachable. Check that it and the relay ports are open and
  forwarded, that `check-config` prints the right relay address, and that
  `turn.host` isn't behind an HTTP proxy.
- **The browser viewer can't connect, but the Remote app can.** A browser
  relays through the HTTPS port only when the server handles HTTPS itself,
  in `acme` or `files` mode. Behind a reverse proxy or Cloudflare it needs
  UDP: to the device, or to UDP 3478 and the relay ports. Open those, or use
  the Remote app from networks that block UDP. In `acme` or `files` mode,
  check that nothing between the browser and the server lets only HTTP
  through port 443, such as a firewall that inspects TLS.
- **Remote sessions connect only on the same network.** No relay is
  available: TURN is off, or the log says `every TURN relay port is in
  use`; widen the relay ports then (see [sizing the relay
  ports](#sizing-the-relay-ports)).
- **The website shows an error about missing downloads, or Agents don't
  update.** `check-config` reports what the downloads directory holds and
  whether the builds are signed.
- **The macOS installer says the server is still signing, or couldn't sign.**
  Signing and notarizing take a few minutes after a new release first starts.
  If it failed, the log says why (search for `Developer ID`); fix it and
  restart the server to try again.
