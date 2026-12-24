#!/usr/bin/env python3
"""Test that a packed server release upgrades the database of the one before it.

    python3 scripts/test-server-upgrade.py [--from <tarball>] [--postgres <url>] <tarball>

Runs the old release on an empty database, adds an administrator, a device and
one of most things an administrator sets up through its API, and stops it.
Then runs the new release on the same data and checks that it migrates it:
that everything is still there, the administrator's password and the device's
credential still work, a secret encrypted with the instance key still opens,
and no table lost rows. It also restores a backup the old release made with
the new one. With --postgres, it upgrades that database too, without counting
rows or restoring a backup; it must be empty and is left with the test's data.

Without --from, it downloads the newest release (see scripts/migrations.mjs)
for this machine's architecture.

It needs Linux and, without --from, Node.js. It installs nothing: both
releases run from a temporary directory on a free local port.
"""

import argparse
import hashlib
import http.client
import json
import platform
import secrets
import signal
import socket
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RELEASES = "https://github.com/gccody/MeshRMM/releases/download"
ORIGIN = "https://rmm.example.com"
ADMIN = "admin@example.com"
PASSWORD = "a long enough password"
SECRET = "kept across the upgrade"


class Failure(Exception):
    """What went wrong, for people to read."""


class Client:
    """Sends requests as the website, or with `token` as an Agent."""

    def __init__(self, port, token=None):
        self.port = port
        self.token = token
        self.cookie = None

    def send(self, method, path, body=None):
        headers = {}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        else:
            headers["Origin"] = ORIGIN
            headers["X-MeshRMM-Request"] = "1"
            if self.cookie:
                headers["Cookie"] = self.cookie
        if body is not None:
            body = json.dumps(body)
            headers["Content-Type"] = "application/json"
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            data = response.read()
            if cookie := response.getheader("Set-Cookie"):
                self.cookie = cookie.split(";")[0]
        finally:
            connection.close()
        if not 200 <= response.status < 300:
            raise Failure(f"{method} {path} answered {response.status}: {data.decode(errors='replace')}")
        return json.loads(data) if data else None

    def get(self, path):
        return self.send("GET", path)

    def post(self, path, body):
        return self.send("POST", path, body)

    def sign_in(self):
        self.post("/v1/auth/sign-in", {"email": ADMIN, "password": PASSWORD})


class Release:
    """An unpacked server tarball."""

    def __init__(self, tarball, directory):
        with tarfile.open(tarball) as archive:
            archive.extractall(directory, filter="data")
        (self.root,) = directory.iterdir()
        self.name = self.root.name
        self.binary = self.root / "bin/meshrmm-server"


class Instance:
    """A server's configuration and data, which one release after another runs."""

    def __init__(self, directory, database_url=None):
        directory.mkdir()
        self.directory = directory
        self.data = directory / "data"
        self.database_url = database_url
        self.passphrase = directory / "passphrase"
        self.passphrase.write_text("a passphrase for the test\n")
        self.passphrase.chmod(0o600)
        self.backups = directory / "backups"
        self.backups.mkdir(mode=0o700)
        self.log = directory / "server.log"
        self.process = None
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.port = listener.getsockname()[1]

    def configure(self, release):
        lines = [
            f'public_url = "{ORIGIN}"',
            f"data_dir = {json.dumps(str(self.data))}",
            'tls.mode = "proxy"',
            f'http.listen = "127.0.0.1:{self.port}"',
            "turn.enabled = false",
            f"downloads.dir = {json.dumps(str(release.root / 'share/meshrmm/downloads'))}",
        ]
        if self.database_url:
            # Without backups, which need PostgreSQL's own client programs in
            # the database's version.
            lines.append(f"database.url = {json.dumps(self.database_url)}")
        else:
            lines += [
                f"backups.passphrase_file = {json.dumps(str(self.passphrase))}",
                f"backups.directory = {json.dumps(str(self.backups))}",
            ]
        path = self.directory / "server.toml"
        path.write_text("\n".join(lines) + "\n")
        path.chmod(0o600)
        return path

    def run(self, release, *arguments):
        command = [release.binary, "--config", self.configure(release), *arguments]
        result = subprocess.run(command, capture_output=True, text=True, timeout=300)
        if result.returncode != 0:
            raise Failure(f"{release.name}: `{' '.join(arguments)}` failed:\n{result.stderr}")
        return result.stdout

    def start(self, release):
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(
                [release.binary, "--config", self.configure(release), "serve"],
                stdout=log,
                stderr=log,
            )
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise Failure(f"{release.name} stopped with status {self.process.returncode} as it started")
            try:
                if Client(self.port).get("/healthz")["status"] == "ok":
                    return
            except (OSError, http.client.HTTPException, Failure):
                pass
            time.sleep(0.2)
        raise Failure(f"{release.name} never became healthy")

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        status = self.process.wait(timeout=60)
        self.process = None
        if status != 0:
            raise Failure(f"the server stopped with status {status}")

    def close(self):
        if self.process and self.process.poll() is None:
            self.process.kill()
            self.process.wait()


