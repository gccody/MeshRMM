use std::collections::BTreeMap;
use std::io::{Read, Seek};

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(windows)]
pub mod windows;

use anyhow::{Context, bail};
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MANIFEST_SCHEMA_VERSION: u32 = 4;
pub const CURRENT_VERSION: &str = env!("MESHRMM_RELEASE_VERSION");
/// The release keys: the Ed25519 keys, in hexadecimal and separated by a
/// comma, one of which every release this build updates to must be signed
/// with. The first signs releases; the second, if there is one, is a spare
/// kept offline, which takes over if the first is lost or stolen (see
/// docs/releases.md). Servers only pass the signatures on, so a server can
/// offer an update but cannot forge one.
const RELEASE_PUBLIC_KEYS: &str = env!("MESHRMM_RELEASE_PUBLIC_KEYS");
pub const AGENT_WINDOWS_X64: &str = "agent-windows-x64";
pub const AGENT_WINDOWS_ARM64: &str = "agent-windows-arm64";
/// The universal (Apple silicon and Intel) macOS Agent.
pub const AGENT_MACOS: &str = "agent-macos";
pub const AGENT_LINUX_X64: &str = "agent-linux-x64";
pub const AGENT_LINUX_ARM64: &str = "agent-linux-arm64";
pub const CLIENT_WINDOWS_X64: &str = "client-windows-x64";
pub const CLIENT_MACOS_X64: &str = "client-macos-x64";
pub const CLIENT_MACOS_ARM64: &str = "client-macos-arm64";
pub const CLIENT_LINUX_X64: &str = "client-linux-x64";
pub const CLIENT_LINUX_ARM64: &str = "client-linux-arm64";
/// The Windows targets. The release key signs each one's Authenticode
/// digest rather than its SHA-256 (see [`signed_message`]). Signing a build
/// with a code signing certificate doesn't change that digest, so the
/// release signature covers the build a company's server signs as well as
/// the release's own.
pub const WINDOWS_TARGETS: &[&str] = &[AGENT_WINDOWS_X64, AGENT_WINDOWS_ARM64, CLIENT_WINDOWS_X64];

pub fn is_windows_target(target: &str) -> bool {
    WINDOWS_TARGETS.contains(&target)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub releases: BTreeMap<String, Release>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub url: String,
    /// The SHA-256 of the file at `url`.
    pub sha256: String,
    /// For a Windows target, the build's Authenticode digest (see
    /// `meshrmm_authenticode::image_digest`) in hexadecimal, which the
    /// release signature covers instead of `sha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticode_sha256: Option<String>,
    /// The release key's Ed25519 signature of [`signed_message`], in
    /// hexadecimal. A server whose downloads are unsigned leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// For a macOS target, the same build signed with the server operator's
    /// Developer ID, once the server has signed it. The release key doesn't
    /// vouch for it; the operator's code signature does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_id: Option<Build>,
    /// For a Windows target, the same build signed with the company's code
    /// signing certificate, once the server has signed it. Its Authenticode
    /// digest is the release's, so the release signature covers it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticode: Option<Build>,
}

/// A download and its SHA-256.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Build {
    pub url: String,
    pub sha256: String,
}

/// A Windows app choosing and checking its update (see
/// [`Release::windows_download`] and [`Release::verify_windows_build`]).
#[derive(Clone, Copy, Debug)]
pub enum WindowsApp<'a> {
    /// An Agent of the server at `origin`. It's `signed` when its own
    /// signature names a MeshRMM server, which it has checked is `origin`;
    /// a signature it can't read counts as none. Its server controls it
    /// anyway, so it takes any certificate that server signs with, as long
    /// as Windows trusts it.
    Agent { origin: &'a str, signed: bool },
    /// A viewer, and the subject of the certificate it's signed with (the
    /// encoded Name), if it's signed with one it can read. It works with
    /// whichever server a technician opens it for, so a signed viewer takes
    /// only a build signed for the same subject, and an unsigned one only
    /// the release's own build: no server can make it another publisher's.
    Viewer { signer: Option<&'a [u8]> },
}

impl WindowsApp<'_> {
    fn is_signed(&self) -> bool {
        match self {
            Self::Agent { signed, .. } => *signed,
            Self::Viewer { signer } => signer.is_some(),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Agent { .. } => "Agent",
            Self::Viewer { .. } => "viewer",
        }
    }

    /// What Windows must make of a build [`Release::verify_windows_build`]
    /// took, which returned its `signature`: a signed build must be one
    /// Windows trusts, and a signed viewer takes it only if the certificate
    /// Windows found it signed with has the viewer's own subject. An
    /// unsigned viewer takes no signed build. `trust` asks Windows (see
    /// `windows::verify_trust`) and returns that certificate's subject; it
    /// runs only for a signed build. Windows may pick another certificate
    /// than this crate read, should a signature name two, so this checks the
    /// one Windows shows.
    pub fn check_trust(
        &self,
        signature: Option<&meshrmm_authenticode::Signature>,
        trust: impl FnOnce() -> anyhow::Result<Vec<u8>>,
    ) -> anyhow::Result<()> {
        let Some(signature) = signature else {
            return Ok(());
        };
        if let Self::Viewer { signer: None } = self {
            bail!(
                "the update is signed by {}, and this viewer, which isn't signed, takes only the release's own build",
                signature.signer.name
            );
        }
        let subject = trust()?;
        match self {
            Self::Viewer { signer: Some(own) } if *own != subject => bail!(
                "Windows finds the update signed by another certificate subject than this viewer's"
            ),
            _ => Ok(()),
        }
    }
}

