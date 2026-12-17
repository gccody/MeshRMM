//! Signing the Windows builds with the company's own code signing
//! certificate.
//!
//! Releases ship the Windows Agent and viewer unsigned. When
//! `downloads.windows_signing` is set, the server signs each one in process
//! (see the `meshrmm_authenticode` crate) with the company's key, from a
//! certificate file or Azure Trusted Signing, has a time-stamping service
//! date each signature so it outlives the certificate, and keeps the signed
//! builds in `<data_dir>/authenticode`. It does this once per release,
//! signer and origin; later starts reuse the signed builds.
//!
//! Each signature names this server's origin in an attribute the signature
//! covers, so a signed Agent works only with this server and can't be
//! pointed at another. The Agent's also holds an empty enrollment slot,
//! outside what the signature covers, which the website fills in with a
//! device's enrollment (see `meshrmm_authenticode::enrollment`).
//!
//! The release key signs each Windows build's Authenticode digest, which
//! signing doesn't change, so installed Agents and viewers trust the signed
//! builds as they trust the release's.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use meshrmm_authenticode::{Statement, ToBeSigned, timestamp};
use openssl::{
    asn1::Asn1Time,
    hash::MessageDigest,
    nid::Nid,
    pkcs7::Pkcs7,
    pkcs12::Pkcs12,
    pkey::{PKey, Private},
    x509::{X509, X509NameRef, X509Ref},
};
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use url::Url;

use super::{SigningStatus, sha256_file};
use crate::config::{TrustedSigningConfig, WindowsSigningConfig};

/// The data directory's subdirectory for the signed builds.
pub const DIR: &str = "authenticode";
const RECORD: &str = "builds.json";
const WORK: &str = ".work";
/// What a signature holds besides the build. Changing it signs the builds
/// again.
const FORMAT: u32 = 1;
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long Trusted Signing may take to sign one build.
const TRUSTED_SIGNING_TIMEOUT: Duration = Duration::from_secs(120);
const TRUSTED_SIGNING_API_VERSION: &str = "2024-06-15";
/// The audience of the access tokens Trusted Signing takes.
const TRUSTED_SIGNING_SCOPE: &str = "https://codesigning.azure.net/.default";
/// Trusted Signing's and Microsoft Entra's answers are a few kilobytes.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// A time-stamping service's answers are a few kilobytes too, DigiCert's and
/// Microsoft's 6. Anyone between the server and the service can answer for
/// it, and a larger answer would only take longer to check.
const MAX_TIMESTAMP_BYTES: usize = 64 * 1024;
/// How often to ask a service that failed, or asked to be asked again.
const ATTEMPTS: u32 = 4;
/// How long after a failed signing the server signs again: a minute, then
/// twice as long each time, up to an hour.
const RETRY: Backoff = Backoff {
    first: Duration::from_secs(60),
    longest: Duration::from_secs(60 * 60),
};
/// How many days before a certificate file's certificate expires the server
/// starts warning about it.
const EXPIRY_WARNING_DAYS: u32 = 30;
/// How often the server warns about it: signing may run every hour while it
/// fails, and each run reads the certificate.
const EXPIRY_WARNING_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// A release build to sign, one the release key signed.
#[derive(Debug)]
pub struct Source {
    pub path: PathBuf,
    pub file: String,
    pub sha256: String,
    /// Its Authenticode digest, in hexadecimal, which the release key signed.
    pub authenticode_sha256: String,
    /// What Windows calls the program when it asks to run it as an
    /// administrator.
    pub program_name: &'static str,
    /// Whether the signature holds an enrollment slot: the Agent's does.
    pub enrollment_slot: bool,
}

/// A build signed with the company's certificate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedBuild {
    pub file: String,
    /// The release build it was made from.
    pub source_sha256: String,
    pub sha256: String,
}

/// `builds.json`: what the signed builds were made from.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u32,
    /// Who signed them; see [`signer_identity`].
    signer: String,
    /// The origin their signatures name.
    origin: String,
    builds: BTreeMap<String, SignedBuild>,
}

#[derive(Debug)]
enum State {
    Signing,
    Failed(String),
    Signed(Arc<BTreeMap<String, SignedBuild>>),
}

#[derive(Debug)]
pub struct Signer {
    config: WindowsSigningConfig,
    /// The DER root certificates trusted to vouch for the time-stamping
    /// service; see [`timestamp_roots`].
    timestamp_roots: Vec<Vec<u8>>,
    dir: PathBuf,
    origin: String,
    signer: String,
    sources: BTreeMap<String, Source>,
    state: RwLock<State>,
    retry: Backoff,
    expiry_warning: Reminder,
}

/// Says when something is due again: at most once per `interval`.
#[derive(Debug)]
struct Reminder {
    interval: Duration,
    last: Mutex<Option<Instant>>,
}

impl Reminder {
    fn every(interval: Duration) -> Self {
        Self {
            interval,
            last: Mutex::new(None),
        }
    }

    /// Whether it's due now, which it then isn't until `interval` passes.
    fn due(&self) -> bool {
        let mut last = self.last.lock().expect("lock poisoned");
        if last.is_some_and(|last| last.elapsed() < self.interval) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }
}

/// How long to wait before trying again after failures.
#[derive(Debug, Clone, Copy)]
struct Backoff {
    first: Duration,
    longest: Duration,
}

impl Backoff {
    /// The wait after `failures` failures in a row.
    fn after(self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        self.first.saturating_mul(1 << doublings).min(self.longest)
    }
}

impl Signer {
    /// Picks up the builds already signed from `sources`, by this signer and
    /// for `origin`, if every one is.
    pub fn load(
        config: WindowsSigningConfig,
        dir: PathBuf,
        origin: String,
        sources: BTreeMap<String, Source>,
    ) -> anyhow::Result<Self> {
        let signer = signer_identity(&config)?;
        let timestamp_roots = timestamp_roots(&config)?;
        let signer = Self {
            config,
            timestamp_roots,
            dir,
            origin,
            signer,
            sources,
            state: RwLock::new(State::Signing),
            retry: RETRY,
            expiry_warning: Reminder::every(EXPIRY_WARNING_INTERVAL),
        };
        if let Some(builds) = signer.signed_already() {
            // Signing warns about a certificate that expires soon, but it won't run now. It reads
            // the file again and reports what's wrong with it; this only warns.
            if signer.config.certificate.is_some()
                && let Ok((_, certificates)) = load_certificate_file(&signer.config)
            {
                let _ = signer.warn_if_expiring(&certificates[0]);
            }
            *signer.state.write().expect("lock poisoned") = State::Signed(Arc::new(builds));
        }
        Ok(signer)
    }

    fn signed_already(&self) -> Option<BTreeMap<String, SignedBuild>> {
        let record: Record = serde_json::from_slice(&fs::read(self.dir.join(RECORD)).ok()?).ok()?;
        let current = record.format == FORMAT
            && record.signer == self.signer
            && record.origin == self.origin
            && record.builds.len() == self.sources.len()
            && self.sources.iter().all(|(target, source)| {
                record.builds.get(target).is_some_and(|build| {
                    build.file == source.file
                        && build.source_sha256 == source.sha256
                        && sha256_file(&self.dir.join(&build.file))
                            .is_ok_and(|actual| actual == build.sha256)
                })
            });
        current.then_some(record.builds)
    }