def fill(instance, release):
    """Sets the server up through its API.

    Returns what `check` needs: the records made, each as its list's path, ID
    and name, and the device's ID and credential.
    """
    link = next(
        word
        for word in instance.run(release, "admin", "create-user", ADMIN).split()
        if "/reset#token=" in word
    )
    admin = Client(instance.port)
    admin.post(
        "/v1/auth/password-reset/complete",
        {"token": link.split("#token=")[1], "password": PASSWORD},
    )
    admin.sign_in()

    records = []

    def add(path, body, listed_at=None):
        body = {"name": f"Upgrade {len(records)}", **body}
        created = admin.post(path, body)
        # A deployment token comes with its bootstrap.
        identifier = created["id"] if "id" in created else created["token"]["id"]
        records.append((listed_at or path, identifier, body["name"]))
        return identifier

    company = add("/v1/companies", {})
    tag = add("/v1/tags", {"color": "blue"})
    add("/v1/roles", {"permissions": ["devices.view"], "all_companies": False, "company_ids": [company]})
    admin.post("/v1/invitations", {"email": "invited@example.com", "role_ids": ["administrator"]})
    script = add(
        "/v1/toolbox/scripts",
        {"language": "powershell", "body": "Get-Date", "shared": True},
        "/v1/toolbox",
    )
    channel = add("/v1/notification-channels", {"kind": "webhook", "url": "https://hooks.example.com/upgrade"})
    add(
        "/v1/alert-rules",
        {
            "severity": "warning",
            "condition": "disk_space",
            "threshold": 10,
            "threshold_unit": "percent",
            "target": "tags",
            "tag_ids": [tag],
            "channel_ids": [channel],
        },
    )
    add(
        "/v1/automation-policies",
        {
            "script_id": script,
            "run_as": "system",
            "target": "companies",
            "company_ids": [company],
            "trigger": "interval",
            "interval_minutes": 1440,
            "offline": "wait",
        },
    )
    add(
        "/v1/applications",
        {"sources": [{"source": "winget", "package_id": "Mozilla.Firefox"}]},
    )
    add(
        "/v1/report-schedules",
        {
            "template": "executive_summary",
            "target": "companies",
            "company_ids": [company],
            "period": "last_7_days",
            "frequency": "weekly",
            "weekday": 1,
            "time": "07:00",
            "time_zone": "Europe/London",
        },
    )
    add("/v1/deployment-tokens", {"company_id": company})
    admin.post(
        "/v1/update-rules",
        {"action": "block", "match": "update", "pattern": "KB5000001", "target": "all"},
    )
    admin.post(
        "/v1/custom-fields",
        {"key": "vault", "label": "Vault", "type": "secret", "applies_to": "both"},
    )
    admin.send("PUT", f"/v1/companies/{company}/custom-fields/vault", {"value": SECRET})

    installer = admin.post("/v1/agent-installers", {"platform": "windows-x64", "company_id": company})
    device = Client(instance.port, installer["install_token"]).post(
        "/v1/agent-installers/redeem",
        {"name": "Upgrade device", "redemption_key": secrets.token_hex(32), "platform": "windows"},
    )
    records.append(("/v1/agents", device["device_id"], "Upgrade device"))
    admin.post("/v1/device-tags", {"device_ids": [device["device_id"]], "add": [tag], "remove": []})
    admin.send("PUT", f"/v1/agents/{device['device_id']}/notes", {"body": "A note", "revision": 0})
    admin.post(
        "/v1/maintenance-windows",
        {
            "target": "devices",
            "device_ids": [device["device_id"]],
            "reason": "Upgrade",
            "duration_minutes": 1440,
        },
    )
    # The device is offline, so its part of the job waits across the upgrade.
    job = admin.post(
        "/v1/jobs",
        {
            "script_id": script,
            "run_as": "system",
            "target": "devices",
            "device_ids": [device["device_id"]],
            "offline": "wait",
            "wait_hours": 24,
        },
    )
    return {"records": records, "company": company, "device": device, "job": job["id"]}


def named(value, identifier):
    """The name of the object with `identifier` anywhere in a response."""
    if isinstance(value, dict):
        if value.get("id") == identifier:
            return value.get("name")
        value = list(value.values())
    if isinstance(value, list):
        for item in value:
            if (name := named(item, identifier)) is not None:
                return name
    return None


def check(instance, filled):
    """Checks that everything `fill` set up is there and works."""
    admin = Client(instance.port)
    admin.sign_in()
    for path, identifier, name in filled["records"]:
        found = named(admin.get(path), identifier)
        if found != name:
            raise Failure(f"GET {path} has {found!r} where {name!r} was")
    revealed = admin.post(f"/v1/companies/{filled['company']}/custom-fields/vault/reveal", {})
    if revealed["value"] != SECRET:
        raise Failure("the secret custom field changed")
    device = filled["device"]
    Client(instance.port, device["agent_token"]).post(
        f"/v1/agents/{device['device_id']}/update-check", {"version": "0.0.1"}
    )


