# Releases

A MeshRMM release is one version of the server, the Agent and the viewer,
built and published together by the **Publish release** workflow
(`.github/workflows/native-release-build.yml`). Operators download it from
GitHub Releases or GHCR. No running server contacts either.

## What a release contains

- `meshrmm-server-<version>-linux-x86_64.tar.gz` and `…-linux-aarch64.tar.gz`,
  each holding:
  - `bin/meshrmm-server`: the server, statically linked against musl, with
    the website built in;
  - `share/meshrmm/downloads/`: the Windows Agent and viewer, the macOS Agent
    (universal) and viewer (Apple silicon), the Linux Agent and viewer for
    x64 and arm64, and `artifacts.json`, which lists
    each build with its SHA-256 (and for Windows its Authenticode digest) and
    release signature;
  - `libexec/meshrmm/rcodesign`, which signs the macOS builds with the
    company's Developer ID when its server is set up to (see
    [Code signing](#code-signing)), and its license in
    `share/doc/meshrmm/rcodesign/`;
  - `lib/systemd/system/meshrmm-server.service`,
    `etc/meshrmm/server.example.toml`, and `install.sh`, which installs or
    upgrades all of it.
- `SHA256SUMS` for the tarballs.
- The Docker image `ghcr.io/gccody/meshrmm-server:<version>` (and `:latest`),
  for `linux/amd64` and `linux/arm64`, with the same files.

The server serves each build at `/downloads/release/<file>` exactly as the
release shipped it, and at `/downloads/<file>` as the build to install, which
for macOS is the company's Developer ID build when the server signs them
(`/downloads/developer-id/<file>`), and for Windows the build signed with the
company's certificate when the server signs those
(`/downloads/authenticode/<file>`). It writes
`/downloads/update-manifest.json` from `artifacts.json` and the signed builds,
with every URL on its own `public_url`. Upgrading the server therefore
upgrades its Agents and viewers: Agents ask the server for their update at
startup and every six hours, and viewers check the manifest when a session
starts. An Agent gets the manifest from an update check that authenticates
it, so the server can offer a new release to some devices before others; see
[staged rollouts](devices.md#staged-rollouts). The server
refuses to start if a listed build is missing or doesn't match its SHA-256
(or its Authenticode digest), and logs a warning if a build isn't signed with
the release key it was built with.

## Code signing

Releases carry no code signing certificate. The Windows builds aren't
Authenticode signed, and the macOS builds are signed only ad hoc. A Developer
ID signature says who vouches for an app, and anyone can download a release,
so a release signed with the maintainer's Developer ID would let anyone deploy
a MeshRMM Agent under the maintainer's name, as attackers do with other remote
access tools.

Each company signs its own instead: with `downloads.macos_signing` set (see
[self-hosting](self-hosting.md#sign-the-macos-builds)), its server signs and
notarizes the macOS builds with the company's Developer ID when it first
starts a release, using the bundled rcodesign, and keeps them in
`<data_dir>/developer-id`. Until it finishes, the macOS installers answer 503.

With `downloads.windows_signing` set (see
[self-hosting](self-hosting.md#sign-the-windows-builds)), the server signs the
Windows Agent and viewer with the company's code signing certificate the same
way, in process with `crates/authenticode`, and keeps them in
`<data_dir>/authenticode`. It signs with a certificate file or Azure Trusted
Signing, and time-stamps each signature. Two attributes of the signature are
MeshRMM's own:

- the server's origin, which the certificate signs: a signed installer
  enrolls only with that server, and a signed Agent refuses a configuration
  that names another, so a company's signed Agent can't be pointed at
  another server by changing its configuration;
- in the Agent, an empty 2048-byte enrollment slot outside what the
  certificate signs. The website writes each installer's enrollment there
  instead of appending it, so the installer people download keeps a valid
  signature, and the installer installs itself with the slot emptied again,
  byte for byte the build the server signed.

Their OIDs are under 1.2.840.113556.1.8000.2554.12816.27760.60878.18099.35040.12468110.14239216,
derived from a UUID of MeshRMM's as Microsoft describes for private OIDs (`.1`
the origin, `.2` the slot): Windows takes a signature with an OID whose
numbers don't fit 32 bits, such as a UUID's under 2.25, for no signature.

## Release signatures

Every Agent and viewer build embeds the release public keys from
`release.json`: `signing_public_key`, whose private key signs releases, and
`spare_public_key`, if there is one, whose private key is kept offline to
[take over](#if-the-release-key-is-lost-or-stolen). Before installing an
update, it checks that the manifest entry carries a valid signature from either
key over
`meshrmm-release-v1\n<target>\n<version>\n<sha256>\n`, or for a Windows build
`meshrmm-release-authenticode-v1\n<target>\n<version>\n<authenticode-sha256>\n`
(see `signed_message` in `crates/self-update`). Each server writes its own
manifest, but no server can sign one, so:

- a viewer can take updates from whichever server its dashboard link names,
  including one an attacker controls, without risk of running the attacker's
  code (it also asks before it [connects to a server it hasn't used
  before](remote-sessions.md#starting-and-ending));
- the signature covers the version, so an old build can't be offered as a new
  one;
- Agents refuse updates that were changed in a server's downloads directory.

A Windows build's release signature covers its Authenticode digest: the
SHA-256 of the file without its checksum, its certificate table and the
table's entry in the header, with an unsigned file padded with zeros to a
multiple of 8 bytes, as Authenticode signs it. Adding a signature doesn't
change that digest, so the release signature covers a company's signed build
as well as the release's, however often the company's certificate changes. A
Windows Agent or viewer checks that its update has the digest the release key
signed, and that Windows trusts the signature of a signed update
(`WinVerifyTrust`, without revocation checks). An Agent is signed when its
signature names a MeshRMM server; one that is takes only the build its server
signed, signed for its server, so it stays signed, and an unsigned one takes
that build too, once its own server offers it. The viewer connects to any
server, so it keeps its signer instead: a signed viewer takes only a build
signed with a certificate for its own certificate's subject, as both MeshRMM
and Windows read the signature, and an unsigned one only the release's
unsigned build. A signature the Agent or viewer can't read counts as none, so
that it doesn't stop the app or its updates.
`scripts/release-artifacts.mjs` computes the digest as `crates/authenticode`
does.

Signing a macOS build changes it, so the release signature doesn't cover a
company's Developer ID builds. A macOS Agent or viewer signed with a
Developer ID therefore trusts its team's signature instead: it takes only the
manifest's `developer_id` build, and installs it only if `codesign` confirms
that it's the same app (`com.meshrmm.agent` or `com.meshrmm.remote`) signed
with a Developer ID issued to the same team, and that its bundle version is
the version offered. Only that team can sign such a build, so this protects
against a hostile server as the release signature does. An ad-hoc signed
Mac app keeps taking the release build and checking the release signature,
because anyone can make an ad-hoc signature. It can't move to a Developer ID
build by updating; reinstall it from the server.

The workflow signs with the private key in the `MESHRMM_RELEASE_SIGNING_KEY`
secret. The `sign` job, which runs only on `main`, signs each build, so builds
from other branches stay unsigned. The spare never goes on GitHub until it
takes over.

### Make the spare key

Do this on a computer you trust, not in CI:

```sh
node scripts/release-artifacts.mjs generate-key ~/meshrmm-spare-key.pem   # prints the public key
```

1. Put the printed public key in `release.json` as `spare_public_key`, with
   the `version` of the next release: a change to the file starts the release
   workflow, which needs a new version.
2. Keep the file offline, in two places that don't fail together, such as a
   password manager and an encrypted USB drive. Then delete it from the
   computer. Keep a copy of the signing key the same way: GitHub never shows a
   secret again.
3. Check each stored copy now, and once in a while:

   ```sh
   node scripts/release-artifacts.mjs check-key <file>   # "This is the spare key."
   ```

Only Agents and viewers that have installed a release with the spare trust it,
so the spare must be in a release before it's needed. Those from 0.8.0 and
before trust only the signing key.

### If the release key is lost or stolen

The spare becomes the signing key, and a new spare takes its place:

1. If the key was stolen, first close the way it was taken: check who can
   change the repository, its workflows and the `production` environment.
2. Make a new spare as above.
3. In `release.json`, move `spare_public_key`'s value to `signing_public_key`,
   replacing the old key, put the new spare's public key in `spare_public_key`,
   and increase `version`.
4. Replace the `MESHRMM_RELEASE_SIGNING_KEY` secret with the old spare's
   private key.
5. Publish the release. Installed Agents and viewers accept it, because they
   trust the old spare, and once on it they no longer trust the old key.
6. If the key was stolen, tell every operator to upgrade at once. Until an
   Agent or viewer has updated, it still accepts what the stolen key signs. An
   Agent takes updates only from its own server, but a viewer takes them from
   whichever server a link names, so technicians should open no link they
   weren't expecting.

The workflow refuses a release signed with a key that the latest release's
Agents and viewers don't trust, since they couldn't update to it. Operators may
skip releases, but not across two key changes: their devices must first update
to a release between the two. An Agent or viewer that doesn't trust the key a
release is signed with has to be reinstalled from the server.

## One-time GitHub setup

In **Settings → Environments → production**:

- Add the secret `MESHRMM_RELEASE_SIGNING_KEY`: the PKCS #8 PEM private key
  whose public key is in `release.json` as `signing_public_key`.
- Under **Deployment branches and tags**, allow only `main`.

The workflow needs no code signing certificate.

The workflow pushes the Docker image with the run's own token. After the first
push, make the `meshrmm-server` package public under the repository's
**Packages** settings.

## Publish a release

1. Change `version` in `release.json` to a higher semantic version.
2. Open a pull request into `main` and squash-merge it after the checks pass.
3. Watch the **Publish release** workflow in the Actions tab.

The workflow:

1. runs CI and checks that the version increased and isn't published yet, and
   that the latest release's Agents and viewers trust the key that signs it;
2. builds the Windows Agent and viewer, the ad-hoc signed macOS Agent and
   viewer, the Linux Agent and viewer, and the server for x86_64 and aarch64
   Linux, in parallel;
3. signs the Agent and viewer builds (the Windows builds by their
   Authenticode digest) and writes `artifacts.json`;
4. packs both tarballs with rcodesign (a pinned release, checked against its
   SHA-256), installs the x86_64 one on the runner and runs it under systemd,
   and runs the Docker image, checking that each serves every build, and
   upgrades the last release's SQLite and PostgreSQL databases with it (from
   1.0.0 on; see [the upgrade test](development.md#upgrade-test));
5. pushes the Docker image and creates the `v<version>` GitHub release.

A run on another branch (**Run workflow** with that branch selected) does
steps 1, 2 and 4 with unsigned builds and publishes nothing, which tests a
release before merging.

## Retry or recover

If a transient failure occurs, open the failed run and use **Re-run failed
jobs**. A manual run on `main` publishes the current version if no release
has that version yet and it isn't older than the latest release. Each run keeps
the platform builds for 14 days and the packed release for 30 days.

## Local and development builds

`scripts/build-agent.ps1`, `scripts/build-remote.ps1`,
`scripts/build-agent-macos.sh` and `scripts/build-remote-macos.sh` put their
builds in `dist/downloads/` and update `dist/downloads/artifacts.json`. Point
a development server's `downloads.dir` at that directory to serve them.

Without a signing key the builds are unsigned. The server still serves them
to install, but installed Agents and viewers won't update to them. To test
updates end to end, make a development key and build with it on both sides:

```sh
node scripts/release-artifacts.mjs generate-key ~/meshrmm-dev-key.pem   # prints the public key
export MESHRMM_RELEASE_PUBLIC_KEY=<printed public key>   # builds embed this key
export MESHRMM_RELEASE_SIGNING_KEY="$(cat ~/meshrmm-dev-key.pem)"   # builds are signed with it
```

The Agents, viewers and server built this way trust only that key, so they
won't update to real releases.

`scripts/package-server.sh` packs a tarball from a server binary and a
downloads directory, on Linux. `scripts/test-server-package.sh` installs and
runs one, which changes the machine it runs on, so it's meant for CI.
`scripts/test-server-package-local.sh` builds, packs and tests a release on
your own machine with Docker instead; see
[development](development.md#checks).