    pub fn status(&self) -> SigningStatus {
        match &*self.state.read().expect("lock poisoned") {
            State::Signing => SigningStatus::Signing,
            State::Failed(error) => SigningStatus::Failed(error.clone()),
            State::Signed(_) => SigningStatus::Signed,
        }
    }

    /// The signed builds by target, once signing is done.
    pub fn builds(&self) -> Option<Arc<BTreeMap<String, SignedBuild>>> {
        match &*self.state.read().expect("lock poisoned") {
            State::Signed(builds) => Some(Arc::clone(builds)),
            _ => None,
        }
    }

    /// The signed build named `file`.
    pub fn signed_file(&self, file: &str) -> Option<PathBuf> {
        self.builds()?
            .values()
            .any(|build| build.file == file)
            .then(|| self.dir.join(file))
    }

    /// The signed build of `target`, or why it can't be downloaded.
    pub fn signed_build(&self, target: &str) -> Result<PathBuf, String> {
        match &*self.state.read().expect("lock poisoned") {
            State::Signed(builds) => builds
                .get(target)
                .map(|build| self.dir.join(&build.file))
                .ok_or_else(|| format!("this server has no {target} build")),
            State::Signing => Err(
                "The server is still signing the Windows builds with your code signing certificate. Try again in a few minutes."
                    .to_owned(),
            ),
            State::Failed(_) => Err(
                "The server could not sign the Windows builds with your code signing certificate yet, and keeps trying. Its log says why."
                    .to_owned(),
            ),
        }
    }

    /// Signs every build, then serves them. After a failure it logs why
    /// and tries again, later each time (see [`RETRY`]), until it succeeds;
    /// meanwhile the downloads answer that it couldn't.
    pub async fn sign(&self) {
        let mut failures = 0;
        loop {
            tracing::info!(
                builds = self.sources.len(),
                origin = %self.origin,
                "signing the Windows builds with your code signing certificate"
            );
            let error = match self.sign_all().await {
                Ok(builds) => {
                    tracing::info!("signed the Windows builds with your code signing certificate");
                    *self.state.write().expect("lock poisoned") = State::Signed(Arc::new(builds));
                    return;
                }
                Err(error) => format!("{error:#}"),
            };
            failures += 1;
            let wait = self.retry.after(failures);
            tracing::error!(
                %error,
                retry_in_seconds = wait.as_secs(),
                "could not sign the Windows builds with your code signing certificate; Windows installers and viewer downloads stay unavailable until signing them succeeds, which the server tries again"
            );
            *self.state.write().expect("lock poisoned") = State::Failed(error);
            tokio::time::sleep(wait).await;
        }
    }

    async fn sign_all(&self) -> anyhow::Result<BTreeMap<String, SignedBuild>> {
        let http = http_client()?;
        let key = Key::load(&self.config, &http).await?;
        if let Key::File { certificates, .. } = &key {
            let own = X509::from_der(&certificates[0])?;
            self.warn_if_expiring(&own)?;
        }
        let work = self.dir.join(WORK);
        let prepared = work.clone();
        blocking(move || {
            remove_dir_if_present(&prepared)?;
            fs::create_dir_all(&prepared)
                .with_context(|| format!("could not create {}", prepared.display()))
        })
        .await?;
        let mut builds = BTreeMap::new();
        for (target, source) in &self.sources {
            tracing::info!(target, "signing");
            let signed = self
                .sign_build(&key, &http, source)
                .await
                .with_context(|| format!("could not sign {target}"))?;
            let path = work.join(&source.file);
            let sha256 = blocking(move || {
                fs::write(&path, &signed)
                    .with_context(|| format!("could not write {}", path.display()))?;
                Ok(sha256_file(&path)?)
            })
            .await?;
            builds.insert(
                target.clone(),
                SignedBuild {
                    file: source.file.clone(),
                    source_sha256: source.sha256.clone(),
                    sha256,
                },
            );
        }

        let record = Record {
            format: FORMAT,
            signer: self.signer.clone(),
            origin: self.origin.clone(),
            builds,
        };
        let dir = self.dir.clone();
        blocking(move || {
            // Nothing serves the previous builds while this runs.
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    fs::remove_file(entry.path())?;
                }
            }
            for build in record.builds.values() {
                fs::rename(work.join(&build.file), dir.join(&build.file))?;
            }
            let temporary = dir.join(format!("{RECORD}.new"));
            fs::write(&temporary, serde_json::to_vec_pretty(&record)?)?;
            fs::rename(&temporary, dir.join(RECORD))?;
            remove_dir_if_present(&work)?;
            Ok(record.builds)
        })
        .await
    }

    /// Signs the release build `source`, has the signature dated, and checks
    /// the signed build as an Agent will.
    async fn sign_build(
        &self,
        key: &Key,
        http: &reqwest::Client,
        source: &Source,
    ) -> anyhow::Result<Vec<u8>> {
        let path = source.path.clone();
        let (unsigned, digest) = blocking(move || {
            let unsigned =
                fs::read(&path).with_context(|| format!("could not read {}", path.display()))?;
            let digest = meshrmm_authenticode::image_digest(&unsigned)?;
            Ok((unsigned, digest))
        })
        .await?;
        // What's signed is what the release key signed, even if the file changed since the
        // server checked it.
        if !meshrmm_authenticode::hex(&digest).eq_ignore_ascii_case(&source.authenticode_sha256) {
            bail!(
                "{} is no longer the build the release key signed; reinstall this release's downloads",
                source.file
            );
        }
        let to_be_signed = ToBeSigned::new(
            &digest,
            &Statement {
                origin: Some(&self.origin),
                program_name: Some(source.program_name),
                enrollment_slot: source.enrollment_slot,
            },
        );
        let (signature, certificates) = key.sign(&to_be_signed).await?;
        // Trusted Signing signs with whichever certificate it holds that day.
        let signer = signing_certificate(&certificates, &signature, to_be_signed.message())?;
        check_validity(&signer)?;
        let token = time_stamp(
            http,
            &self.config.timestamp_url(),
            &signature,
            &self.timestamp_roots,
        )
        .await?;
        let signed_data = to_be_signed
            .finish(&certificates, &signature, Some(&token.der))
            .context("the key's signature or certificates are not usable")?;
        let origin = self.origin.clone();
        let enrollment_slot = source.enrollment_slot;
        blocking(move || {
            let signed = meshrmm_authenticode::embed(&unsigned, &signed_data)?;
            let checked = meshrmm_authenticode::verify(&signed)?
                .context("the signed build has no signature")?;
            if checked.image_digest != digest
                || checked.signer.origin.as_deref() != Some(origin.as_str())
                || checked.enrollment_slot.is_some() != enrollment_slot
            {
                bail!("the signed build's signature isn't the one made for it");
            }
            Ok(signed)
        })
        .await
    }

    /// Logs a warning when the certificate file's `certificate` expires
    /// soon, at most once per [`EXPIRY_WARNING_INTERVAL`]. Signatures made
    /// before then stay valid, since they're timestamped, but the next
    /// release can't be signed with it.
    fn warn_if_expiring(&self, certificate: &X509Ref) -> anyhow::Result<()> {
        if let Some(days) = days_left_if_expiring(certificate)?
            && self.expiry_warning.due()
        {
            tracing::warn!(
                certificate = common_name(certificate.subject_name()),
                expires = %certificate.not_after(),
                days,
                "your code signing certificate expires soon; renew it and replace the file, and the server signs again with the new one"
            );
        }
        Ok(())
    }
}

