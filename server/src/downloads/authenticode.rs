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
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use meshrmm_authenticode::{Statement, ToBeSigned, timestamp};
use openssl::{
    hash::MessageDigest,
    nid::Nid,
    pkcs7::Pkcs7,
    pkcs12::Pkcs12,
    pkey::{PKey, Private},
    x509::{X509, X509NameRef},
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
/// Time-stamp and Trusted Signing answers are a few kilobytes.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// How often to ask a service that failed, or asked to be asked again.
const ATTEMPTS: u32 = 4;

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
    dir: PathBuf,
    origin: String,
    signer: String,
    sources: BTreeMap<String, Source>,
    state: RwLock<State>,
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
        let signer = Self {
            config,
            dir,
            origin,
            signer,
            sources,
            state: RwLock::new(State::Signing),
        };
        if let Some(builds) = signer.signed_already() {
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
                "The server could not sign the Windows builds with your code signing certificate. Its log says why."
                    .to_owned(),
            ),
        }
    }

    /// Signs every build, then serves them. Takes as long as the key and
    /// the time-stamping service take.
    pub async fn sign(&self) {
        tracing::info!(
            builds = self.sources.len(),
            origin = %self.origin,
            "signing the Windows builds with your code signing certificate"
        );
        let state = match self.sign_all().await {
            Ok(builds) => {
                tracing::info!("signed the Windows builds with your code signing certificate");
                State::Signed(Arc::new(builds))
            }
            Err(error) => {
                let error = format!("{error:#}");
                tracing::error!(
                    %error,
                    "could not sign the Windows builds with your code signing certificate; Windows installers and viewer downloads stay unavailable until a restart signs them"
                );
                State::Failed(error)
            }
        };
        *self.state.write().expect("lock poisoned") = state;
    }

    async fn sign_all(&self) -> anyhow::Result<BTreeMap<String, SignedBuild>> {
        let http = http_client()?;
        let key = Key::load(&self.config, &http)?;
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
        let token = time_stamp(http, &self.config.timestamp_url, &signature).await?;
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
    fn load(config: &WindowsSigningConfig, http: &reqwest::Client) -> anyhow::Result<Self> {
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
            http: http.clone(),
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
            Some(password) => PKey::private_key_from_pem_passphrase(&key_pem, password.as_bytes()),
            None => PKey::private_key_from_pem(&key_pem),
        }
        .context(
            "could not read the PEM private key; check certificate_password_file if it is encrypted, or set private_key to its file",
        )?;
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
        let mut operation: Operation = send(|| {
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
            operation = send(|| self.http.get(&status).bearer_auth(&token))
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
        let body = send(|| {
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
/// checks that a time-stamping authority signed the token it answers with.
/// Whether Windows trusts that authority, nothing here can tell: the server
/// doesn't know which roots Windows trusts.
async fn time_stamp(
    http: &reqwest::Client,
    url: &Url,
    signature: &[u8],
) -> anyhow::Result<timestamp::Token> {
    let mut nonce = [0; 8];
    openssl::rand::rand_bytes(&mut nonce)?;
    let nonce = u64::from_be_bytes(nonce);
    let request = timestamp::request(signature, nonce);
    let response = send(|| {
        http.post(url.clone())
            .header(header::CONTENT_TYPE, timestamp::REQUEST_TYPE)
            .body(request.clone())
    })
    .await
    .with_context(|| format!("the time-stamping service {url} did not answer"))?;
    timestamp::token(&response, signature, nonce, std::time::SystemTime::now())
        .with_context(|| format!("the time-stamping service {url} did not date the signature"))
}

/// Sends the request `make` makes until it succeeds, asking again a few
/// times after a failure to connect, a server error or a request to slow
/// down; returns the body.
async fn send(make: impl Fn() -> reqwest::RequestBuilder) -> anyhow::Result<Vec<u8>> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let retry = match make().send().await {
            Ok(response) if response.status().is_success() => {
                return read_limited(response).await;
            }
            Ok(response) => {
                let status = response.status();
                let retry_after = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(|seconds| Duration::from_secs(seconds.min(60)));
                let body = read_limited(response).await.unwrap_or_default();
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

async fn read_limited(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE_BYTES {
            bail!("the answer is larger than {MAX_RESPONSE_BYTES} bytes");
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
/// them with a timestamp its authority signed; returns a description of
/// both. With Trusted Signing this makes one signature.
pub async fn check(config: &WindowsSigningConfig) -> anyhow::Result<String> {
    let http = http_client()?;
    let key = Key::load(config, &http)?;
    let to_be_signed = ToBeSigned::new(&[0; 32], &Statement::default());
    let (signature, certificates) = key.sign(&to_be_signed).await?;
    to_be_signed
        .finish(&certificates, &signature, None)
        .context("the key's signature or certificates are not usable")?;
    let description = match &key {
        Key::File { certificates, .. } => {
            let signer = X509::from_der(&certificates[0])?;
            let expires = signer.not_after().to_string();
            if signer.not_after() < openssl::asn1::Asn1Time::days_from_now(0)?.as_ref() {
                bail!("the code signing certificate expired on {expires}");
            }
            format!(
                "certificate \"{}\" issued by \"{}\", which expires on {expires}",
                common_name(signer.subject_name()),
                common_name(signer.issuer_name()),
            )
        }
        Key::TrustedSigning(service) => {
            let signer = certificates
                .iter()
                .filter_map(|der| X509::from_der(der).ok())
                .find(|certificate| {
                    certificate.public_key().is_ok_and(|key| {
                        openssl::sign::Verifier::new(MessageDigest::sha256(), &key)
                            .and_then(|mut verifier| {
                                verifier.verify_oneshot(&signature, to_be_signed.message())
                            })
                            .unwrap_or(false)
                    })
                });
            format!(
                "Trusted Signing certificate profile {}/{}, now as \"{}\"",
                service.config.account,
                service.config.certificate_profile,
                signer.map_or_else(
                    || "an unnamed signer".to_owned(),
                    |signer| { common_name(signer.subject_name()) }
                )
            )
        }
    };
    let token = time_stamp(&http, &config.timestamp_url, &signature).await?;
    Ok(format!(
        "{description}, and dated by {} as \"{}\"",
        config.timestamp_url, token.authority
    ))
}

fn common_name(name: &X509NameRef) -> String {
    name.entries_by_nid(Nid::COMMONNAME)
        .chain(name.entries_by_nid(Nid::ORGANIZATIONNAME))
        .find_map(|entry| entry.data().to_string().ok())
        .unwrap_or_else(|| "an unnamed signer".to_owned())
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
            timestamp_url: Url::parse("http://timestamp.example.com").unwrap(),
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
        fs::write(&password, "wrong").unwrap();
        assert!(loaded("both.pem", None).is_err());
        assert!(loaded("aes.pfx", None).is_err());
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