impl UpdateManifest {
    pub fn parse(contents: &[u8]) -> anyhow::Result<Self> {
        let manifest: Self = serde_json::from_slice(contents).context("invalid update manifest")?;
        if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
            bail!(
                "unsupported update manifest schema {}",
                manifest.schema_version
            );
        }
        Ok(manifest)
    }

    /// The release of `target` newer than `current_version`, if the manifest
    /// offers one. An offered release that isn't signed with the release key
    /// is an error.
    pub fn newer_release(
        &self,
        target: &str,
        current_version: &str,
    ) -> anyhow::Result<Option<Release>> {
        self.newer_release_with_keys(target, current_version, &release_keys())
    }

    fn newer_release_with_keys(
        &self,
        target: &str,
        current_version: &str,
        keys: &[VerifyingKey],
    ) -> anyhow::Result<Option<Release>> {
        let Some(release) = self.releases.get(target) else {
            return Ok(None);
        };
        release.validate_with_keys(target, keys)?;
        Ok(is_newer(&release.version, current_version)?.then(|| release.clone()))
    }

    /// For a macOS app signed with a Developer ID: the build of `target`
    /// newer than `current_version` that the server signed with its
    /// operator's Developer ID, as a release without a release signature.
    /// The caller must check that the build's code signature names its own
    /// identifier and team (see `macos::verify_developer_id`) before running
    /// it. A newer release without such a build is an error, because the app
    /// can't update until the server signs it.
    pub fn newer_developer_id_release(
        &self,
        target: &str,
        current_version: &str,
    ) -> anyhow::Result<Option<Release>> {
        let Some(release) = self.releases.get(target) else {
            return Ok(None);
        };
        if !is_newer(&release.version, current_version)? {
            return Ok(None);
        }
        let build = release.developer_id.as_ref().with_context(|| {
            format!(
                "the server offers {target} {} only without a Developer ID signature; it may still be signing it",
                release.version
            )
        })?;
        validate_build(&build.url, &build.sha256)?;
        Ok(Some(Release {
            version: release.version.clone(),
            url: build.url.clone(),
            sha256: build.sha256.clone(),
            authenticode_sha256: None,
            signature: None,
            developer_id: None,
            authenticode: None,
        }))
    }
}

fn is_newer(offered: &str, current: &str) -> anyhow::Result<bool> {
    let current = Version::parse(current).context("invalid current application version")?;
    let offered = Version::parse(offered).context("invalid release version")?;
    Ok(offered > current)
}

fn validate_build(url: &str, sha256: &str) -> anyhow::Result<()> {
    let url = url::Url::parse(url).context("invalid release URL")?;
    if url.scheme() != "https" || url.host_str().is_none() {
        bail!("release URL must use HTTPS");
    }
    if !is_digest(sha256) {
        bail!("release SHA-256 is invalid");
    }
    Ok(())
}

/// Whether `value` is a SHA-256 digest in hexadecimal.
fn is_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The origin of `url`, as `scheme://host[:port]`, which is how a MeshRMM
/// server's signature names it.
pub fn origin_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    url.has_host().then(|| url.origin().ascii_serialization())
}

impl Release {
    /// Checks that this is a well-formed release of `target`, signed with one
    /// of the release keys this build trusts.
    pub fn validate(&self, target: &str) -> anyhow::Result<()> {
        self.validate_with_keys(target, &release_keys())
    }

    fn validate_with_keys(&self, target: &str, keys: &[VerifyingKey]) -> anyhow::Result<()> {
        Version::parse(&self.version).context("invalid release version")?;
        validate_build(&self.url, &self.sha256)?;
        let digest = if is_windows_target(target) {
            if let Some(build) = &self.authenticode {
                validate_build(&build.url, &build.sha256)?;
            }
            self.authenticode_sha256
                .as_deref()
                .filter(|digest| is_digest(digest))
                .context("Windows release has no valid Authenticode digest")?
        } else {
            &self.sha256
        };
        let signature = self
            .signature
            .as_deref()
            .context("release is not signed with the MeshRMM release key")?;
        verify_signature(keys, target, &self.version, digest, signature)
    }