/// The DER root certificates that may vouch for the time-stamping service's
/// certificate: DigiCert's and Microsoft's, and those in the PEM file
/// `timestamp_roots` names, each one the timestamp check can read.
fn timestamp_roots(config: &WindowsSigningConfig) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut roots = vec![
        timestamp::DIGICERT_ROOT.to_vec(),
        timestamp::MICROSOFT_ROOT.to_vec(),
    ];
    if let Some(path) = &config.timestamp_roots {
        let read = || -> anyhow::Result<Vec<Vec<u8>>> {
            let pem = fs::read(path)?;
            let certificates = X509::stack_from_pem(&pem)?;
            if certificates.is_empty() {
                bail!("it holds no PEM certificates");
            }
            let mut roots = Vec::new();
            for (number, certificate) in certificates.iter().enumerate() {
                // OpenSSL reads BER too, which the timestamp check doesn't: one root it can't
                // read would fail every timestamp.
                let der = certificate.to_der()?;
                timestamp::read_root(&der).with_context(|| {
                    format!(
                        "certificate {} of {}, \"{}\"",
                        number + 1,
                        certificates.len(),
                        common_name(certificate.subject_name())
                    )
                })?;
                roots.push(der);
            }
            Ok(roots)
        };
        roots.extend(read().with_context(|| {
            format!(
                "could not read the certificates in downloads.windows_signing.timestamp_roots {}",
                path.display()
            )
        })?);
    }
    Ok(roots)
}

/// Who signs, as the record of the signed builds keeps it: the certificate
/// file's (and private key file's) SHA-256, or the Trusted Signing
/// certificate profile, whose certificate Microsoft renews every few days.
fn signer_identity(config: &WindowsSigningConfig) -> anyhow::Result<String> {
    let read = |path: &Path, name: &str| {
        sha256_file(path).with_context(|| {
            format!(
                "could not read downloads.windows_signing.{name} {}",
                path.display()
            )
        })
    };
    match (&config.certificate, &config.trusted_signing) {
        (Some(certificate), _) => {
            let mut identity = format!("certificate:{}", read(certificate, "certificate")?);
            if let Some(key) = &config.private_key {
                identity = format!("{identity}:{}", read(key, "private_key")?);
            }
            Ok(identity)
        }
        (None, Some(trusted)) => Ok(format!(
            "trusted-signing:{}codesigningaccounts/{}/certificateprofiles/{}",
            with_slash(&trusted.endpoint),
            trusted.account,
            trusted.certificate_profile
        )),
        (None, None) => bail!("downloads.windows_signing needs certificate or trusted_signing"),
    }
}

/// What signs: a private key from a certificate file, or Trusted Signing.
enum Key {
    File {
        key: PKey<Private>,
        /// The DER certificates that came with it.
        certificates: Vec<Vec<u8>>,
    },
    TrustedSigning(Box<TrustedSigning>),
}

impl Key {
    /// Reads the key's files, away from the async threads, since opening a
    /// PKCS #12 file or an encrypted key takes a while.
    async fn load(config: &WindowsSigningConfig, http: &reqwest::Client) -> anyhow::Result<Self> {
        let config = config.clone();
        let http = http.clone();
        blocking(move || Self::read(&config, http)).await
    }

    fn read(config: &WindowsSigningConfig, http: reqwest::Client) -> anyhow::Result<Self> {
        if config.certificate.is_some() {
            let (key, certificates) = load_certificate_file(config)?;
            let certificates = certificates
                .iter()
                .map(|certificate| certificate.to_der())
                .collect::<Result<_, _>>()?;
            return Ok(Self::File { key, certificates });
        }
        let trusted = config
            .trusted_signing
            .clone()
            .context("downloads.windows_signing needs certificate or trusted_signing")?;
        let client_secret = read_secret(
            &trusted.client_secret_file,
            "trusted_signing.client_secret_file",
        )?;
        Ok(Self::TrustedSigning(Box::new(TrustedSigning {
            config: trusted,
            client_secret,
            http,
        })))
    }

    /// Signs `to_be_signed`; returns the signature and the signer's
    /// certificates.
    async fn sign(&self, to_be_signed: &ToBeSigned) -> anyhow::Result<(Vec<u8>, Vec<Vec<u8>>)> {
        match self {
            Self::File { key, certificates } => {
                let mut signer = openssl::sign::Signer::new(MessageDigest::sha256(), key)?;
                let signature = signer
                    .sign_oneshot_to_vec(to_be_signed.message())
                    .context("the private key could not sign")?;
                Ok((signature, certificates.clone()))
            }
            Self::TrustedSigning(service) => service.sign(&to_be_signed.digest()).await,
        }
    }
}

/// The private key in `config.certificate`, or in `config.private_key`, and
/// the certificates in `config.certificate`, the key's own first.
pub fn load_certificate_file(
    config: &WindowsSigningConfig,
) -> anyhow::Result<(PKey<Private>, Vec<X509>)> {
    let path = config
        .certificate
        .as_ref()
        .context("downloads.windows_signing has no certificate")?;
    let contents = fs::read(path).with_context(|| {
        format!(
            "could not read downloads.windows_signing.certificate {}",
            path.display()
        )
    })?;
    let password = config
        .certificate_password_file
        .as_ref()
        .map(|file| read_secret(file, "certificate_password_file"))
        .transpose()?;
    let (key, mut certificates) = if contents.windows(11).any(|window| window == b"-----BEGIN ") {
        let certificates = X509::stack_from_pem(&contents)
            .with_context(|| format!("could not read the certificates in {}", path.display()))?;
        let key_pem = match &config.private_key {
            Some(key_path) => fs::read(key_path).with_context(|| {
                format!(
                    "could not read downloads.windows_signing.private_key {}",
                    key_path.display()
                )
            })?,
            None => contents,
        };
        let key = match &password {
            Some(password) => PKey::private_key_from_pem_passphrase(&key_pem, password.as_bytes())
                .context(
                    "could not read the PEM private key; check certificate_password_file, or set private_key to its file",
                )?,
            None => {
                // Without a callback, OpenSSL would ask for the password on the console and wait.
                let mut asked = false;
                PKey::private_key_from_pem_callback(&key_pem, |_| {
                    asked = true;
                    Ok(0)
                })
                .with_context(|| {
                    if asked {
                        "the PEM private key is encrypted; put its password in a file and set downloads.windows_signing.certificate_password_file to it"
                    } else {
                        "could not read the PEM private key; set private_key to its file if it's in one of its own"
                    }
                })?
            }
        };
        (key, certificates)
    } else {
        if config.private_key.is_some() {
            bail!(
                "{} is a PKCS #12 file, which holds its own key; private_key is only for a PEM certificate",
                path.display()
            );
        }
        let parsed = Pkcs12::from_der(&contents)
            .with_context(|| format!("{} is neither PEM nor PKCS #12", path.display()))?
            .parse2(password.as_deref().unwrap_or(""))
            .context(
                "could not open the PKCS #12 file; check its password, and if it uses legacy encryption, convert it (see docs/self-hosting.md)",
            )?;
        let key = parsed
            .pkey
            .context("the PKCS #12 file has no private key")?;
        let mut certificates: Vec<X509> = parsed.cert.into_iter().collect();
        certificates.extend(parsed.ca.into_iter().flatten());
        (key, certificates)
    };
    let own = certificates
        .iter()
        .position(|certificate| {
            certificate
                .public_key()
                .is_ok_and(|public| public.public_eq(&key))
        })
        .with_context(|| format!("no certificate in {} is the private key's", path.display()))?;
    certificates.swap(0, own);
    Ok((key, certificates))
}

