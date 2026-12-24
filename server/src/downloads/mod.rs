//! The Agent and viewer builds shipped with this server release: the files in
//! the downloads directory that its `artifacts.json` lists, the update
//! manifest made from it, and, when the company configures it, the macOS
//! builds signed with its own Developer ID and the Windows builds signed
//! with its own code signing certificate.
//!
//! Releases sign the macOS builds only ad hoc and leave the Windows builds
//! unsigned, so nobody can take a MeshRMM build vouched for by someone
//! else's certificate. Each company's server signs them with its own (see
//! [`developer_id`] and [`authenticode`]).
//!
//! The server serves each build under these names:
//!
//! - `/downloads/release/<file>`: the build exactly as the release shipped
//!   it, which the release key's signature covers;
//! - `/downloads/developer-id/<file>`: a macOS build signed with the
//!   company's Developer ID;
//! - `/downloads/authenticode/<file>`: a Windows build signed with the
//!   company's code signing certificate;
//! - `/downloads/<file>`: the build to install, which is the company-signed
//!   one when signing is configured.
//!
//! The manifest points every build at this server, so installed Agents and
//! viewers update from the server they use.
pub mod authenticode;
pub mod developer_id;

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, bail};
use axum::{
    body::Body,
    extract::{Path as UrlPath, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use meshrmm_self_update::{
    AGENT_MACOS, AGENT_WINDOWS_ARM64, AGENT_WINDOWS_X64, Build, CLIENT_MACOS_ARM64,
    CLIENT_MACOS_X64, CLIENT_WINDOWS_X64, MANIFEST_SCHEMA_VERSION, Release, UpdateManifest,
    is_windows_target,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
    config::Config,
    http::{ApiError, AppState},
};
pub use developer_id::SigningStatus;

pub const ARTIFACTS_FILE: &str = "artifacts.json";
pub const MANIFEST_FILE: &str = "update-manifest.json";
const RELEASE_PREFIX: &str = "release/";
const DEVELOPER_ID_PREFIX: &str = "developer-id/";
const AUTHENTICODE_PREFIX: &str = "authenticode/";
const ARTIFACTS_SCHEMA_VERSION: u32 = 2;
/// Upgrading the server replaces the builds under the same names.
const REVALIDATE: &str = "no-cache";
const MACOS_TARGETS: &[&str] = &[AGENT_MACOS, CLIENT_MACOS_ARM64, CLIENT_MACOS_X64];

/// `artifacts.json`, as `scripts/release-artifacts.mjs` writes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactsFile {
    schema_version: u32,
    version: String,
    artifacts: BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    file: String,
    sha256: String,
    /// A Windows build's Authenticode digest, which its signature covers.
    authenticode_sha256: Option<String>,
    signature: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Downloads {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    dir: PathBuf,
    public_origin: String,
    /// The release's version and builds, by target.
    release: Option<(String, BTreeMap<String, Artifact>)>,
    /// Targets whose builds installed Agents and viewers won't accept.
    unsigned: Vec<String>,
    /// Present when the company signs its macOS builds.
    developer_id: Option<developer_id::Signer>,
    /// Present when the company signs its Windows builds.
    authenticode: Option<authenticode::Signer>,
}

/// Where a request for a download leads.
enum Found {
    File(PathBuf),
    /// The build exists but can't be served yet, or at all.
    Unavailable(String),
}

impl Downloads {
    /// Reads the downloads directory's `artifacts.json` and checks every
    /// build it lists against its SHA-256. A missing `artifacts.json` means
    /// there are no downloads, as in development; anything else wrong with it
    /// is an error. With macOS signing configured, it also picks up the
    /// builds already signed for this release; [`Downloads::start_signing`]
    /// signs the rest.
    pub async fn load(config: &Config) -> anyhow::Result<Self> {
        let dir = config.downloads.dir.clone();
        let public_origin = config.public_origin();
        let signing = config.downloads.macos_signing.clone();
        let windows_signing = config.downloads.windows_signing.clone();
        let developer_id_dir = config.data_dir.join(developer_id::DIR);
        let authenticode_dir = config.data_dir.join(authenticode::DIR);
        tokio::task::spawn_blocking(move || {
            let mut inner = Inner::load(dir, public_origin)?;
            if let Some(signing) = windows_signing {
                let builds = inner
                    .release
                    .as_ref()
                    .map_or_else(BTreeMap::new, |(_, builds)| {
                        builds
                            .iter()
                            // Only MeshRMM's own builds: the certificate vouches for them.
                            .filter(|(target, _)| !inner.unsigned.contains(target))
                            .filter_map(|(target, artifact)| {
                                let (program_name, enrollment_slot) = match target.as_str() {
                                    AGENT_WINDOWS_X64 | AGENT_WINDOWS_ARM64 => {
                                        ("MeshRMM Agent", true)
                                    }
                                    CLIENT_WINDOWS_X64 => ("MeshRMM Remote", false),
                                    _ => return None,
                                };
                                Some((
                                    target.clone(),
                                    authenticode::Source {
                                        path: inner.dir.join(&artifact.file),
                                        file: artifact.file.clone(),
                                        sha256: artifact.sha256.clone(),
                                        authenticode_sha256: artifact
                                            .authenticode_sha256
                                            .clone()
                                            .unwrap_or_default(),
                                        program_name,
                                        enrollment_slot,
                                    },
                                ))
                            })
                            .collect()
                    });
                inner.authenticode = Some(authenticode::Signer::load(
                    signing,
                    authenticode_dir,
                    inner.public_origin.clone(),
                    builds,
                )?);
            }
            if let Some(signing) = signing {
                let builds = inner
                    .release
                    .as_ref()
                    .map_or_else(BTreeMap::new, |(_, builds)| {
                        builds
                            .iter()
                            // Only MeshRMM's own builds: the Developer ID vouches for them.
                            .filter(|(target, _)| {
                                MACOS_TARGETS.contains(&target.as_str())
                                    && !inner.unsigned.contains(target)
                            })
                            .map(|(target, artifact)| {
                                (
                                    target.clone(),
                                    developer_id::Source {
                                        path: inner.dir.join(&artifact.file),
                                        file: artifact.file.clone(),
                                        sha256: artifact.sha256.clone(),
                                    },
                                )
                            })
                            .collect()
                    });
                inner.developer_id = Some(developer_id::Signer::load(
                    signing,
                    developer_id_dir,
                    builds,
                )?);
            }
            Ok(Self {
                inner: Arc::new(inner),
            })
        })
        .await?
    }

    /// The release the builds belong to, or `None` without downloads.
    pub fn version(&self) -> Option<&str> {
        self.inner
            .release
            .as_ref()
            .map(|(version, _)| version.as_str())
    }

    pub fn file_count(&self) -> usize {
        self.inner
            .release
            .as_ref()
            .map_or(0, |(_, builds)| builds.len())
    }

    /// Targets whose builds aren't signed with the release key this server
    /// was built with. Agents and viewers built with it won't update to them.
    pub fn unsigned(&self) -> &[String] {
        &self.inner.unsigned
    }

    /// Targets the company would sign but won't, because the release key
    /// didn't sign them: its certificate vouches only for MeshRMM's own
    /// builds. Their downloads answer 503.
    pub fn refused_for_signing(&self) -> Vec<&str> {
        self.unsigned()
            .iter()
            .map(String::as_str)
            .filter(|target| self.signs(target))
            .collect()
    }

    /// Whether the company signs `target`'s build when the release key has.
    fn signs(&self, target: &str) -> bool {
        (is_windows_target(target) && self.inner.authenticode.is_some())
            || (MACOS_TARGETS.contains(&target) && self.inner.developer_id.is_some())
    }

    /// Where signing the macOS builds with the company's Developer ID stands,
    /// or `None` when it isn't configured.
    pub fn macos_signing(&self) -> Option<SigningStatus> {
        self.inner
            .developer_id
            .as_ref()
            .map(developer_id::Signer::status)
    }

    /// Where signing the Windows builds with the company's code signing
    /// certificate stands, or `None` when it isn't configured.
    pub fn windows_signing(&self) -> Option<SigningStatus> {
        self.inner
            .authenticode
            .as_ref()
            .map(authenticode::Signer::status)
    }

    /// Signs the macOS builds with the company's Developer ID and the
    /// Windows builds with its code signing certificate in the background,
    /// unless they're signed already or signing isn't configured. Until it
    /// finishes, their downloads answer 503.
    pub fn start_signing(&self) {
        if self
            .inner
            .developer_id
            .as_ref()
            .is_some_and(|signer| matches!(signer.status(), SigningStatus::Signing))
        {
            let inner = Arc::clone(&self.inner);
            tokio::task::spawn_blocking(move || {
                if let Some(signer) = &inner.developer_id {
                    signer.sign();
                }
            });
        }
        if self
            .inner
            .authenticode
            .as_ref()
            .is_some_and(|signer| matches!(signer.status(), SigningStatus::Signing))
        {
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                if let Some(signer) = &inner.authenticode {
                    signer.sign().await;
                }
            });
        }
    }

    /// Logs what's wrong with the downloads an operator should know about.
    pub fn warn_about_problems(&self) {
        let Some(version) = self.version() else {
            tracing::warn!(
                dir = %self.inner.dir.display(),
                "no {ARTIFACTS_FILE} in the downloads directory; Agent and viewer downloads and updates are unavailable"
            );
            return;
        };
        if version != meshrmm_self_update::CURRENT_VERSION {
            tracing::warn!(
                downloads = version,
                server = meshrmm_self_update::CURRENT_VERSION,
                "the downloads belong to a different release than this server"
            );
        }
        if !self.unsigned().is_empty() {
            tracing::warn!(
                targets = self.unsigned().join(", "),
                "these downloads aren't signed with the release key; installed Agents and viewers won't update to them"
            );
        }
        let refused = self.refused_for_signing();
        if !refused.is_empty() {
            tracing::warn!(
                targets = refused.join(", "),
                "the server signs only builds signed with the release key, so it won't sign these with your certificate, and their downloads stay unavailable; to sign builds of your own, make a release key with scripts/release-artifacts.mjs generate-key (see docs/releases.md)"
            );
        }
        let has_macos = self.inner.release.as_ref().is_some_and(|(_, builds)| {
            builds
                .keys()
                .any(|target| MACOS_TARGETS.contains(&target.as_str()))
        });
        if has_macos && self.inner.developer_id.is_none() {
            tracing::info!(
                "the macOS Agent and viewer are signed only ad hoc; set downloads.macos_signing to sign them with your Developer ID"
            );
        }
        let has_windows = self
            .inner
            .release
            .as_ref()
            .is_some_and(|(_, builds)| builds.keys().any(|target| is_windows_target(target)));
        if has_windows && self.inner.authenticode.is_none() {
            tracing::info!(
                "the Windows Agent and viewer are unsigned; set downloads.windows_signing to sign them with your code signing certificate"
            );
        }
    }

    /// The update manifest, or `None` without downloads. The public file
    /// that viewers read, and what an Agent offered the release gets from its
    /// update check (see [`crate::agent_rollout`]).
    pub fn manifest(&self) -> Option<Vec<u8>> {
        let inner = &self.inner;
        let (version, builds) = inner.release.as_ref()?;
        let signed = inner
            .developer_id
            .as_ref()
            .and_then(developer_id::Signer::builds);
        let authenticode_signed = inner
            .authenticode
            .as_ref()
            .and_then(authenticode::Signer::builds);
        let releases = builds
            .iter()
            .map(|(target, artifact)| {
                let developer_id =
                    signed
                        .as_ref()
                        .and_then(|signed| signed.get(target))
                        .map(|build| Build {
                            url: format!(
                                "{}/downloads/{DEVELOPER_ID_PREFIX}{}",
                                inner.public_origin, build.file
                            ),
                            sha256: build.sha256.clone(),
                        });
                let authenticode = authenticode_signed
                    .as_ref()
                    .and_then(|signed| signed.get(target))
                    .map(|build| Build {
                        url: format!(
                            "{}/downloads/{AUTHENTICODE_PREFIX}{}",
                            inner.public_origin, build.file
                        ),
                        sha256: build.sha256.clone(),
                    });
                let release = Release {
                    version: version.clone(),
                    url: format!(
                        "{}/downloads/{RELEASE_PREFIX}{}",
                        inner.public_origin, artifact.file
                    ),
                    sha256: artifact.sha256.clone(),
                    authenticode_sha256: artifact.authenticode_sha256.clone(),
                    signature: artifact.signature.clone(),
                    developer_id,
                    authenticode,
                };
                (target.clone(), release)
            })
            .collect();
        serde_json::to_vec_pretty(&UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            releases,
        })
        .ok()
    }

    /// The file `path` (below `/downloads/`) names, if any.
    fn find(&self, path: &str) -> Option<Found> {
        let inner = &self.inner;
        let (_, builds) = inner.release.as_ref()?;
        let listed = |file: &str| builds.iter().find(|(_, artifact)| artifact.file == file);
        if let Some(file) = path.strip_prefix(RELEASE_PREFIX) {
            return listed(file).map(|_| Found::File(inner.dir.join(file)));
        }
        if let Some(file) = path.strip_prefix(DEVELOPER_ID_PREFIX) {
            return inner
                .developer_id
                .as_ref()?
                .signed_file(file)
                .map(Found::File);
        }
        if let Some(file) = path.strip_prefix(AUTHENTICODE_PREFIX) {
            return inner
                .authenticode
                .as_ref()?
                .signed_file(file)
                .map(Found::File);
        }
        let (target, artifact) = listed(path)?;
        if self.signs(target) && inner.unsigned.contains(target) {
            return Some(Found::Unavailable(format!(
                "This server's {} isn't signed with the MeshRMM release key, so the server won't sign it with your certificate. Its log says more.",
                artifact.file
            )));
        }
        let signed = match (&inner.developer_id, &inner.authenticode) {
            (Some(signer), _) if MACOS_TARGETS.contains(&target.as_str()) => {
                signer.signed_build(target)
            }
            (_, Some(signer)) if is_windows_target(target) => signer.signed_build(target),
            _ => return Some(Found::File(inner.dir.join(&artifact.file))),
        };
        Some(match signed {
            Ok(path) => Found::File(path),
            Err(message) => Found::Unavailable(message),
        })
    }
}