    /// For a release of a Windows target: the build `app` downloads, as a
    /// release whose `url` and `sha256` are that build's.
    ///
    /// A signed app takes only the build its server signed with the
    /// company's certificate, so that it stays signed; until the server has
    /// signed the release, that's an error. An unsigned Agent takes that
    /// build too once its own server offers it, so it becomes signed, but an
    /// unsigned viewer, which any server can update, takes only the release's
    /// own build.
    pub fn windows_download(&self, app: &WindowsApp) -> anyhow::Result<Release> {
        let company_build = self.authenticode.as_ref().filter(|build| match app {
            WindowsApp::Agent { origin, signed } => {
                *signed || origin_of(&build.url).as_deref() == Some(*origin)
            }
            WindowsApp::Viewer { signer } => signer.is_some(),
        });
        match company_build {
            Some(build) => Ok(Release {
                url: build.url.clone(),
                sha256: build.sha256.clone(),
                authenticode: None,
                ..self.clone()
            }),
            None if app.is_signed() => bail!(
                "the server offers version {} only unsigned, and this {} takes only a build signed with its company's certificate, as it is; the server may still be signing it, or may not sign its builds",
                self.version,
                app.name()
            ),
            None => Ok(Release {
                authenticode: None,
                ..self.clone()
            }),
        }
    }

    /// Checks a downloaded build of this Windows release for `app`, once its
    /// SHA-256 has matched: that its Authenticode digest is the one the
    /// release key signed, and that it is signed as `app` takes it (see
    /// [`WindowsApp`]). Returns its signature, if it has one, which Windows
    /// must then also trust (see [`WindowsApp::check_trust`]).
    pub fn verify_windows_build(
        &self,
        file: &mut (impl Read + Seek),
        app: &WindowsApp,
    ) -> anyhow::Result<Option<meshrmm_authenticode::Signature>> {
        let expected = self
            .authenticode_sha256
            .as_deref()
            .context("Windows release has no Authenticode digest")?;
        let signature = meshrmm_authenticode::verify_file(file)
            .context("the update's code signature is not valid")?;
        let digest = match &signature {
            Some(signature) => signature.image_digest,
            None => meshrmm_authenticode::image_digest_of(file)
                .context("the update is not a valid Windows executable")?,
        };
        if !meshrmm_authenticode::hex(&digest).eq_ignore_ascii_case(expected) {
            bail!("the update's Authenticode digest is not the release's");
        }
        let Some(signature) = signature else {
            if app.is_signed() {
                bail!(
                    "the update is not signed with the company's certificate, as this {} is",
                    app.name()
                );
            }
            return Ok(None);
        };
        let signer = &signature.signer;
        match app {
            WindowsApp::Agent { origin, .. } => {
                if signer.origin.as_deref() != Some(*origin) {
                    bail!(
                        "the update is signed for {}, not for this Agent's server {origin}",
                        signer.origin.as_deref().unwrap_or("no MeshRMM server")
                    );
                }
            }
            WindowsApp::Viewer { signer: None } => bail!(
                "the update is signed by {}, and this viewer, which isn't signed, takes only the release's own build",
                signer.name
            ),
            WindowsApp::Viewer {
                signer: Some(subject),
            } => {
                if signer.subject != *subject {
                    bail!(
                        "the update is signed by {}, not by the company this viewer is signed by; reinstall the viewer to move it to another signer",
                        signer.name
                    );
                }
            }
        }
        Ok(Some(signature))
    }

    pub fn verify(&self, contents: &[u8]) -> anyhow::Result<()> {
        let mut digest = self.digest();
        digest.update(contents);
        digest.verify()
    }

    /// Starts checking this release's SHA-256 over a download that arrives in
    /// pieces, so it need not be held whole.
    pub fn digest(&self) -> ReleaseDigest {
        ReleaseDigest {
            expected: self.sha256.clone(),
            hasher: Sha256::new(),
        }
    }
}

/// The SHA-256 of a download so far, from [`Release::digest`].
pub struct ReleaseDigest {
    expected: String,
    hasher: Sha256,
}

impl ReleaseDigest {
    /// Adds the next piece of the download.
    pub fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    /// Checks that the pieces added make up the release.
    pub fn verify(self) -> anyhow::Result<()> {
        let actual = meshrmm_authenticode::hex(&self.hasher.finalize());
        if actual.eq_ignore_ascii_case(&self.expected) {
            Ok(())
        } else {
            bail!("downloaded update failed SHA-256 verification")
        }
    }
}