/// Signs with an Azure Trusted Signing certificate profile, as the
/// Microsoft Entra application `config.client_id`.
struct TrustedSigning {
    config: TrustedSigningConfig,
    client_secret: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct AccessToken {
    access_token: String,
}

#[derive(Deserialize)]
struct Operation {
    id: Option<String>,
    status: String,
    result: Option<OperationResult>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationResult {
    signature: String,
    signing_certificate: String,
}

impl TrustedSigning {
    /// Has the certificate profile sign the SHA-256 digest `digest`; returns
    /// the RSA signature and the certificates it signed with, which
    /// Microsoft renews every few days.
    async fn sign(&self, digest: &[u8; 32]) -> anyhow::Result<(Vec<u8>, Vec<Vec<u8>>)> {
        let token = self.access_token().await?;
        let profile = format!(
            "{}codesigningaccounts/{}/certificateprofiles/{}",
            with_slash(&self.config.endpoint),
            self.config.account,
            self.config.certificate_profile
        );
        let body = serde_json::to_vec(&serde_json::json!({
            "signatureAlgorithm": "RS256",
            "digest": BASE64.encode(digest),
        }))?;
        let submit = format!("{profile}:sign?api-version={TRUSTED_SIGNING_API_VERSION}");
        let mut operation: Operation = send(MAX_RESPONSE_BYTES, || {
            self.http
                .post(&submit)
                .bearer_auth(&token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.clone())
        })
        .await
        .and_then(|body| {
            serde_json::from_slice(&body)
                .context("Trusted Signing's answer is not a sign operation")
        })
        .context("Trusted Signing did not take the request to sign")?;
        let id = operation
            .id
            .clone()
            .context("Trusted Signing's answer has no operation ID")?;
        let started = Instant::now();
        let mut polls = 0_u64;
        while matches!(
            operation.status.as_str(),
            "NotStarted" | "InProgress" | "Running"
        ) {
            if started.elapsed() > TRUSTED_SIGNING_TIMEOUT {
                bail!("Trusted Signing did not sign within {TRUSTED_SIGNING_TIMEOUT:?}");
            }
            tokio::time::sleep(Duration::from_millis((50 + 10 * polls).min(1000))).await;
            polls += 1;
            let status = format!("{profile}/sign/{id}?api-version={TRUSTED_SIGNING_API_VERSION}");
            operation = send(MAX_RESPONSE_BYTES, || {
                self.http.get(&status).bearer_auth(&token)
            })
            .await
            .and_then(|body| {
                serde_json::from_slice(&body)
                    .context("Trusted Signing's answer is not a sign operation")
            })
            .context("could not ask Trusted Signing how signing goes")?;
        }
        if operation.status != "Succeeded" {
            bail!(
                "Trusted Signing's sign operation {id} ended {}",
                operation.status
            );
        }
        let result = operation
            .result
            .context("Trusted Signing's finished operation has no result")?;
        let signature = BASE64
            .decode(&result.signature)
            .context("Trusted Signing's signature is not base64")?;
        let certificates = trusted_signing_certificates(&result.signing_certificate)?;
        Ok((signature, certificates))
    }

    /// An access token for Trusted Signing, from Microsoft Entra.
    async fn access_token(&self) -> anyhow::Result<String> {
        let url = with_slash(&self.config.authority)
            .join(&format!("{}/oauth2/v2.0/token", self.config.tenant_id))?;
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "client_credentials")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("client_secret", &self.client_secret)
            .append_pair("scope", TRUSTED_SIGNING_SCOPE)
            .finish();
        let body = send(MAX_RESPONSE_BYTES, || {
            self.http
                .post(url.clone())
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(form.clone())
        })
        .await
        .context("Microsoft Entra refused the application's client ID and secret")?;
        let token: AccessToken = serde_json::from_slice(&body)
            .context("Microsoft Entra's answer has no access token")?;
        Ok(token.access_token)
    }
}

/// The certificates in Trusted Signing's `signingCertificate`: base64 of a
/// PKCS #7 bundle or of DER certificates, which some answers encode in
/// base64 twice.
fn trusted_signing_certificates(encoded: &str) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut bytes = BASE64
        .decode(encoded.trim())
        .context("Trusted Signing's certificates are not base64")?;
    if bytes.first() != Some(&0x30) {
        let text: String = String::from_utf8(bytes)
            .context("Trusted Signing's certificates are neither DER nor base64")?
            .split_whitespace()
            .collect();
        bytes = BASE64
            .decode(text)
            .context("Trusted Signing's certificates are neither DER nor base64")?;
    }
    if let Ok(bundle) = Pkcs7::from_der(&bytes)
        && let Some(certificates) = bundle.signed().and_then(|signed| signed.certificates())
    {
        return certificates
            .iter()
            .map(|certificate| Ok(certificate.to_der()?))
            .collect();
    }
    // Certificates one after another.
    let mut certificates = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let certificate = X509::from_der(rest)
            .context("Trusted Signing's certificates are not X.509 certificates")?;
        let der = certificate.to_der()?;
        rest = rest
            .get(der.len()..)
            .context("Trusted Signing's certificates are malformed")?;
        certificates.push(der);
    }
    if certificates.is_empty() {
        bail!("Trusted Signing sent no certificates");
    }
    Ok(certificates)
}