impl Inner {
    fn load(dir: PathBuf, public_origin: String) -> anyhow::Result<Self> {
        let path = dir.join(ARTIFACTS_FILE);
        let contents = match fs::read(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    dir,
                    public_origin,
                    ..Self::default()
                });
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        let listed: ArtifactsFile = serde_json::from_slice(&contents)
            .with_context(|| format!("{} is invalid", path.display()))?;
        if listed.schema_version != ARTIFACTS_SCHEMA_VERSION {
            bail!(
                "{} has schema {}; this server reads {ARTIFACTS_SCHEMA_VERSION}",
                path.display(),
                listed.schema_version
            );
        }
        semver::Version::parse(&listed.version)
            .with_context(|| format!("{} has an invalid version", path.display()))?;

        let mut unsigned = Vec::new();
        let mut builds = BTreeMap::new();
        for (target, mut artifact) in listed.artifacts {
            if !is_plain_name(&artifact.file) || artifact.file == ARTIFACTS_FILE {
                bail!(
                    "{target}'s file {:?} must be a plain file name",
                    artifact.file
                );
            }
            let path = dir.join(&artifact.file);
            let actual = sha256_file(&path)
                .with_context(|| format!("could not read {target}'s file {}", artifact.file))?;
            if !actual.eq_ignore_ascii_case(&artifact.sha256) {
                bail!(
                    "{} does not match its SHA-256 in {ARTIFACTS_FILE}; reinstall this release's downloads",
                    artifact.file
                );
            }
            // A Windows build's signature covers its Authenticode digest.
            let signed_digest = if is_windows_target(&target) {
                let digest = fs::File::open(&path)
                    .map_err(meshrmm_authenticode::Error::from)
                    .and_then(|mut file| meshrmm_authenticode::image_digest_of(&mut file))
                    .map(|digest| meshrmm_authenticode::hex(&digest))
                    .with_context(|| format!("could not read {target}'s file {}", artifact.file))?;
                if !artifact
                    .authenticode_sha256
                    .as_deref()
                    .is_some_and(|listed| listed.eq_ignore_ascii_case(&digest))
                {
                    bail!(
                        "{} does not match its Authenticode digest in {ARTIFACTS_FILE}; reinstall this release's downloads",
                        artifact.file
                    );
                }
                artifact.authenticode_sha256 = Some(digest.clone());
                digest
            } else {
                if artifact.authenticode_sha256.is_some() {
                    bail!("{target} isn't a Windows build, so it has no Authenticode digest");
                }
                actual.clone()
            };
            let signed = artifact.signature.as_deref().is_some_and(|signature| {
                meshrmm_self_update::verify_release_signature(
                    &target,
                    &listed.version,
                    &signed_digest,
                    signature,
                )
                .is_ok()
            });
            if !signed {
                unsigned.push(target.clone());
            }
            artifact.sha256 = actual;
            builds.insert(target, artifact);
        }
        Ok(Self {
            dir,
            public_origin,
            release: Some((listed.version, builds)),
            unsigned,
            developer_id: None,
            authenticode: None,
        })
    }
}

