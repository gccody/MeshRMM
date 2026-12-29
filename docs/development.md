# Development

Building MeshRMM from source, running it locally, and checking a change.
MeshRMM is in heavy development: change APIs, wire protocols and configuration
formats freely, and don't add compatibility paths for old versions. The
database is the exception: every change to it is a new
[migration](#database-migrations) (see `AGENTS.md`).

## Prerequisites

- **rustup.** The first `cargo` command in the repository installs the
  toolchain pinned in `rust-toolchain.toml`, with Clippy and rustfmt. A
  `cargo` that rustup doesn't manage, such as Homebrew's, ignores that file;
  put rustup's first in `PATH`.
- **CMake and a C compiler**, which build the bundled libopus audio codec. On
  Windows the Visual Studio C++ build tools provide the compiler, and their
  "C++ CMake tools for Windows" component provides CMake.
  `scripts\use-cmake.ps1`, which the build scripts dot-source, finds it with
  `vswhere` when `cmake` isn't on `PATH`; dot-source it yourself before
  running `cargo` directly.
- **Node.js 22.13 or newer**, for the website and the release scripts.
- For the Agent and the Windows viewer: Windows 10 version 1903 or newer.
  For video at full speed, a GPU and driver with Media Foundation hardware
  H.264 encode and decode and D3D11 NV12 video processing; without one, video
  falls back to software H.264. H.265 and 4:4:4 are used when both ends have
  them.
- For the macOS viewer: macOS 12 or newer. For the macOS Agent: 12.3 or
  newer.
- For the Linux Agent and viewer: `cargo-zigbuild` and zig, which build them
  against glibc 2.28 from Linux or macOS, and `nasm` for OpenH264's x86
  assembly (without it OpenH264 builds slower C code). The Agent runs on
  Linux with systemd. It encodes video with NVENC when NVIDIA's proprietary
  driver (520 or later) is installed, with VA-API on Intel and AMD GPUs,
  loading either's libraries at runtime, and with OpenH264 otherwise;
  building needs none of them. The viewer needs a desktop session (X11 or Wayland)
  with a Vulkan or OpenGL ES 3 driver; it loads the desktop's libraries when
  it runs, so building it needs none of their development packages.
- For the server: Linux to run a release, though it builds and runs on macOS
  for development. PostgreSQL is optional, and so is Docker, which only the
  packaging test uses.

Every check below runs on your own machines, with no account anywhere. Builds
download their dependencies (crates, npm packages and, for packaging,
rcodesign and Docker base images); the tests reach nothing outside the
machine they run on.

## What builds where

| Target | Windows | macOS | Linux |
|---|---|---|---|
| `meshrmm-agent` | yes | yes | yes (also cross-built from macOS) |
| `meshrmm-remote` (viewer) | yes | yes | yes (also cross-built from macOS) |
| `meshrmm-server` | not supported | development only | yes |
| `dashboard/` | yes | yes | yes |

`cargo build` and `cargo test` without `-p` cover the Agent and the viewer
only. Name the server: `cargo build -p meshrmm-server`.

The release workflow and the build scripts below use the `dist` profile:
`release` plus link-time optimization across crates, about twice as long to
build and a fifth smaller. For a quick optimized build to test, use
`cargo build --release`. Both strip symbols, so a panic reports its message,
file and line, but a `RUST_BACKTRACE` backtrace has no function names.

On Linux, debug builds keep their debuginfo in `.dwo` files in `target/`
rather than in each binary (`.cargo/config.toml`), so a debug binary copied
to another machine has no line numbers in its backtraces. `target/` keeps
every build it has ever made, and grows by gigabytes as dependencies change:
`cargo sweep --time 14` (from `cargo install cargo-sweep`) removes what
hasn't been used in two weeks, and `cargo clean` everything.

## Run a server locally

`MESHRMM_DATA_DIR=/tmp/meshrmm cargo run -p meshrmm-server` runs a server as a
new install starts, with its own certificate, on port 8443 or the next free one
(see [first run](self-hosting.md#first-run)).

To work on the website, build it, then run the server in proxy mode with a throwaway data
directory. [The website's README](../dashboard/README.md#local-development)
has the `server.toml`, and the Vite dev server that proxies to it and
presents the server's origin so the same-origin checks pass.

```sh
cd dashboard && npm ci && npm run build && cd ..
cargo run -p meshrmm-server -- -c server.toml   # logs the first-run setup link
```

A debug server reads `dashboard/dist` when it starts; a release build embeds
it. A server built before the website has no pages, and says so at startup.

To serve local Agent and viewer builds, set `downloads.dir` to
`dist/downloads` (see below). Agents and viewers accept only HTTPS with TLS
1.3 and a certificate the operating system trusts, so a device needs a real
name and certificate for the server, or a development CA it trusts.

## Build the Agent and the viewer

These scripts read the version from `release.json`, put the build in
`dist/downloads/`, and describe it in `dist/downloads/artifacts.json`, deleting
any builds there of another version:

```powershell
& .\scripts\build-agent.ps1      # also dist\agent\
& .\scripts\build-remote.ps1     # also dist\remote\
```

```sh
sh scripts/build-agent-macos.sh    # universal; also dist/agent-macos/
sh scripts/build-remote-macos.sh   # this Mac's architecture; also dist/remote-macos/
sh scripts/build-agent-linux.sh    # x64 and arm64, from Linux or macOS
sh scripts/build-remote-linux.sh   # x64 and arm64, from Linux or macOS
```

The builds are unsigned unless `MESHRMM_RELEASE_SIGNING_KEY` holds a key. A
server serves unsigned builds to install, but installed Agents and viewers
won't update to them. To test updates end to end, make a development key;
see [releases](releases.md#local-and-development-builds).

### Windows

To try Agent changes on a computer that is already enrolled, without
publishing anything:

```powershell
& .\scripts\install-agent-local.ps1
```

It builds the checkout, asks for UAC, keeps the installed configuration,
replaces the service's executable, and checks the installed hash and that
signaling reconnects. If installation or startup fails it restores the
timestamped backup. Restarting the service interrupts a live session.
`-SkipBuild` installs an existing `target\release\meshrmm-agent.exe`. Results
and a copy of the log go under `dist\`. Automatic updates stay on, so a newer
release on the device's server can replace the local build.

`meshrmm-agent.exe --console --config agent.json` runs the Agent in the
current session instead of as a service. Ctrl+Alt+Del, desktop switches and
background mode need the installed service.

For the viewer, open `dist\remote\meshrmm-remote.exe` once. Like a
downloaded viewer, it installs itself over the installed one (see
[remote sessions](remote-sessions.md#installing-the-viewer)), with a
`remote.json` beside it if there is one.

### macOS

```sh
sh scripts/install-remote-macos.sh
```

builds and signs a release-mode viewer, closes a running one, installs it in
`~/Applications/MeshRMM Remote.app` and registers website links. It writes a
`remote.json` with `auto_update` set to `false`, so a release can't replace
the local build; reinstall a release to get updates back. An existing install
is kept in a `.meshrmm-backup.*` folder under `~/Applications`.
`sh scripts/build-remote-macos.sh --local` makes the same bundle without
installing it; opening it installs it as a downloaded viewer does (see
[remote sessions](remote-sessions.md#installing-the-viewer)).

The macOS build scripts sign with the keychain's Developer ID Application
certificate, which keeps the Agent's privacy permissions across rebuilds. If
the keychain holds several, set `MESHRMM_CODESIGN_IDENTITY` to the one to
use. Set it to `-` for an ad-hoc signature, as the release workflow does;
then the permissions reset on every build, and an installed Agent signed by
a team refuses to update to it. Locally built apps aren't quarantined, so
they need no notarization.

### Linux

To try Agent changes on an enrolled Linux computer, copy a build over the
installed one and restart the service:

```sh
sudo install -m 755 meshrmm-agent-linux-x64 /opt/meshrmm/meshrmm-agent
sudo systemctl restart meshrmm-agent
```

`meshrmm-agent --console --config agent.json` runs the Agent in the current
desktop session instead; see [Linux Agent](linux-agent.md#development).

For the viewer, `cargo build -p meshrmm-remote` and open
`target/debug/meshrmm-remote` once: like a downloaded viewer, it installs
itself over the installed one (see
[remote sessions](remote-sessions.md#installing-the-viewer)), so the next
**Connect** in the website opens the new build. The platform code is in
`remote/src/platform/linux/`: winit for the windows, wgpu for the video and
egui for the toolbar, menus and dialogs, which it draws from the same
`remote/src/toolbar.rs` model as the other viewers.

## Checks

CI (`.github/workflows/ci.yml`) runs each of these only when a path it
depends on changed. Run the ones your change touches.

On Windows, for the Agent, the viewer and the shared crates:

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --exclude meshrmm-server --all-targets -- -D warnings
cargo test --locked --workspace --exclude meshrmm-server
```

On macOS, for the viewer, the macOS Agent and the shared transport:

```sh
cargo clippy --locked -p meshrmm-remote -p meshrmm-agent -p meshrmm-session-transport --all-targets -- -D warnings
cargo test --locked -p meshrmm-remote -p meshrmm-agent -p meshrmm-session-transport
```

On Linux, for the Linux Agent, the viewer and their session services (the
viewer's tests need no display):

```sh
cargo clippy --locked -p meshrmm-agent -p meshrmm-remote -p meshrmm-session-transport -p meshrmm-file-transfer -p meshrmm-clipboard -p meshrmm-audio -p meshrmm-chat --all-targets -- -D warnings
cargo test --locked -p meshrmm-agent -p meshrmm-remote -p meshrmm-file-transfer -p meshrmm-clipboard -p meshrmm-audio -p meshrmm-chat
```

From a Mac, Clippy can check the Linux build through cargo-zigbuild, which
has no Clippy command of its own:

```sh
RUSTC_WORKSPACE_WRAPPER=$(rustup which clippy-driver) \
CLIPPY_ARGS=-D__CLIPPY_HACKERY__warnings__CLIPPY_HACKERY__ \
cargo zigbuild -p meshrmm-agent --target x86_64-unknown-linux-gnu.2.28 --all-targets
```

For the server:

```sh
cargo clippy --locked -p meshrmm-server -p meshrmm-turn-stream --all-targets -- -D warnings
cargo test --locked -p meshrmm-server -p meshrmm-turn-stream
python3 -m unittest discover -s scripts/tests -v
node --test scripts/*.test.mjs
```

The server's integration tests start it in-process and drive its HTTP and
WebSocket APIs with fake Agents and viewers and a fake identity provider.
They are one test binary, `server/tests/integration/`, with a module per
area, since each binary links the whole server; run one area's tests with
`cargo test -p meshrmm-server --test integration files::`.
They run on SQLite, and also on PostgreSQL when `MESHRMM_TEST_POSTGRES_URL`
names a server where they may create databases, for example
`postgres://postgres:postgres@localhost:5432/postgres`. Without it they skip
PostgreSQL, except in CI, which runs both. To run both yourself:

```sh
sh scripts/test-server-postgres.sh   # arguments go to cargo test
```

It starts a throwaway PostgreSQL in a temporary directory, which needs only
PostgreSQL's `initdb` and `pg_ctl` installed, and removes it afterwards.

Each test starts a server of its own in a temporary directory, and that
server syncs its key, its database and each checkpoint to the disk. On a real
disk those waits are most of the tests' time, so on Linux keep the
directories in memory: `TMPDIR=/dev/shm cargo test --locked -p
meshrmm-server` takes about half as long. The script above and CI do that
already, and CI keeps its PostgreSQL's data in memory as well.

`tests/integration/schema_parity.rs` checks that the two backends' migrations make the
same tables and columns; change both `server/migrations/sqlite` and
`server/migrations/postgres` together, in a new
[migration](#database-migrations).

The fuzz targets in `fuzz/` need nightly Rust and cargo-fuzz; see
[fuzzing](fuzzing.md). CI checks that they build, and fuzzes each day.

`scripts/check-transport-security.py` checks the TLS a running server offers,
a development server on your machine included; see
[transport security](transport-security.md#checking-a-servers-tls).

For the website and the marketing page:

```sh
(cd dashboard && npm ci && npm run verify)   # typecheck, lint, build, tests
node --test site/*.test.mjs
```

The [dashboard checks](../dashboard/README.md#checks) include separate
browser tests for first-run setup, enrollment, navigation and a live remote
session, plus a fleet benchmark. They use an existing Chromium and Playwright.

Windows-only code doesn't compile on a Mac, so macOS Clippy says nothing
about it. `cargo xwin clippy --target x86_64-pc-windows-msvc --workspace
--exclude meshrmm-server --all-targets -- -D warnings` type-checks it from a
Mac (it needs `cargo-xwin` and `ninja`); the tests still need Windows.

Packaging has its own CI job, which builds the static server, packs it with
stand-ins for the Agent and viewer builds, installs and runs both the
tarball and the Docker image, and [upgrades the last
release](#upgrade-test). To install and run them on your machine, on macOS or
Linux with Docker and `cargo-zigbuild`:

```sh
sh scripts/test-server-package-local.sh                  # stand-in builds
sh scripts/test-server-package-local.sh dist/downloads   # your own builds
```

It installs the tarball in a disposable container that runs systemd, so
nothing is installed on your machine, and leaves the release in
`dist/package-test` and the image as `meshrmm-server:package-test`. Don't run
`scripts/test-server-package.sh` without `--image` yourself: it installs the
server on the machine it runs on.

### Before a release

Use a disposable server and test computers with no unsaved work. Record the
build, OS, viewer, monitor sizes, network path shown in F12 and any skipped
checks. Repeat the following in the browser and installed viewer.

1. Enroll a computer, then another with the same name. Check that the
   connection opens the intended computer. Test an expired command and a
   refused clipboard write. Verify that a rejected session stays closed.
2. Time the first picture and switch between two monitors and the combined
   view. Close and reopen the same device, then try a different account.
   Verify the selected monitor and picture settings stay with the right
   device and account.
3. Repeat on a direct link and over the relay. Interrupt the network,
   restart the server, and try to connect a second viewer. Check that input
   works after recovery and that the busy response leaves the first session
   alone. Cancel a large transfer halfway through, resend it and compare
   the file with the source.
4. On a Windows test machine with the service installed, verify an ordinary
   restart, a [Safe Mode restart](maintenance-controls.md#restart-and-safe-mode)
   and a return to a normal boot. Keep console access independent of the Agent.
5. Keep a moving desktop connected for 24 to 72 hours. Sample frame progress,
   memory and connection state over time. Record interruptions and the time
   until video and input resume. A short smoke test doesn't cover this check.

### Database migrations

Every release from 0.8.1 on migrates the database of those before it. A
migration that a release shipped can't change, not even in a comment, because
a server refuses to start on a database that had it applied as it was: put
each change in a new migration with the next number, for both backends. One
that no release has shipped yet can still change. `node
scripts/migrations.mjs check`, which CI runs, compares them with the latest
release's.

A new column is empty in the rows that are already there. If the server would
take that for something else, fill it in the same migration, as
`0002_after_0_8_1.sql` does, and test that with rows made before it
(`tests/integration/migrations.rs`).

### Upgrade test

`scripts/test-server-upgrade.py` runs the last release on an empty database,
fills it through the API, and then runs a new one on the same data. It checks
that nothing is lost, that the administrator's password, a device's credential
and an encrypted secret still work, and that the new release restores a backup
the old one made. It installs nothing, and needs Linux and Node.js:

```sh
python3 scripts/test-server-upgrade.py dist/package-test/meshrmm-server-*.tar.gz
```

It downloads the latest release. `--from <tarball>` names another one, and
`--postgres <url>` also upgrades that PostgreSQL database, which must be
empty, though without restoring a backup or counting its rows.

The script's `fill` talks to the old release, so once a release has a new
table, add there what puts a row in it: a migration that works on an empty
table can still fail on one with rows.

## Hardware and desktop tests

Tests that need a GPU, a real desktop or Session 0 are `#[ignore]`d. Run them
by name when you change what they cover. Run them from the logged-in Windows
desktop: an SSH session alone has no composited desktop to capture.

Capture and encoding (`meshrmm-remote-screen`):

```powershell
.\scripts\benchmark-capture.ps1   # animated window, 10 s, prints FPS and latency; needs 30 FPS
cargo test -p meshrmm-remote-screen --release hardware_encode_1440p60 -- --ignored --nocapture
cargo test -p meshrmm-remote-screen all_monitors_stream_and_switch_back -- --ignored --nocapture
cargo test -p meshrmm-remote-screen every_display_produces_keyframes -- --ignored --nocapture
cargo test --release -p meshrmm-remote-screen software -- --ignored --nocapture
```

`hardware_encode_1440p60` isolates conversion and encoding from capture.
`all_monitors_stream_and_switch_back` needs two monitors, and
`every_display_produces_keyframes` a portrait one. The last line is the
software H.264 encoder.

Input blocking, blackout and the wallpaper and window-drag settings, which
briefly block input, cover the monitors and change desktop settings:

```powershell
cargo test -p meshrmm-agent live_ -- --ignored --nocapture --test-threads=1
```

GNOME's screen capture and the password prompt check on Linux. Each capture
test says which session it needs; a `gnome-shell --headless` under
`dbus-run-session`, with PipeWire and WirePlumber running, is enough:

```sh
cargo test -p meshrmm-agent two_monitors_send -- --ignored --nocapture
cargo test -p meshrmm-agent a_monitor_joining -- --ignored --nocapture
cargo test -p meshrmm-agent an_application_without_password_fields -- --ignored --nocapture
```

Recording, checked against FFmpeg (the fixtures are described in
`remote/tests/fixtures/README.md`):

```sh
FFMPEG=/path/to/ffmpeg cargo test -p meshrmm-remote ffmpeg_decodes -- --ignored
```

`scripts/test-helper-isolation.ps1` suspends one helper of an installed Agent
for a while, to check that the rest of a live session keeps working; see
[architecture](architecture.md#isolation-rules).

### Session 0 tests

The [background mode](background-mode.md) tests are in
`agent/src/remote/background/tests`, `agent/src/remote/background/input_tests`
and `agent/windows/remote-screen/src/background.rs`. Each must run in its own
SYSTEM process in Session 0, with no background workspace open, for example
from a scheduled task that runs the test executable as SYSTEM. Stop the
MeshRMM service first if the device runs one. The tests start the built-in
tools from the Agent executable named by `MESHRMM_BACKGROUND_TEST_AGENT`, such
as `target\release\meshrmm-agent.exe`. They write their screenshots as `.bmp`
files to `MESHRMM_BACKGROUND_PROOF_DIR`, or else to that process's temporary
directory.

- `remote::background::tests::session_zero_gui`: the launcher, text and
  PowerShell keyboard input, Registry Editor rendering, H.264 output, and
  cleanup.
- `task_manager_opens_in_background` and `file_browser_opens_in_background`:
  the built-in tools.
- `stable_taskbar_and_management_caption` and
  `retained_windows_survive_refresh_budget_and_close`: capture stability.
- `remote::background::input_tests`: menus, right-click menus,
  double-clicks, scrollbars and the wheel, on test windows, Registry Editor,
  Services and Disk Management.

## Releasing

Increase `version` in `release.json` and squash-merge into `main`. See
[releases](releases.md).