/// Has the time-stamping service at `url` date `signature` (RFC 3161), and
/// checks that a time-stamping authority signed the token it answers with,
/// whose certificate chains to one of the DER certificates `roots`. Windows
/// checks the chain again with its own roots, and its revocation.
async fn time_stamp(
    http: &reqwest::Client,
    url: &Url,
    signature: &[u8],
    roots: &[Vec<u8>],
) -> anyhow::Result<timestamp::Token> {
    let mut nonce = [0; 8];
    openssl::rand::rand_bytes(&mut nonce)?;
    let nonce = u64::from_be_bytes(nonce);
    let request = timestamp::request(signature, nonce);
    let response = send(MAX_TIMESTAMP_BYTES, || {
        http.post(url.clone())
            .header(header::CONTENT_TYPE, timestamp::REQUEST_TYPE)
            .body(request.clone())
    })
    .await
    .with_context(|| format!("the time-stamping service {url} did not answer"))?;
    // Checking the chain is signature checks, which keep a thread busy.
    let (signature, roots) = (signature.to_vec(), roots.to_vec());
    blocking(move || {
        let now = std::time::SystemTime::now();
        Ok(timestamp::token(&response, &signature, nonce, now, &roots)?)
    })
    .await
    .with_context(|| format!("the time-stamping service {url} did not date the signature"))
}

/// Sends the request `make` makes until it succeeds, asking again a few
/// times after a failure to connect, a server error or a request to slow
/// down; returns the body, which may be at most `limit` bytes.
async fn send(limit: usize, make: impl Fn() -> reqwest::RequestBuilder) -> anyhow::Result<Vec<u8>> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let retry = match make().send().await {
            Ok(response) if response.status().is_success() => {
                return read_limited(response, limit).await;
            }
            Ok(response) => {
                let status = response.status();
                let retry_after = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(|seconds| Duration::from_secs(seconds.min(60)));
                let body = read_limited(response, limit).await.unwrap_or_default();
                let error = anyhow::anyhow!(
                    "it answered {status}: {}",
                    String::from_utf8_lossy(&body[..body.len().min(500)]).trim()
                );
                if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
                    return Err(error);
                }
                (error, retry_after)
            }
            Err(error) => (anyhow::Error::new(error.without_url()), None),
        };
        let (error, retry_after) = retry;
        if attempt >= ATTEMPTS {
            return Err(error);
        }
        let wait = retry_after.unwrap_or(Duration::from_secs(1 << attempt));
        tracing::debug!(%error, ?wait, "asking again");
        tokio::time::sleep(wait).await;
    }
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > limit {
            bail!("the answer is larger than {limit} bytes");
        }
    }
    Ok(body)
}

