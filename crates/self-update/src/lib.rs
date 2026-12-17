use std::collections::BTreeMap;
use std::io::{Read, Seek};

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

use anyhow::{Context, bail};
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MANIFEST_SCHEMA_VERSION: u32 = 4;
pub const CURRENT_VERSION: &str = env!("MESHRMM_RELEASE_VERSION");
/// The Ed25519 key, in hexadecimal, that every release this build updates
/// to must be signed with. Servers only pass the signatures on, so a server
/// can offer an update but cannot forge one.
pub const RELEASE_PUBLIC_KEY: &str = env!("MESHRMM_RELEASE_PUBLIC_KEY");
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
        self.newer_release_with_key(target, current_version, &release_key())
    }

    fn newer_release_with_key(
        &self,
        target: &str,
        current_version: &str,
        key: &VerifyingKey,
    ) -> anyhow::Result<Option<Release>> {
        let Some(release) = self.releases.get(target) else {
            return Ok(None);
        };
        release.validate_with_key(target, key)?;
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
    /// Checks that this is a well-formed release of `target`, signed with
    /// [`RELEASE_PUBLIC_KEY`].
    pub fn validate(&self, target: &str) -> anyhow::Result<()> {
        self.validate_with_key(target, &release_key())
    }

    fn validate_with_key(&self, target: &str, key: &VerifyingKey) -> anyhow::Result<()> {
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
        verify_signature(key, target, &self.version, digest, signature)
    }

    /// For a release of a Windows target: the build to download, as a
    /// release whose `url` and `sha256` are that build's.
    ///
    /// An app signed with its company's certificate (`signed`) takes only
    /// the build its server signed with it, so that it stays signed; until
    /// the server has signed the release, that's an error. An unsigned app
    /// takes that build too when the server offers one, so it becomes
    /// signed, but for an app bound to the server at `origin` only one
    /// offered from there, which the server signed for it. Otherwise it takes
    /// the release's own build.
    pub fn windows_download(&self, signed: bool, origin: Option<&str>) -> anyhow::Result<Release> {
        let company_build = self.authenticode.as_ref().filter(|build| {
            signed || origin.is_none_or(|origin| origin_of(&build.url).as_deref() == Some(origin))
        });
        match company_build {
            Some(build) => Ok(Release {
                url: build.url.clone(),
                sha256: build.sha256.clone(),
                authenticode: None,
                ..self.clone()
            }),
            None if signed => bail!(
                "the server offers version {} only unsigned; it may still be signing it with the company's certificate",
                self.version
            ),
            None => Ok(Release {
                authenticode: None,
                ..self.clone()
            }),
        }
    }

    /// Checks a downloaded build of this Windows release, once its SHA-256
    /// has matched, for an app that is itself signed with its company's
    /// certificate when `signed`, and bound to the server at `origin` if
    /// given: that its Authenticode digest is the one the release key
    /// signed, that it is signed if the app is, and that its signature, if
    /// it has one, is intact and names `origin`. Returns that signature, which
    /// Windows must then also trust (see `windows::verify_trust`).
    pub fn verify_windows_build(
        &self,
        file: &mut (impl Read + Seek),
        signed: bool,
        origin: Option<&str>,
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
        match &signature {
            None if signed => {
                bail!("the update is not signed with the company's certificate, as this build is")
            }
            Some(signature) => {
                if let Some(origin) = origin
                    && signature.signer.origin.as_deref() != Some(origin)
                {
                    bail!(
                        "the update is signed for {}, not for this build's server {origin}",
                        signature
                            .signer
                            .origin
                            .as_deref()
                            .unwrap_or("no MeshRMM server")
                    );
                }
            }
            None => {}
        }
        Ok(signature)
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
        let actual = format!("{:x}", self.hasher.finalize());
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
/// [`RELEASE_PUBLIC_KEY`].
pub fn verify_release_signature(
    target: &str,
    version: &str,
    digest: &str,
    signature: &str,
) -> anyhow::Result<()> {
    verify_signature(&release_key(), target, version, digest, signature)
}

fn verify_signature(
    key: &VerifyingKey,
    target: &str,
    version: &str,
    digest: &str,
    signature: &str,
) -> anyhow::Result<()> {
    let signature: [u8; 64] = decode_hex(signature)
        .and_then(|bytes| bytes.try_into().ok())
        .context("release signature is malformed")?;
    key.verify_strict(
        signed_message(target, version, digest).as_bytes(),
        &Signature::from_bytes(&signature),
    )
    .context("release signature does not match the MeshRMM release key")
}

fn release_key() -> VerifyingKey {
    parse_key(RELEASE_PUBLIC_KEY).expect("the build script checked the release key")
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

    fn test_key() -> VerifyingKey {
        parse_key(TEST_KEY).unwrap()
    }

    fn release(version: &str) -> Release {
        Release {
            version: version.to_owned(),
            url: "https://downloads.example.com/agent".to_owned(),
            sha256: format!("{:x}", Sha256::digest(b"agent")),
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
            sha256: format!("{:x}", Sha256::digest(windows_build())),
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
        parse_key(RELEASE_PUBLIC_KEY).unwrap();
    }

    #[test]
    fn accepts_a_release_signed_with_the_release_key() {
        release("1.2.0")
            .validate_with_key(AGENT_LINUX_X64, &test_key())
            .unwrap();
        windows_release()
            .validate_with_key(AGENT_WINDOWS_X64, &test_key())
            .unwrap();
    }

    #[test]
    fn rejects_unsigned_relabeled_or_retargeted_releases() {
        let key = test_key();
        let unsigned = Release {
            signature: None,
            ..release("1.2.0")
        };
        assert!(unsigned.validate_with_key(AGENT_LINUX_X64, &key).is_err());
        // The signature covers the version, so an old build can't be offered
        // as a new one.
        assert!(
            release("9.9.9")
                .validate_with_key(AGENT_LINUX_X64, &key)
                .is_err()
        );
        assert!(
            release("1.2.0")
                .validate_with_key(CLIENT_LINUX_X64, &key)
                .is_err()
        );
        let tampered = Release {
            sha256: format!("{:x}", Sha256::digest(b"tampered")),
            ..release("1.2.0")
        };
        assert!(tampered.validate_with_key(AGENT_LINUX_X64, &key).is_err());
        let malformed = Release {
            signature: Some("zz".repeat(64)),
            ..release("1.2.0")
        };
        assert!(malformed.validate_with_key(AGENT_LINUX_X64, &key).is_err());
        // Nor does it verify with any other key, such as this build's.
        assert!(release("1.2.0").validate(AGENT_LINUX_X64).is_err());
    }

    #[test]
    fn a_windows_release_signature_covers_the_authenticode_digest() {
        let key = test_key();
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
        .validate_with_key(AGENT_WINDOWS_X64, &key)
        .unwrap();
        for wrong in [
            Release {
                authenticode_sha256: None,
                ..windows_release()
            },
            Release {
                authenticode_sha256: Some(format!("{:x}", Sha256::digest(b"tampered"))),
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
            assert!(wrong.validate_with_key(AGENT_WINDOWS_X64, &key).is_err());
        }
        assert!(
            windows_release()
                .validate_with_key(CLIENT_WINDOWS_X64, &key)
                .is_err()
        );
        // The Windows message differs from the others', so a signature of a
        // digest for one kind of target doesn't pass for the other.
        let relabeled = Release {
            sha256: WINDOWS_DIGEST.to_owned(),
            ..windows_release()
        };
        assert!(relabeled.validate_with_key(AGENT_LINUX_X64, &key).is_err());
        assert_ne!(
            signed_message(AGENT_WINDOWS_X64, "1.2.0", WINDOWS_DIGEST),
            signed_message(AGENT_LINUX_X64, "1.2.0", WINDOWS_DIGEST)
        );
    }

    #[test]
    fn selects_only_newer_semantic_versions() {
        let key = test_key();
        let offered = |current: &str| {
            manifest(AGENT_LINUX_X64, release("1.2.0"))
                .newer_release_with_key(AGENT_LINUX_X64, current, &key)
                .unwrap()
                .is_some()
        };
        assert!(offered("1.1.9"));
        assert!(!offered("1.2.0"));
        assert!(!offered("2.0.0"));
        assert!(
            manifest(AGENT_LINUX_X64, release("1.2.0"))
                .newer_release_with_key(CLIENT_LINUX_X64, "1.0.0", &key)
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
                .newer_release_with_key(AGENT_LINUX_X64, "1.0.0", &key)
                .is_err()
        );
    }

    #[test]
    fn offers_developer_id_builds_without_a_release_signature() {
        let developer_id = Build {
            url: "https://downloads.example.com/developer-id/agent.zip".to_owned(),
            sha256: format!("{:x}", Sha256::digest(b"operator-signed")),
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
        let url = |signed: bool, origin: Option<&str>, release: &Release| {
            release.windows_download(signed, origin).map(|chosen| {
                // The digest the release key signed stays, to check the download.
                assert_eq!(chosen.authenticode_sha256.as_deref(), Some(WINDOWS_DIGEST));
                assert_eq!(chosen.authenticode, None);
                (chosen.url, chosen.sha256)
            })
        };
        let company_choice = (company.url.clone(), company.sha256.clone());
        let release_choice = (release_build.url.clone(), release_build.sha256.clone());

        // A signed app takes only the signed build.
        assert_eq!(url(true, Some(ORIGIN), &offered).unwrap(), company_choice);
        assert_eq!(url(true, None, &offered).unwrap(), company_choice);
        let still_signing = url(true, Some(ORIGIN), &release_build).unwrap_err();
        assert!(still_signing.to_string().contains("still be signing"));
        // An unsigned one moves to it, if it's offered from its own server.
        assert_eq!(url(false, Some(ORIGIN), &offered).unwrap(), company_choice);
        assert_eq!(url(false, None, &offered).unwrap(), company_choice);
        assert_eq!(
            url(false, Some("https://other.example.com"), &offered).unwrap(),
            release_choice
        );
        assert_eq!(
            url(false, Some(ORIGIN), &release_build).unwrap(),
            release_choice
        );
    }

    #[test]
    fn checks_a_downloaded_windows_build() {
        let release = windows_release();
        let signer = testing::TestSigner::new("Contoso Ltd");
        let check = |file: &[u8], signed: bool, origin: Option<&str>| {
            release.verify_windows_build(&mut std::io::Cursor::new(file), signed, origin)
        };

        // The release's own build, for an unsigned app.
        assert_eq!(check(&windows_build(), false, Some(ORIGIN)).unwrap(), None);
        assert!(check(&windows_build(), true, Some(ORIGIN)).is_err());

        // The company's, which the release signature covers too.
        let signed = company_signed(&signer, Some(ORIGIN));
        let signature = check(&signed, true, Some(ORIGIN)).unwrap().unwrap();
        assert_eq!(
            (
                signature.signer.origin.as_deref(),
                signature.signer.name.as_str()
            ),
            (Some(ORIGIN), "Contoso Ltd")
        );
        check(&signed, false, Some(ORIGIN)).unwrap().unwrap();
        check(&signed, true, None).unwrap().unwrap();
        // But not one signed for another server, or for none.
        let error = check(
            &company_signed(&signer, Some("https://other.example.com")),
            true,
            Some(ORIGIN),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("https://other.example.com"),
            "{error}"
        );
        assert!(check(&company_signed(&signer, None), true, Some(ORIGIN)).is_err());

        // Another build, signed or not.
        let other = testing::pe(b"other");
        assert!(check(&other, false, None).is_err());
        let other_signed = signer.sign(
            &other,
            &Statement {
                origin: Some(ORIGIN),
                program_name: None,
                enrollment_slot: false,
            },
        );
        assert!(check(&other_signed, true, Some(ORIGIN)).is_err());
        // A signed build changed after signing.
        let mut tampered = signed.clone();
        tampered[0x200] ^= 1;
        assert!(check(&tampered, true, Some(ORIGIN)).is_err());
        // Something that isn't an executable at all.
        assert!(check(b"agent", false, None).is_err());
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
        let key = test_key();
        let insecure = Release {
            url: "http://downloads.example.com/agent".to_owned(),
            ..release("1.2.0")
        };
        assert!(insecure.validate_with_key(AGENT_LINUX_X64, &key).is_err());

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