/// What a release's signature covers: for a Windows target, `digest` is the
/// build's Authenticode digest (see [`WINDOWS_TARGETS`]), and for the others
/// its SHA-256. The download URL is left out because each server rewrites it
/// to point at itself. scripts/release-artifacts.mjs must write the same.
pub fn signed_message(target: &str, version: &str, digest: &str) -> String {
    let kind = if is_windows_target(target) {
        "meshrmm-release-authenticode-v1"
    } else {
        "meshrmm-release-v1"
    };
    format!(
        "{kind}\n{target}\n{version}\n{}\n",
        digest.to_ascii_lowercase()
    )
}

/// Checks a release signature of `digest` (see [`signed_message`]) against
/// the release keys this build trusts.
pub fn verify_release_signature(
    target: &str,
    version: &str,
    digest: &str,
    signature: &str,
) -> anyhow::Result<()> {
    verify_signature(&release_keys(), target, version, digest, signature)
}

fn verify_signature(
    keys: &[VerifyingKey],
    target: &str,
    version: &str,
    digest: &str,
    signature: &str,
) -> anyhow::Result<()> {
    let signature: [u8; 64] = decode_hex(signature)
        .and_then(|bytes| bytes.try_into().ok())
        .context("release signature is malformed")?;
    let signature = Signature::from_bytes(&signature);
    let message = signed_message(target, version, digest);
    if !keys
        .iter()
        .any(|key| key.verify_strict(message.as_bytes(), &signature).is_ok())
    {
        bail!("release signature does not match the MeshRMM release key");
    }
    Ok(())
}

fn release_keys() -> Vec<VerifyingKey> {
    #[cfg(feature = "testing")]
    if let Some(key) = testing::trusted_key() {
        return vec![key];
    }
    parse_keys(RELEASE_PUBLIC_KEYS).expect("a test checks the release keys")
}

/// The keys in a comma-separated list, or `None` if one isn't a key.
fn parse_keys(list: &str) -> Option<Vec<VerifyingKey>> {
    list.split(',').map(parse_key).collect()
}

fn parse_key(hex: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = decode_hex(hex)?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(value.get(index..index + 2)?, 16).ok())
        .collect()
}