/// The client for the time-stamping service and Trusted Signing. It never
/// follows redirects, so the access token and client secret go nowhere
/// else.
fn http_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .user_agent(concat!("MeshRMM/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// `url` ending in `/`, so joining a path keeps all of it.
fn with_slash(url: &Url) -> Url {
    let mut url = url.clone();
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    url
}

/// The contents of a file that holds only a password or secret, without a
/// final line break.
fn read_secret(path: &Path, name: &str) -> anyhow::Result<String> {
    let contents = fs::read_to_string(path).with_context(|| {
        format!(
            "could not read downloads.windows_signing.{name} {}",
            path.display()
        )
    })?;
    Ok(contents.trim_end_matches(['\r', '\n']).to_owned())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

fn remove_dir_if_present(path: &Path) -> anyhow::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Checks that the configured key signs as a code signing certificate whose
/// signatures Windows can check, and that the time-stamping service dates
/// them with a timestamp its authority signed, which a trusted root vouches
/// for; returns a description of both. With Trusted Signing this makes one
/// signature.
pub async fn check(config: &WindowsSigningConfig) -> anyhow::Result<String> {
    let roots = timestamp_roots(config)?;
    let http = http_client()?;
    let key = Key::load(config, &http).await?;
    let to_be_signed = ToBeSigned::new(&[0; 32], &Statement::default());
    let (signature, certificates) = key.sign(&to_be_signed).await?;
    to_be_signed
        .finish(&certificates, &signature, None)
        .context("the key's signature or certificates are not usable")?;
    let signer = signing_certificate(&certificates, &signature, to_be_signed.message())?;
    check_validity(&signer)?;
    let description = match &key {
        Key::File { .. } => {
            let mut description = format!(
                "certificate \"{}\" issued by \"{}\", which expires on {}",
                common_name(signer.subject_name()),
                common_name(signer.issuer_name()),
                signer.not_after()
            );
            if let Some(days) = days_left_if_expiring(&signer)? {
                description.push_str(&format!(
                    " (in {days} days: renew it and replace the file soon)"
                ));
            }
            description
        }
        Key::TrustedSigning(service) => format!(
            "Trusted Signing certificate profile {}/{}, now as \"{}\"",
            service.config.account,
            service.config.certificate_profile,
            common_name(signer.subject_name())
        ),
    };
    let url = config.timestamp_url();
    let token = time_stamp(&http, &url, &signature, &roots).await?;
    Ok(format!(
        "{description}, and dated by {url}, signed by \"{}\", whose certificate chains to the root \"{}\"",
        token.authority, token.root
    ))
}

fn common_name(name: &X509NameRef) -> String {
    name.entries_by_nid(Nid::COMMONNAME)
        .chain(name.entries_by_nid(Nid::ORGANIZATIONNAME))
        .find_map(|entry| entry.data().to_string().ok())
        .unwrap_or_else(|| "an unnamed signer".to_owned())
}

/// The certificate among `certificates` whose key made `signature` of
/// `message`.
fn signing_certificate(
    certificates: &[Vec<u8>],
    signature: &[u8],
    message: &[u8],
) -> anyhow::Result<X509> {
    certificates
        .iter()
        .filter_map(|der| X509::from_der(der).ok())
        .find(|certificate| {
            certificate.public_key().is_ok_and(|key| {
                openssl::sign::Verifier::new(MessageDigest::sha256(), &key)
                    .and_then(|mut verifier| verifier.verify_oneshot(signature, message))
                    .unwrap_or(false)
            })
        })
        .context("none of the key's certificates is the one it signs with")
}

/// Fails unless `certificate` is valid now: Windows refuses a signature
/// made outside its certificate's validity, timestamp or not.
fn check_validity(certificate: &X509Ref) -> anyhow::Result<()> {
    let now = Asn1Time::days_from_now(0)?;
    let name = common_name(certificate.subject_name());
    if certificate.not_before() > now.as_ref() {
        bail!(
            "the code signing certificate \"{name}\" isn't valid until {}",
            certificate.not_before()
        );
    }
    if certificate.not_after() < now.as_ref() {
        bail!(
            "the code signing certificate \"{name}\" expired on {}; renew it and replace the file",
            certificate.not_after()
        );
    }
    Ok(())
}

/// How many days `certificate` has left, if it expires within
/// [`EXPIRY_WARNING_DAYS`].
fn days_left_if_expiring(certificate: &X509Ref) -> anyhow::Result<Option<i32>> {
    let soon = Asn1Time::days_from_now(EXPIRY_WARNING_DAYS)?;
    if certificate.not_after() > soon.as_ref() {
        return Ok(None);
    }
    let left = Asn1Time::days_from_now(0)?.diff(certificate.not_after())?;
    Ok(Some(left.days))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_trusted_signing_certificates_however_they_are_encoded() {
        let signer = meshrmm_authenticode::testing::TestSigner::new("Contoso Ltd");
        let certificates = signer.certificates().to_vec();
        let concatenated: Vec<u8> = certificates.concat();
        // DER certificates, in base64, and in base64 twice.
        let once = BASE64.encode(&concatenated);
        assert_eq!(trusted_signing_certificates(&once).unwrap(), certificates);
        let twice = BASE64.encode(
            once.as_bytes()
                .chunks(64)
                .collect::<Vec<_>>()
                .join(&b"\r\n"[..]),
        );
        assert_eq!(trusted_signing_certificates(&twice).unwrap(), certificates);
        // A PKCS #7 bundle of them, as `openssl crl2pkcs7 -nocrl` makes.
        let der = |tag: u8, parts: &[&[u8]]| {
            let contents = parts.concat();
            let mut encoded = vec![tag];
            match contents.len() {
                length @ 0..=0x7f => encoded.push(length as u8),
                length => {
                    let bytes = (length as u32).to_be_bytes();
                    let start = bytes.iter().position(|byte| *byte != 0).unwrap();
                    encoded.push(0x80 | (4 - start) as u8);
                    encoded.extend_from_slice(&bytes[start..]);
                }
            }
            encoded.extend_from_slice(&contents);
            encoded
        };
        let signed_data_oid = [
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02,
        ];
        let data_oid = [
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let bundle = der(
            0x30,
            &[
                &signed_data_oid,
                &der(
                    0xa0,
                    &[&der(
                        0x30,
                        &[
                            &[0x02, 0x01, 0x01],
                            &der(0x31, &[]),
                            &der(0x30, &[&data_oid]),
                            &der(0xa0, &[&concatenated]),
                            &der(0x31, &[]),
                        ],
                    )],
                ),
            ],
        );
        let mut read = trusted_signing_certificates(&BASE64.encode(bundle)).unwrap();
        read.sort();
        let mut expected = certificates.clone();
        expected.sort();
        assert_eq!(read, expected);
        assert!(trusted_signing_certificates("not base64!").is_err());
    }

    #[test]
    fn opens_pkcs12_files_as_windows_and_openssl_3_export_them() {
        use openssl::{rsa::Rsa, symm::Cipher};
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = openssl::x509::X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "Contoso Ltd").unwrap();
        let name = name.build();
        let mut certificate = X509::builder().unwrap();
        certificate.set_version(2).unwrap();
        certificate.set_subject_name(&name).unwrap();
        certificate.set_issuer_name(&name).unwrap();
        certificate.set_pubkey(&key).unwrap();
        certificate
            .set_not_before(&openssl::asn1::Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        certificate
            .set_not_after(&openssl::asn1::Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        certificate
            .sign(&key, openssl::hash::MessageDigest::sha256())
            .unwrap();
        let certificate = certificate.build();

        let directory = tempfile::tempdir().unwrap();
        let password = directory.path().join("password");
        fs::write(&password, "correct horse\n").unwrap();
        let config = |file: &str, private_key: Option<&str>| WindowsSigningConfig {
            certificate: Some(directory.path().join(file)),
            certificate_password_file: Some(password.clone()),
            private_key: private_key.map(|key| directory.path().join(key)),
            trusted_signing: None,
            timestamp_url: None,
            timestamp_roots: None,
        };
        let pkcs12 = |encryption: Option<Nid>| {
            let mut builder = Pkcs12::builder();
            builder.name("code signing").pkey(&key).cert(&certificate);
            if let Some(encryption) = encryption {
                builder.key_algorithm(encryption).cert_algorithm(encryption);
            }
            builder
                .build2("correct horse")
                .map(|built| built.to_der().unwrap())
        };
        let loaded = |file: &str, private_key: Option<&str>| {
            load_certificate_file(&config(file, private_key)).map(|(loaded, certificates)| {
                assert!(loaded.public_eq(&key));
                assert_eq!(
                    certificates[0].to_der().unwrap(),
                    certificate.to_der().unwrap()
                );
            })
        };

        // AES, as OpenSSL 3 and Windows export by default, and Triple DES, as
        // Windows can.
        fs::write(directory.path().join("aes.pfx"), pkcs12(None).unwrap()).unwrap();
        loaded("aes.pfx", None).unwrap();
        let triple_des = pkcs12(Some(Nid::PBE_WITHSHA1AND3_KEY_TRIPLEDES_CBC)).unwrap();
        fs::write(directory.path().join("3des.pfx"), triple_des).unwrap();
        loaded("3des.pfx", None).unwrap();
        // Not RC2, which only OpenSSL's legacy provider has.
        assert!(pkcs12(Some(Nid::PBE_WITHSHA1AND40BITRC2_CBC)).is_err());
        // A PKCS #12 file holds its own key.
        let error = loaded("aes.pfx", Some("key.pem")).unwrap_err().to_string();
        assert!(error.contains("only for a PEM certificate"), "{error}");

        // A PEM certificate with its encrypted key in a file of its own, or
        // in the same file.
        let encrypted = key
            .private_key_to_pem_pkcs8_passphrase(Cipher::aes_256_cbc(), b"correct horse")
            .unwrap();
        fs::write(directory.path().join("key.pem"), &encrypted).unwrap();
        fs::write(
            directory.path().join("certificate.pem"),
            certificate.to_pem().unwrap(),
        )
        .unwrap();
        loaded("certificate.pem", Some("key.pem")).unwrap();
        fs::write(
            directory.path().join("both.pem"),
            [certificate.to_pem().unwrap(), encrypted].concat(),
        )
        .unwrap();
        loaded("both.pem", None).unwrap();
        // Without its password file, an encrypted key is an error that says so, rather than
        // OpenSSL asking for the password on the console.
        let error = load_certificate_file(&WindowsSigningConfig {
            certificate_password_file: None,
            ..config("both.pem", None)
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("the PEM private key is encrypted"),
            "{error}"
        );
        fs::write(&password, "wrong").unwrap();
        assert!(loaded("both.pem", None).is_err());
        assert!(loaded("aes.pfx", None).is_err());
    }

    /// A certificate for `name` valid from `not_before` to `not_after`, in
    /// days from now.
    fn certificate_valid(name: &str, not_before: i64, not_after: i64) -> X509 {
        use openssl::rsa::Rsa;
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut subject = openssl::x509::X509NameBuilder::new().unwrap();
        subject.append_entry_by_text("CN", name).unwrap();
        let subject = subject.build();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let day = |days: i64| Asn1Time::from_unix(now + days * 86_400).unwrap();
        let mut certificate = X509::builder().unwrap();
        certificate.set_version(2).unwrap();
        certificate.set_subject_name(&subject).unwrap();
        certificate.set_issuer_name(&subject).unwrap();
        certificate.set_pubkey(&key).unwrap();
        certificate.set_not_before(&day(not_before)).unwrap();
        certificate.set_not_after(&day(not_after)).unwrap();
        certificate.sign(&key, MessageDigest::sha256()).unwrap();
        certificate.build()
    }

    #[test]
    fn signs_only_while_the_certificate_is_valid() {
        check_validity(&certificate_valid("Contoso Ltd", -1, 365)).unwrap();
        let error = check_validity(&certificate_valid("Contoso Ltd", -365, -1))
            .unwrap_err()
            .to_string();
        assert!(error.contains("\"Contoso Ltd\" expired on"), "{error}");
        let error = check_validity(&certificate_valid("Contoso Ltd", 1, 365))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("\"Contoso Ltd\" isn't valid until"),
            "{error}"
        );

        // And warns when it expires soon.
        assert_eq!(
            days_left_if_expiring(&certificate_valid("Contoso Ltd", -1, 365)).unwrap(),
            None
        );
        let days = days_left_if_expiring(&certificate_valid("Contoso Ltd", -1, 10))
            .unwrap()
            .unwrap();
        assert!((9..=10).contains(&days), "{days}");
    }

    #[test]
    fn waits_longer_after_each_failure_up_to_an_hour() {
        let waits: Vec<u64> = (1..=8)
            .map(|failures| RETRY.after(failures).as_secs())
            .collect();
        assert_eq!(waits, [60, 120, 240, 480, 960, 1920, 3600, 3600]);
        assert_eq!(RETRY.after(u32::MAX), Duration::from_secs(3600));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keeps_trying_to_sign_until_it_signs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A time-stamping service that refuses the first two requests.
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        let tsa = axum::Router::new().route(
            "/",
            axum::routing::post(move |body: axum::body::Bytes| {
                let counted = Arc::clone(&counted);
                async move {
                    if counted.fetch_add(1, Ordering::SeqCst) < 2 {
                        return (StatusCode::BAD_REQUEST, b"not now".to_vec());
                    }
                    (
                        StatusCode::OK,
                        meshrmm_authenticode::testing::timestamp_response(&body),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, tsa).await.unwrap() });

        let directory = tempfile::tempdir().unwrap();
        let mut signer = signer_of_an_agent(
            directory.path(),
            &code_signing_pem("Contoso Ltd", None),
            &format!("http://{address}/"),
        );
        signer.retry = Backoff {
            first: Duration::from_millis(300),
            longest: Duration::from_millis(600),
        };
        let signer = Arc::new(signer);
        let signing = tokio::spawn({
            let signer = Arc::clone(&signer);
            async move { signer.sign().await }
        });

        // It fails, says so, and tries again.
        let mut failed = None;
        for _ in 0..100 {
            if let SigningStatus::Failed(error) = signer.status() {
                failed = Some(error);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let failed = failed.expect("signing never failed");
        assert!(failed.contains("answered 400 Bad Request"), "{failed}");
        let unavailable = signer.signed_build("agent-windows-x64").unwrap_err();
        assert!(unavailable.contains("keeps trying"), "{unavailable}");
        tokio::time::timeout(Duration::from_secs(30), signing)
            .await
            .expect("signing never succeeded")
            .unwrap();
        assert_eq!(signer.status(), SigningStatus::Signed);
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        signer.signed_build("agent-windows-x64").unwrap();
    }

    #[tokio::test]
    async fn signs_nothing_outside_the_certificate_s_validity() {
        for (validity, expected) in [
            (((2020, 1, 1), (2021, 1, 1)), "expired on"),
            (((2099, 1, 1), (2100, 1, 1)), "isn't valid until"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            // Nothing gets as far as the time-stamping service.
            let signer = signer_of_an_agent(
                directory.path(),
                &code_signing_pem("Contoso Ltd", Some(validity)),
                "http://127.0.0.1:9/",
            );
            let error = format!("{:#}", signer.sign_all().await.unwrap_err());
            assert!(error.contains(expected), "{error}");
            let error = format!("{:#}", check(&signer.config).await.unwrap_err());
            assert!(error.contains(expected), "{error}");
        }
    }

    /// A signer of an Agent build in `directory` with the certificate and
    /// key `pem`, dated by the time-stamping service at `tsa`.
    fn signer_of_an_agent(directory: &Path, pem: &str, tsa: &str) -> Signer {
        let certificate = directory.join("code-signing.pem");
        fs::write(&certificate, pem).unwrap();
        let build = meshrmm_authenticode::testing::pe(b"agent");
        let release = directory.join("agent.exe");
        fs::write(&release, &build).unwrap();
        let roots = directory.join("timestamp-roots.pem");
        fs::write(&roots, test_timestamp_root_pem()).unwrap();
        let config = WindowsSigningConfig {
            certificate: Some(certificate),
            certificate_password_file: None,
            private_key: None,
            trusted_signing: None,
            timestamp_url: Some(Url::parse(tsa).unwrap()),
            timestamp_roots: Some(roots),
        };
        let sources = [(
            "agent-windows-x64".to_owned(),
            Source {
                sha256: sha256_file(&release).unwrap(),
                path: release,
                file: "agent.exe".to_owned(),
                authenticode_sha256: meshrmm_authenticode::hex(
                    &meshrmm_authenticode::image_digest(&build).unwrap(),
                ),
                program_name: "MeshRMM Agent",
                enrollment_slot: true,
            },
        )]
        .into();
        Signer::load(
            config,
            directory.join(DIR),
            "https://rmm.example.com".to_owned(),
            sources,
        )
        .unwrap()
    }

    /// The root of the stand-in time-stamping service's certificates, as PEM.
    fn test_timestamp_root_pem() -> Vec<u8> {
        X509::from_der(&meshrmm_authenticode::testing::timestamp_root())
            .unwrap()
            .to_pem()
            .unwrap()
    }

    /// A stand-in time-stamping service on this computer; its URL.
    async fn time_stamping_service() -> String {
        let tsa = axum::Router::new().route(
            "/",
            axum::routing::post(|body: axum::body::Bytes| async move {
                meshrmm_authenticode::testing::timestamp_response(&body)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, tsa).await.unwrap() });
        format!("http://{address}/")
    }

    #[tokio::test]
    async fn dates_signatures_only_with_authorities_a_trusted_root_vouches_for() {
        let tsa = time_stamping_service().await;
        let directory = tempfile::tempdir().unwrap();
        let mut signer = signer_of_an_agent(
            directory.path(),
            &code_signing_pem("Contoso Ltd", None),
            &tsa,
        );
        // DigiCert's and Microsoft's roots, and the stand-in's.
        assert_eq!(signer.timestamp_roots.len(), 3);
        let description = check(&signer.config).await.unwrap();
        assert!(
            description.ends_with(&format!(
                "dated by {tsa}, signed by \"MeshRMM test timestamps\", whose certificate chains to the root \"MeshRMM test timestamp root\""
            )),
            "{description}"
        );
        signer.sign_all().await.unwrap();

        // Without the stand-in's root, its timestamps date nothing.
        signer.config.timestamp_roots = None;
        signer.timestamp_roots = timestamp_roots(&signer.config).unwrap();
        for error in [
            signer.sign_all().await.unwrap_err(),
            check(&signer.config).await.unwrap_err(),
        ] {
            let error = format!("{error:#}");
            assert!(
                error.contains(&format!("the time-stamping service {tsa} did not date the signature"))
                    && error.contains(
                        "the timestamp's authority, MeshRMM test timestamps, isn't vouched for by a root trusted for timestamps"
                    ),
                "{error}"
            );
        }
    }

    #[test]
    fn reads_the_timestamp_roots_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("roots.pem");
        let config = WindowsSigningConfig {
            certificate: Some(directory.path().join("code-signing.pfx")),
            certificate_password_file: None,
            private_key: None,
            trusted_signing: None,
            timestamp_url: Some(Url::parse("http://timestamp.example.com").unwrap()),
            timestamp_roots: Some(path.clone()),
        };
        let root = test_timestamp_root_pem();
        let other = certificate_valid("Another root", -1, 365).to_pem().unwrap();
        fs::write(&path, [root, other.clone()].concat()).unwrap();
        let roots = timestamp_roots(&config).unwrap();
        assert_eq!(
            roots,
            [
                timestamp::DIGICERT_ROOT.to_vec(),
                timestamp::MICROSOFT_ROOT.to_vec(),
                meshrmm_authenticode::testing::timestamp_root(),
                X509::from_pem(&other).unwrap().to_der().unwrap(),
            ]
        );
        for contents in [
            &b""[..],
            b"not PEM",
            b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        ] {
            fs::write(&path, contents).unwrap();
            let error = format!("{:#}", timestamp_roots(&config).unwrap_err());
            assert!(
                error.contains(
                    "could not read the certificates in downloads.windows_signing.timestamp_roots"
                ),
                "{error}"
            );
        }
        // A root OpenSSL reads, as BER, but the timestamp check doesn't, which would fail every
        // timestamp: the file is refused, naming it.
        let ber = X509::from_der(&with_ber_inside(
            &meshrmm_authenticode::testing::timestamp_root(),
        ))
        .unwrap()
        .to_pem()
        .unwrap();
        fs::write(&path, [other, ber].concat()).unwrap();
        let error = format!("{:#}", timestamp_roots(&config).unwrap_err());
        assert!(
            error.contains("downloads.windows_signing.timestamp_roots")
                && error.contains(
                    "certificate 2 of 2, \"MeshRMM test timestamp root\": MeshRMM can't read it as a DER certificate: an element's length is not in its shortest form"
                ),
            "{error}"
        );
        fs::remove_file(&path).unwrap();
        assert!(timestamp_roots(&config).is_err());
        assert_eq!(
            timestamp_roots(&WindowsSigningConfig {
                timestamp_roots: None,
                ..config
            })
            .unwrap()
            .len(),
            2
        );
    }

    /// The certificate `der` with its TBSCertificate's version written with
    /// a length in a longer form than it needs, as BER allows and DER
    /// doesn't. Both lengths around it must take two bytes.
    fn with_ber_inside(der: &[u8]) -> Vec<u8> {
        let length = |at: usize| usize::from(u16::from_be_bytes([der[at], der[at + 1]]));
        assert_eq!(
            (der[..2].to_vec(), der[4..6].to_vec(), der[8..13].to_vec()),
            (
                vec![0x30, 0x82],
                vec![0x30, 0x82],
                vec![0xa0, 0x03, 0x02, 0x01, 0x02]
            )
        );
        let (outer, tbs) = (length(2), length(6));
        let mut ber = vec![0x30, 0x82];
        ber.extend_from_slice(&u16::try_from(outer + 1).unwrap().to_be_bytes());
        ber.extend_from_slice(&[0x30, 0x82]);
        ber.extend_from_slice(&u16::try_from(tbs + 1).unwrap().to_be_bytes());
        ber.extend_from_slice(&[0xa0, 0x81, 0x03]);
        ber.extend_from_slice(&der[10..]);
        ber
    }

    #[tokio::test]
    async fn a_time_stamping_service_s_answer_is_at_most_64_kilobytes() {
        let tsa = axum::Router::new().route(
            "/",
            axum::routing::post(|| async { vec![0_u8; MAX_TIMESTAMP_BYTES + 1] }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, tsa).await.unwrap() });
        let roots = [meshrmm_authenticode::testing::timestamp_root()];
        let error = time_stamp(&http_client().unwrap(), &url, b"signature", &roots)
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("did not answer: the answer is larger than 65536 bytes"),
            "{error}"
        );
    }

    #[test]
    fn warns_about_an_expiring_certificate_once_a_day() {
        let directory = tempfile::tempdir().unwrap();
        let mut signer = signer_of_an_agent(
            directory.path(),
            &code_signing_pem("Contoso Ltd", None),
            "http://127.0.0.1:9/",
        );
        let expiring = certificate_valid("Contoso Ltd", -1, 10);
        let warnings = |signer: &Signer| {
            logged(|| {
                for _ in 0..3 {
                    signer.warn_if_expiring(&expiring).unwrap();
                }
                signer
                    .warn_if_expiring(&certificate_valid("Contoso Ltd", -1, 365))
                    .unwrap();
            })
            .iter()
            .filter(|line| line.contains("your code signing certificate expires soon"))
            .count()
        };
        assert_eq!(warnings(&signer), 1);
        assert_eq!(warnings(&signer), 0);
        signer.expiry_warning = Reminder::every(Duration::ZERO);
        assert_eq!(warnings(&signer), 3);
    }

    /// Log lines written while `f` runs.
    fn logged(f: impl FnOnce()) -> Vec<String> {
        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl tracing_subscriber::fmt::MakeWriter<'_> for Capture {
            type Writer = Self;
            fn make_writer(&self) -> Self {
                self.clone()
            }
        }
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// A date as (year, month, day).
    type Day = (i32, u8, u8);

    /// A code signing certificate for `subject` with its private key, issued
    /// by a throwaway CA, as PEM: the certificate, the CA's, then the key.
    /// It's valid from the first day of `validity` to the second, or as
    /// rcgen makes it by default.
    fn code_signing_pem(subject: &str, validity: Option<(Day, Day)>) -> String {
        use rcgen::{
            BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
            KeyPair, KeyUsagePurpose,
        };
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "MeshRMM test code signing CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca_key = KeyPair::generate().unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name.push(DnType::CommonName, subject);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::CodeSigning];
        if let Some(((from_year, from_month, from_day), (to_year, to_month, to_day))) = validity {
            params.not_before = rcgen::date_time_ymd(from_year, from_month, from_day);
            params.not_after = rcgen::date_time_ymd(to_year, to_month, to_day);
        }
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &issuer).unwrap();
        format!("{}{}{}", certificate.pem(), ca.pem(), key.serialize_pem())
    }

    #[test]
    fn joins_paths_below_a_url_s_own() {
        let url = Url::parse("https://eus.codesigning.azure.net").unwrap();
        assert_eq!(
            with_slash(&url)
                .join("codesigningaccounts/a")
                .unwrap()
                .as_str(),
            "https://eus.codesigning.azure.net/codesigningaccounts/a"
        );
        let url = Url::parse("https://login.example.com/prefix").unwrap();
        assert_eq!(
            with_slash(&url).join("tenant/oauth2").unwrap().as_str(),
            "https://login.example.com/prefix/tenant/oauth2"
        );
    }
}