/// `GET /downloads/{*path}`: a build, or the update manifest.
pub async fn serve(
    State(state): State<AppState>,
    UrlPath(path): UrlPath<String>,
    request: Request,
) -> Response {
    if path == MANIFEST_FILE
        && let Some(manifest) = state.downloads.manifest()
    {
        return (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ),
                (header::CACHE_CONTROL, HeaderValue::from_static(REVALIDATE)),
            ],
            Body::from(manifest),
        )
            .into_response();
    }
    let file = match state.downloads.find(&path) {
        Some(Found::File(file)) => file,
        Some(Found::Unavailable(message)) => {
            return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, message).into_response();
        }
        None => return ApiError::not_found("no such download").into_response(),
    };
    match ServeFile::new(file).oneshot(request).await {
        Ok(response) => {
            let mut response = response.map(Body::new);
            if response.status().is_success() {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static(REVALIDATE));
            }
            response
        }
        Err(error) => {
            tracing::error!(%error, path, "could not serve a download");
            ApiError::internal().into_response()
        }
    }
}

/// A name with no directory part that isn't hidden.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut piece = vec![0; 64 * 1024];
    loop {
        match file.read(&mut piece) {
            Ok(0) => break,
            Ok(count) => hasher.update(&piece[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(crate::secrets::hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_served() {
        assert!(is_plain_name("meshrmm-agent-windows-x64.exe"));
        for name in [
            "",
            ".hidden",
            "../instance.key",
            "a/b",
            "a\\b",
            "space name",
        ] {
            assert!(!is_plain_name(name), "{name:?}");
        }
    }
}