/// Where the server at `server` publishes its update manifest.
pub fn manifest_url(server: &str) -> String {
    format!(
        "{}/downloads/update-manifest.json",
        server.trim_end_matches('/')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use meshrmm_authenticode::{Statement, testing};

    // A key made from 32 bytes of 7s, and its signatures of version 1.2.0 of
    // AGENT_LINUX_X64 with the SHA-256 of b"agent", and of AGENT_WINDOWS_X64
    // with WINDOWS_DIGEST, made with Node's crypto module as
    // scripts/release-artifacts.mjs signs.
    const TEST_KEY: &str = "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
    const TEST_SIGNATURE: &str = "c3cdf966c781e0a32da7d8c4f4b8d6adab2795d5aafc93c56391a316202ecaf186e433b8b42131fa671c3b12eca784fa081524f270317acd12a61497315e1301";
    const WINDOWS_SIGNATURE: &str = "62ea647fd2dc709f5a626ed45ab2a3ca9d461dabc6bb8768bfa4253dc07655a2562e13f211f6d038bfba85191285dd79fcd2d120cf96154336b1fdbf2e28ee0e";
    /// The Authenticode digest of `testing::pe(b"agent")`, as
    /// scripts/release-artifacts.mjs computes it too.
    const WINDOWS_DIGEST: &str = "a0fb38498576f25b199feb4251a118fb3c72ef25595ab9e5aa4472335b52154c";
    const ORIGIN: &str = "https://rmm.example.com";

    fn test_keys() -> Vec<VerifyingKey> {
        parse_keys(TEST_KEY).unwrap()
    }

    fn release(version: &str) -> Release {
        Release {
            version: version.to_owned(),
            url: "https://downloads.example.com/agent".to_owned(),
            sha256: meshrmm_authenticode::hex(&Sha256::digest(b"agent")),
            authenticode_sha256: None,
            signature: Some(TEST_SIGNATURE.to_owned()),
            developer_id: None,
            authenticode: None,
        }
    }

    fn windows_build() -> Vec<u8> {
        testing::pe(b"agent")
    }

    fn windows_release() -> Release {
        Release {
            version: "1.2.0".to_owned(),
            url: format!("{ORIGIN}/downloads/release/agent.exe"),
            sha256: meshrmm_authenticode::hex(&Sha256::digest(windows_build())),
            authenticode_sha256: Some(WINDOWS_DIGEST.to_owned()),
            signature: Some(WINDOWS_SIGNATURE.to_owned()),
            developer_id: None,
            authenticode: None,
        }
    }

    /// `windows_build()` signed by `signer` for the server at `origin`.
    fn company_signed(signer: &testing::TestSigner, origin: Option<&str>) -> Vec<u8> {
        signer.sign(
            &windows_build(),
            &Statement {
                origin,
                program_name: Some("MeshRMM Agent"),
                enrollment_slot: true,
            },
        )
    }

    fn manifest(target: &str, release: Release) -> UpdateManifest {
        UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            releases: [(target.to_owned(), release)].into_iter().collect(),
        }
    }

    #[test]
    fn embeds_valid_release_configuration() {
        Version::parse(CURRENT_VERSION).unwrap();
        // The build script checks only that they are 32 bytes each.
        assert!(!parse_keys(RELEASE_PUBLIC_KEYS).unwrap().is_empty());
    }

    #[test]
    fn accepts_a_release_signed_with_the_release_key() {
        release("1.2.0")
            .validate_with_keys(AGENT_LINUX_X64, &test_keys())
            .unwrap();
        windows_release()
            .validate_with_keys(AGENT_WINDOWS_X64, &test_keys())
            .unwrap();
    }

    #[test]
    fn accepts_a_release_signed_with_either_release_key() {
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        let third = SigningKey::from_bytes(&[9; 32]).verifying_key();
        let release_signed = test_keys()[0];
        for keys in [[release_signed, other], [other, release_signed]] {
            release("1.2.0")
                .validate_with_keys(AGENT_LINUX_X64, &keys)
                .unwrap();
            assert!(
                release("9.9.9")
                    .validate_with_keys(AGENT_LINUX_X64, &keys)
                    .is_err()
            );
        }
        // Once a build no longer trusts the key, its signatures count for nothing.
        for keys in [&[other, third][..], &[]] {
            assert!(
                release("1.2.0")
                    .validate_with_keys(AGENT_LINUX_X64, keys)
                    .is_err()
            );
        }
        let list = format!("{TEST_KEY},{}", meshrmm_authenticode::hex(other.as_bytes()));
        assert_eq!(parse_keys(&list).unwrap(), [release_signed, other]);
        assert!(parse_keys(&format!("{TEST_KEY},")).is_none());
        assert!(parse_keys("").is_none());
    }

    #[test]
    fn rejects_unsigned_relabeled_or_retargeted_releases() {
        let keys = test_keys();
        let unsigned = Release {
            signature: None,
            ..release("1.2.0")
        };
        assert!(unsigned.validate_with_keys(AGENT_LINUX_X64, &keys).is_err());
        // The signature covers the version, so an old build can't be offered
        // as a new one.
        assert!(
            release("9.9.9")
                .validate_with_keys(AGENT_LINUX_X64, &keys)
                .is_err()
        );
        assert!(
            release("1.2.0")
                .validate_with_keys(CLIENT_LINUX_X64, &keys)
                .is_err()
        );
        let tampered = Release {
            sha256: meshrmm_authenticode::hex(&Sha256::digest(b"tampered")),
            ..release("1.2.0")
        };
        assert!(tampered.validate_with_keys(AGENT_LINUX_X64, &keys).is_err());
        let malformed = Release {
            signature: Some("zz".repeat(64)),
            ..release("1.2.0")
        };
        assert!(
            malformed
                .validate_with_keys(AGENT_LINUX_X64, &keys)
                .is_err()
        );
        // Nor does it verify with any other key, such as this build's.
        assert!(release("1.2.0").validate(AGENT_LINUX_X64).is_err());
    }

    #[test]
    fn a_windows_release_signature_covers_the_authenticode_digest() {
        let keys = test_keys();
        assert_eq!(
            meshrmm_authenticode::hex(
                &meshrmm_authenticode::image_digest(&windows_build()).unwrap()
            ),
            WINDOWS_DIGEST
        );
        // The file's SHA-256 isn't what's signed, so it may be any build's:
        // a company-signed copy has another.
        Release {
            sha256: "0".repeat(64),
            ..windows_release()
        }
        .validate_with_keys(AGENT_WINDOWS_X64, &keys)
        .unwrap();
        for wrong in [
            Release {
                authenticode_sha256: None,
                ..windows_release()
            },
            Release {
                authenticode_sha256: Some(meshrmm_authenticode::hex(&Sha256::digest(b"tampered"))),
                ..windows_release()
            },
            Release {
                authenticode_sha256: Some("not hex".to_owned()),
                ..windows_release()
            },
            Release {
                authenticode: Some(Build {
                    url: "http://rmm.example.com/agent.exe".to_owned(),
                    sha256: "0".repeat(64),
                }),
                ..windows_release()
            },
        ] {
            assert!(wrong.validate_with_keys(AGENT_WINDOWS_X64, &keys).is_err());
        }
        assert!(
            windows_release()
                .validate_with_keys(CLIENT_WINDOWS_X64, &keys)
                .is_err()
        );
        // The Windows message differs from the others', so a signature of a
        // digest for one kind of target doesn't pass for the other.
        let relabeled = Release {
            sha256: WINDOWS_DIGEST.to_owned(),
            ..windows_release()
        };
        assert!(
            relabeled
                .validate_with_keys(AGENT_LINUX_X64, &keys)
                .is_err()
        );
        assert_ne!(
            signed_message(AGENT_WINDOWS_X64, "1.2.0", WINDOWS_DIGEST),
            signed_message(AGENT_LINUX_X64, "1.2.0", WINDOWS_DIGEST)
        );
    }

    #[test]
    fn selects_only_newer_semantic_versions() {
        let keys = test_keys();
        let offered = |current: &str| {
            manifest(AGENT_LINUX_X64, release("1.2.0"))
                .newer_release_with_keys(AGENT_LINUX_X64, current, &keys)
                .unwrap()
                .is_some()
        };
        assert!(offered("1.1.9"));
        assert!(!offered("1.2.0"));
        assert!(!offered("2.0.0"));
        assert!(
            manifest(AGENT_LINUX_X64, release("1.2.0"))
                .newer_release_with_keys(CLIENT_LINUX_X64, "1.0.0", &keys)
                .unwrap()
                .is_none()
        );
        // An unsigned offer is refused rather than skipped.
        let unsigned = Release {
            signature: None,
            ..release("1.2.0")
        };
        assert!(
            manifest(AGENT_LINUX_X64, unsigned)
                .newer_release_with_keys(AGENT_LINUX_X64, "1.0.0", &keys)
                .is_err()
        );
    }

    #[test]
    fn offers_developer_id_builds_without_a_release_signature() {
        let developer_id = Build {
            url: "https://downloads.example.com/developer-id/agent.zip".to_owned(),
            sha256: meshrmm_authenticode::hex(&Sha256::digest(b"operator-signed")),
        };
        let signed = manifest(
            AGENT_MACOS,
            Release {
                signature: None,
                developer_id: Some(developer_id.clone()),
                ..release("1.2.0")
            },
        );
        let offered = signed
            .newer_developer_id_release(AGENT_MACOS, "1.1.0")
            .unwrap()
            .unwrap();
        assert_eq!(
            (offered.version.as_str(), offered.url.as_str()),
            ("1.2.0", developer_id.url.as_str())
        );
        offered.verify(b"operator-signed").unwrap();
        assert!(
            signed
                .newer_developer_id_release(AGENT_MACOS, "1.2.0")
                .unwrap()
                .is_none()
        );
        // A newer release the server hasn't signed yet is reported.
        assert!(
            manifest(AGENT_MACOS, release("1.2.0"))
                .newer_developer_id_release(AGENT_MACOS, "1.1.0")
                .is_err()
        );
        let insecure = manifest(
            AGENT_MACOS,
            Release {
                developer_id: Some(Build {
                    url: "http://downloads.example.com/agent.zip".to_owned(),
                    ..developer_id
                }),
                ..release("1.2.0")
            },
        );
        assert!(
            insecure
                .newer_developer_id_release(AGENT_MACOS, "1.1.0")
                .is_err()
        );
    }

    #[test]
    fn a_windows_app_downloads_the_company_signed_build_when_it_can() {
        let company = Build {
            url: format!("{ORIGIN}/downloads/authenticode/agent.exe"),
            sha256: "1".repeat(64),
        };
        let offered = Release {
            authenticode: Some(company.clone()),
            ..windows_release()
        };
        let release_build = windows_release();
        let url = |app: WindowsApp, release: &Release| {
            release.windows_download(&app).map(|chosen| {
                // The digest the release key signed stays, to check the download.
                assert_eq!(chosen.authenticode_sha256.as_deref(), Some(WINDOWS_DIGEST));
                assert_eq!(chosen.authenticode, None);
                (chosen.url, chosen.sha256)
            })
        };
        let company_choice = (company.url.clone(), company.sha256.clone());
        let release_choice = (release_build.url.clone(), release_build.sha256.clone());
        let agent = |signed| WindowsApp::Agent {
            origin: ORIGIN,
            signed,
        };
        let subject = b"a subject".as_slice();

        // A signed app takes only the signed build.
        for signed in [
            agent(true),
            WindowsApp::Viewer {
                signer: Some(subject),
            },
        ] {
            assert_eq!(url(signed, &offered).unwrap(), company_choice);
            let unsigned_only = url(signed, &release_build).unwrap_err().to_string();
            assert!(unsigned_only.contains("only unsigned"), "{unsigned_only}");
            assert!(
                unsigned_only.contains("still be signing"),
                "{unsigned_only}"
            );
        }
        // An unsigned Agent moves to it, if it's offered from its own server.
        assert_eq!(url(agent(false), &offered).unwrap(), company_choice);
        let elsewhere = WindowsApp::Agent {
            origin: "https://other.example.com",
            signed: false,
        };
        assert_eq!(url(elsewhere, &offered).unwrap(), release_choice);
        assert_eq!(url(agent(false), &release_build).unwrap(), release_choice);
        // An unsigned viewer never does: any server it's opened for could have signed it.
        let unsigned_viewer = WindowsApp::Viewer { signer: None };
        assert_eq!(url(unsigned_viewer, &offered).unwrap(), release_choice);
        assert_eq!(
            url(unsigned_viewer, &release_build).unwrap(),
            release_choice
        );
    }

    #[test]
    fn checks_a_downloaded_windows_build_for_an_agent() {
        let release = windows_release();
        let signer = testing::TestSigner::new("Contoso Ltd");
        let check = |file: &[u8], signed: bool, origin: &str| {
            release.verify_windows_build(
                &mut std::io::Cursor::new(file),
                &WindowsApp::Agent { origin, signed },
            )
        };

        // The release's own build, for an unsigned Agent.
        assert_eq!(check(&windows_build(), false, ORIGIN).unwrap(), None);
        let error = check(&windows_build(), true, ORIGIN).unwrap_err();
        assert!(error.to_string().contains("not signed"), "{error}");

        // The company's, which the release signature covers too.
        let signed = company_signed(&signer, Some(ORIGIN));
        let signature = check(&signed, true, ORIGIN).unwrap().unwrap();
        assert_eq!(
            (
                signature.signer.origin.as_deref(),
                signature.signer.name.as_str()
            ),
            (Some(ORIGIN), "Contoso Ltd")
        );
        check(&signed, false, ORIGIN).unwrap().unwrap();
        // Whichever certificate the server signs with: it controls its Agents anyway.
        let renamed = testing::TestSigner::new("Contoso Group");
        check(&company_signed(&renamed, Some(ORIGIN)), true, ORIGIN)
            .unwrap()
            .unwrap();
        // But not one signed for another server, or for none.
        for signed in [true, false] {
            let error = check(
                &company_signed(&signer, Some("https://other.example.com")),
                signed,
                ORIGIN,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("https://other.example.com"),
                "{error}"
            );
            let error = check(&company_signed(&signer, None), signed, ORIGIN).unwrap_err();
            assert!(error.to_string().contains("no MeshRMM server"), "{error}");
        }

        // Another build, signed or not.
        let other = testing::pe(b"other");
        assert!(check(&other, false, ORIGIN).is_err());
        let other_signed = signer.sign(
            &other,
            &Statement {
                origin: Some(ORIGIN),
                program_name: None,
                enrollment_slot: false,
            },
        );
        assert!(check(&other_signed, true, ORIGIN).is_err());
        // A signed build changed after signing.
        let mut tampered = signed.clone();
        tampered[0x200] ^= 1;
        assert!(check(&tampered, true, ORIGIN).is_err());
        // Something that isn't an executable at all.
        assert!(check(b"agent", false, ORIGIN).is_err());
    }

    #[test]
    fn a_viewer_keeps_its_signer() {
        let release = windows_release();
        let company = testing::TestSigner::new("Contoso Ltd");
        let other = testing::TestSigner::new("Evil Corp");
        let signed = company_signed(&company, Some(ORIGIN));
        let subject = &signed_by(&signed).subject;
        let check = |file: &[u8], signer: Option<&[u8]>| {
            release.verify_windows_build(
                &mut std::io::Cursor::new(file),
                &WindowsApp::Viewer { signer },
            )
        };

        // A signed viewer takes a build signed for its subject, from any server.
        check(&signed, Some(subject)).unwrap().unwrap();
        check(
            &company_signed(&company, Some("https://other.example.com")),
            Some(subject),
        )
        .unwrap()
        .unwrap();
        // Not an unsigned one, or another publisher's, even for its own server.
        let error = check(&windows_build(), Some(subject)).unwrap_err();
        assert!(error.to_string().contains("not signed"), "{error}");
        let error = check(&company_signed(&other, Some(ORIGIN)), Some(subject)).unwrap_err();
        assert!(error.to_string().contains("Evil Corp"), "{error}");
        assert!(error.to_string().contains("reinstall"), "{error}");
        // Nor its own company's under a new name: the subject is what's pinned.
        let renamed = company_signed(&testing::TestSigner::new("Contoso Group"), Some(ORIGIN));
        assert!(check(&renamed, Some(subject)).is_err());

        // An unsigned viewer takes only the release's own build: a server re-signing it would
        // make it another publisher's.
        assert_eq!(check(&windows_build(), None).unwrap(), None);
        for resigned in [signed, company_signed(&other, None)] {
            let error = check(&resigned, None).unwrap_err();
            assert!(error.to_string().contains("isn't signed"), "{error}");
        }
    }

    #[test]
    fn windows_must_trust_a_signed_build_as_signed_by_the_viewer_s_subject() {
        let release = windows_release();
        let company = testing::TestSigner::new("Contoso Ltd");
        let signed = company_signed(&company, Some(ORIGIN));
        let subject = signed_by(&signed).subject;
        let viewer = WindowsApp::Viewer {
            signer: Some(&subject),
        };
        let agent = WindowsApp::Agent {
            origin: ORIGIN,
            signed: true,
        };
        // What the viewer and the Agent do after the crate's checks: `windows` is what Windows
        // says, the subject of the certificate it found the build signed with, or that it
        // doesn't trust the signature.
        let decide = |app: &WindowsApp, file: &[u8], windows: anyhow::Result<Vec<u8>>| {
            let signature = release.verify_windows_build(&mut std::io::Cursor::new(file), app)?;
            let mut asked = false;
            let decided = app.check_trust(signature.as_ref(), || {
                asked = true;
                windows
            });
            decided.map(|()| asked)
        };

        // Windows is asked about a signed build, and a signed viewer takes it only as signed by
        // its own subject, whatever the crate read.
        assert!(decide(&viewer, &signed, Ok(subject.clone())).unwrap());
        for app in [&viewer, &agent] {
            let error = decide(app, &signed, Err(anyhow::anyhow!("not trusted"))).unwrap_err();
            assert_eq!(error.to_string(), "not trusted");
        }
        let error = decide(&viewer, &signed, Ok(b"another subject".to_vec())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("another certificate subject than this viewer's"),
            "{error}"
        );
        // Whose certificate Windows found doesn't matter to an Agent, which its server controls.
        assert!(decide(&agent, &signed, Ok(b"another subject".to_vec())).unwrap());

        // An unsigned build, which an unsigned viewer or Agent takes, isn't Windows' to trust.
        for app in [
            WindowsApp::Viewer { signer: None },
            WindowsApp::Agent {
                origin: ORIGIN,
                signed: false,
            },
        ] {
            assert!(!decide(&app, &windows_build(), Err(anyhow::anyhow!("not asked"))).unwrap());
        }

        // An unsigned viewer takes no signed build, whatever Windows would say, though
        // `verify_windows_build` refuses it first. An unsigned Agent moves to its server's
        // signed build.
        let signature = meshrmm_authenticode::verify(&signed).unwrap();
        let error = WindowsApp::Viewer { signer: None }
            .check_trust(signature.as_ref(), || panic!("Windows asked"))
            .unwrap_err();
        assert!(error.to_string().contains("isn't signed"), "{error}");
        WindowsApp::Agent {
            origin: ORIGIN,
            signed: false,
        }
        .check_trust(signature.as_ref(), || Ok(subject.clone()))
        .unwrap();
    }

    /// Who signed `file`.
    fn signed_by(file: &[u8]) -> meshrmm_authenticode::Signer {
        meshrmm_authenticode::read_signer(&mut std::io::Cursor::new(file))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn verifies_release_bytes() {
        let release = release("1.2.0");
        release.verify(b"agent").unwrap();
        assert!(release.verify(b"tampered").is_err());
    }

    #[test]
    fn verifies_release_bytes_that_arrive_in_pieces() {
        let release = release("1.2.0");
        let mut digest = release.digest();
        for piece in [&b"ag"[..], b"", b"ent"] {
            digest.update(piece);
        }
        digest.verify().unwrap();
        let mut short = release.digest();
        short.update(b"agen");
        assert!(short.verify().is_err());
        let mut long = release.digest();
        long.update(b"agent");
        long.update(b"!");
        assert!(long.verify().is_err());
    }

    #[test]
    fn rejects_insecure_release_urls_and_unknown_schemas() {
        let keys = test_keys();
        let insecure = Release {
            url: "http://downloads.example.com/agent".to_owned(),
            ..release("1.2.0")
        };
        assert!(insecure.validate_with_keys(AGENT_LINUX_X64, &keys).is_err());

        let mut value = manifest(AGENT_LINUX_X64, release("1.2.0"));
        value.schema_version = 3;
        assert!(UpdateManifest::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }

    #[test]
    fn derives_a_server_manifest_url() {
        assert_eq!(
            manifest_url("https://rmm.example.com/"),
            "https://rmm.example.com/downloads/update-manifest.json"
        );
    }
}