def check_waiting_job(instance, filled):
    """Checks that the job still waits for the device in its company: a part
    whose company isn't the device's is missed when the device connects."""
    database = sqlite3.connect(instance.data / "meshrmm.db")
    try:
        part = database.execute(
            "SELECT state, company_id FROM job_devices WHERE job_id = ?", (filled["job"],)
        ).fetchone()
    finally:
        database.close()
    if part != ("waiting", filled["company"]):
        raise Failure(f"the waiting job's part became {part}")


def sqlite_rows(instance):
    """How many rows each table has, once nothing has the database open."""
    database = sqlite3.connect(instance.data / "meshrmm.db")
    try:
        broken = database.execute("PRAGMA foreign_key_check").fetchall()
        if broken:
            raise Failure(f"rows refer to others that are gone: {broken[:5]}")
        tables = database.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'"
        ).fetchall()
        return {
            table: database.execute(f'SELECT count(*) FROM "{table}"').fetchone()[0]
            for (table,) in tables
        }
    finally:
        database.close()


def restore(source, old, new, filled):
    """Restores a backup of `source` made by `old` on a new server with `new`."""
    backup = source.directory / "old.backup"
    source.run(old, "backup", "create", "--output", str(backup))
    instance = Instance(source.directory / "restored")
    try:
        instance.run(new, "restore", str(backup))
        instance.start(new)
        check(instance, filled)
        instance.stop()
    except BaseException:
        show_log(instance)
        raise
    finally:
        instance.close()


def upgrade(instance, old, new):
    """Fills `instance` on `old`, then runs `new` on a backup of it and on it."""
    instance.start(old)
    filled = fill(instance, old)
    check(instance, filled)
    instance.stop()
    before = None
    if not instance.database_url:
        before = sqlite_rows(instance)
        restore(instance, old, new, filled)
        print("a backup of the old release restores on the new one")

    print(instance.run(new, "check-config").strip())
    instance.start(new)
    check(instance, filled)
    instance.stop()
    if before is not None:
        check_waiting_job(instance, filled)
        after = sqlite_rows(instance)
        lost = [
            f"{table} ({count} rows before, {after[table]} after)"
            for table, count in before.items()
            if table in after and after[table] < count
        ]
        if lost:
            raise Failure(f"tables lost rows: {', '.join(lost)}")
        filled_tables = sum(count > 0 for count in before.values())
        print(f"{filled_tables} of {len(before)} tables had rows, and none lost any")


def show_log(instance):
    if instance.log.exists():
        lines = instance.log.read_text(errors="replace").splitlines()
        print("\n".join(["The server's log:", *lines[-40:]]), file=sys.stderr)


def download_base(directory):
    """The newest release, which this checkout must upgrade."""
    tag = subprocess.run(
        ["node", ROOT / "scripts/migrations.mjs", "base"], check=True, capture_output=True, text=True
    ).stdout.strip()
    arch = {"arm64": "aarch64"}.get(platform.machine(), platform.machine())
    name = f"meshrmm-server-{tag.removeprefix('v')}-linux-{arch}.tar.gz"
    print(f"Downloading {name}")
    path = directory / name
    urllib.request.urlretrieve(f"{RELEASES}/{tag}/{name}", path)
    with urllib.request.urlopen(f"{RELEASES}/{tag}/SHA256SUMS") as response:
        sums = dict(reversed(line.split()) for line in response.read().decode().splitlines())
    with path.open("rb") as file:
        if hashlib.file_digest(file, "sha256").hexdigest() != sums[name]:
            raise Failure(f"{name} doesn't match its SHA-256")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tarball", type=Path, help="the new release")
    parser.add_argument("--from", dest="base", type=Path, help="the old release's tarball")
    parser.add_argument("--postgres", help="also upgrade this empty PostgreSQL database")
    arguments = parser.parse_args()

    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        base = arguments.base or download_base(work)
        for name in ("old", "new"):
            (work / name).mkdir()
        old = Release(base, work / "old")
        new = Release(arguments.tarball, work / "new")

        databases = {"SQLite": None}
        if arguments.postgres:
            databases["PostgreSQL"] = arguments.postgres
        for name, url in databases.items():
            print(f"{name}: from {old.name} to {new.name}")
            instance = Instance(work / name, url)
            try:
                upgrade(instance, old, new)
            except BaseException:
                show_log(instance)
                raise
            finally:
                instance.close()
        print(f"{new.name} upgrades {old.name}.")


if __name__ == "__main__":
    # In order with the server's log on stderr, also into a file.
    sys.stdout.reconfigure(line_buffering=True)
    try:
        main()
    except Failure as failure:
        sys.exit(f"The upgrade failed: {failure}")
