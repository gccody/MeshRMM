//! The server's configuration. It needs none to start: what the website's
//! Server page saved in the data directory ([`crate::server_settings`]) fills
//! in the defaults.
//!
//! A TOML file (by default `/etc/meshrmm/server.toml`) and `MESHRMM_*`
//! environment variables override it, the variables over the file. A variable
//! names a key path with `__` between levels, e.g. `MESHRMM_TLS__MODE=proxy`
//! or `MESHRMM_DATABASE__URL=postgres://...`. What they set, the website
//! shows but can't change.
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, bail};
use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use ipnet::IpNet;
use serde::Deserialize;
use url::{Host, Url};

use crate::{audit_export, db, server_settings};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/meshrmm/server.toml";
const DEFAULT_DATA_DIR: &str = "/var/lib/meshrmm";
const DEFAULT_DOWNLOADS_DIR: &str = "/usr/share/meshrmm/downloads";
const DEFAULT_RCODESIGN: &str = "/usr/libexec/meshrmm/rcodesign";
/// DigiCert's free RFC 3161 time-stamping service, which Windows trusts, and
/// which dates signatures made with a certificate file by default. It has no
/// HTTPS address: the server checks that DigiCert's root vouches for each
/// timestamp instead.
const DIGICERT_TIMESTAMP_URL: &str = "http://timestamp.digicert.com";
/// Microsoft's, which dates Azure Trusted Signing's signatures by default.
const MICROSOFT_TIMESTAMP_URL: &str = "https://timestamp.acs.microsoft.com";
/// The hosts of the time-stamping services whose roots the server trusts
/// without `timestamp_roots` (see `meshrmm_authenticode::timestamp`).
const BUNDLED_TIMESTAMP_HOSTS: &[&str] = &["timestamp.digicert.com", "timestamp.acs.microsoft.com"];
const DEFAULT_ENTRA_AUTHORITY: &str = "https://login.microsoftonline.com";
/// The server's address until someone sets one: true only on its own machine.
const UNSET_PUBLIC_URL: &str = "https://localhost";
/// Where the server listens by default, and instead of 443 while it is new
/// and can't have that port.
const HTTPS_PORT: u16 = 443;
pub const FALLBACK_PORTS: std::ops::RangeInclusive<u16> = 8443..=8452;
const LETS_ENCRYPT_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// The top-level keys environment variables may set. Anything else with the
/// `MESHRMM_` prefix (for example an Agent's `MESHRMM_SERVER` on a developer
/// machine) is ignored rather than rejected as an unknown key.
const TOP_LEVEL_KEYS: &[&str] = &[
    "public_url",
    "data_dir",
    "database",
    "tls",
    "http",
    "downloads",
    "toolbox",
    "remote",
    "turn",
    "backups",
    "log",
    "audit_export",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The URL users, Agents and viewers reach this server at.
    #[serde(default = "default_public_url")]
    pub public_url: Url,
    /// Whether someone set `public_url`. Until then no device can enroll.
    #[serde(skip)]
    pub public_url_set: bool,
    /// Where the server keeps its instance key, ACME account and certificates,
    /// uploaded files, and (by default) its SQLite database.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub tls: TlsConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub downloads: DownloadsConfig,
    #[serde(default)]
    pub toolbox: ToolboxConfig,
    #[serde(default)]
    pub remote: RemoteConfig,
    #[serde(default)]
    pub turn: TurnConfig,
    /// Where the server backs itself up to. Without it, it makes no backups.
    pub backups: Option<BackupsConfig>,
    #[serde(default)]
    pub log: LogConfig,
    /// Where audit events go besides the database, by names of the operator's
    /// choosing, which each output's progress is saved under.
    #[serde(default)]
    pub audit_export: BTreeMap<String, AuditExportConfig>,
    /// What this was read from.
    #[serde(skip)]
    pub sources: Sources,
}

/// Where a [`Config`]'s settings come from.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// The configuration file and the environment.
    overrides: Figment,
    /// They, and what the website saved.
    merged: Figment,
}

impl Sources {
    /// The configuration file, which must exist if `required`, and the
    /// environment.
    pub fn read(path: &Path, required: bool) -> anyhow::Result<Self> {
        if required && !path.exists() {
            bail!("configuration file {} does not exist", path.display());
        }
        let environment = Env::prefixed("MESHRMM_").split("__").filter(|key| {
            let top = key.as_str().split('.').next().unwrap_or_default();
            TOP_LEVEL_KEYS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(top))
        });
        let overrides = Figment::new().merge(Toml::file(path)).merge(environment);
        Ok(Self {
            merged: overrides.clone(),
            overrides,
        })
    }

    /// The data directory, which only they can set, as it holds the rest.
    pub fn data_dir(&self) -> anyhow::Result<PathBuf> {
        if self.overrides.contains("data_dir") {
            Ok(self.overrides.extract_inner("data_dir")?)
        } else {
            Ok(default_data_dir())
        }
    }

    /// What sets the setting at `path` outside the website, if anything, in
    /// words.
    pub fn overridden(&self, path: &str) -> Option<String> {
        if !self.overrides.contains(path) {
            return None;
        }
        let metadata = self.overrides.find_metadata(path);
        let file = metadata
            .and_then(|metadata| metadata.source.as_ref())
            .and_then(figment::Source::file_path);
        Some(match file {
            Some(file) => file.display().to_string(),
            None if metadata.is_some_and(|metadata| metadata.name.contains("environment")) => {
                format!("the environment variable {}", variable(path))
            }
            None => "the configuration file".to_owned(),
        })
    }

    /// The setting at `path`, wherever it comes from; `None` if it has its
    /// default.
    pub fn value(&self, path: &str) -> Option<serde_json::Value> {
        self.merged
            .contains(path)
            .then(|| self.merged.extract_inner(path).ok())
            .flatten()
    }

    /// The configuration with `saved`, settings by their paths, for whatever
    /// the file and the environment leave open.
    pub fn with(&self, saved: Vec<(String, toml::Value)>) -> anyhow::Result<Config> {
        let mut merged = self.overrides.clone();
        for (path, value) in saved {
            if !self.overrides.contains(&path) {
                merged = merged.join(Serialized::default(&path, value));
            }
        }
        let mut config: Config = merged.extract()?;
        config.public_url_set = merged.contains("public_url");
        config.sources = Self {
            overrides: self.overrides.clone(),
            merged,
        };
        config.validate()?;
        Ok(config)
    }
}

/// The environment variable that sets the setting at `path`, or something in
/// it.
fn variable(path: &str) -> String {
    let name = format!("MESHRMM_{}", path.to_ascii_uppercase().replace('.', "__"));
    let inside = format!("{name}__");
    std::env::vars_os()
        .filter_map(|(variable, _)| variable.into_string().ok())
        .filter(|variable| {
            let variable = variable.to_ascii_uppercase();
            variable == name || variable.starts_with(&inside)
        })
        .min()
        .unwrap_or(name)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// `sqlite://<path>` or `postgres://...`. Defaults to `meshrmm.db` in the
    /// data directory.
    pub url: Option<String>,
    /// SQLite's read-only connections, besides its one writer, or all of
    /// PostgreSQL's. Defaults to [`db::default_connections`].
    pub max_connections: Option<u32>,
    /// How long a read, or any query on PostgreSQL, waits for a connection
    /// before the request is answered busy.
    #[serde(default = "default_acquire_timeout_seconds")]
    pub acquire_timeout_seconds: u64,
    /// How long a write waits its turn for SQLite's one writer.
    #[serde(default = "default_write_timeout_seconds")]
    pub write_timeout_seconds: u64,
    /// Where PostgreSQL's `pg_dump`, `pg_restore` and `psql`, which backups
    /// need, are, if not on `PATH`. They must be at least as new as the
    /// PostgreSQL server. The server runs them, so the website can't set it.
    pub postgres_bin_dir: Option<PathBuf>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: None,
            max_connections: None,
            acquire_timeout_seconds: default_acquire_timeout_seconds(),
            write_timeout_seconds: default_write_timeout_seconds(),
            postgres_bin_dir: None,
        }
    }
}

/// How the server gets the certificate it serves HTTPS with.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TlsConfig {
    /// Serve a certificate the server made itself, which browsers warn about
    /// and Agents and viewers refuse: only for setting the server up. Plain
    /// HTTP is served to a reverse proxy, so it can be set up through one.
    #[default]
    SelfSigned,
    /// Obtain and renew a certificate from an ACME CA (Let's Encrypt by
    /// default) using the TLS-ALPN-01 challenge on the HTTPS port.
    Acme {
        /// Defaults to the host of `public_url`.
        #[serde(default)]
        domains: Vec<String>,
        contact_email: Option<String>,
        #[serde(default = "default_acme_directory")]
        directory_url: Url,
    },
    /// Serve a certificate and key from PEM files, reloaded when they change.
    Files {
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    /// Serve plain HTTP behind a reverse proxy that terminates TLS.
    Proxy {
        /// Peers whose `X-Forwarded-For` header is believed.
        #[serde(default = "default_trusted_proxies")]
        trusted_proxies: Vec<IpNet>,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    /// Defaults to `0.0.0.0:443`, or `127.0.0.1:8080` in proxy mode. The
    /// Server page writes down the address in use when it saves, so changing
    /// the mode there doesn't move the server.
    pub listen: Option<SocketAddr>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadsConfig {
    /// The Agent and viewer builds shipped with this server release, and the
    /// `artifacts.json` that lists them.
    #[serde(default = "default_downloads_dir")]
    pub dir: PathBuf,
    /// The rcodesign executable that signs and notarizes the macOS builds.
    /// The server runs it, so the website can't set it.
    #[serde(default = "default_rcodesign")]
    pub rcodesign: PathBuf,
    /// Signs the macOS Agent and viewer with the company's own Developer ID.
    /// Releases ship them signed only ad hoc.
    pub macos_signing: Option<MacosSigningConfig>,
    /// Signs the Windows Agent and viewer with the company's own code
    /// signing certificate. Releases ship them unsigned.
    pub windows_signing: Option<WindowsSigningConfig>,
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self {
            dir: default_downloads_dir(),
            rcodesign: default_rcodesign(),
            macos_signing: None,
            windows_signing: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacosSigningConfig {
    /// A PKCS #12 file whose first certificate is a Developer ID Application
    /// certificate, with its private key.
    pub certificate: PathBuf,
    /// A file holding only the certificate file's password.
    pub certificate_password_file: PathBuf,
    /// An App Store Connect API key, as `rcodesign
    /// encode-app-store-connect-api-key` writes it, to notarize the builds.
    pub notary_api_key: Option<PathBuf>,
    /// `downloads.rcodesign`.
    #[serde(skip)]
    pub rcodesign: PathBuf,
}

/// Where the Windows builds' signing key is: in a certificate file, or in
/// Azure Trusted Signing. Exactly one of `certificate` and `trusted_signing`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsSigningConfig {
    /// The code signing certificate with its private key: a PKCS #12 file,
    /// or a PEM file of the certificate, the intermediate certificates after
    /// it, and the private key unless `private_key` names it.
    pub certificate: Option<PathBuf>,
    /// A file holding only the password of the PKCS #12 file, or of the
    /// encrypted PEM private key.
    pub certificate_password_file: Option<PathBuf>,
    /// The PEM private key, when the PEM `certificate` doesn't hold it.
    pub private_key: Option<PathBuf>,
    /// Signs with a certificate profile of Azure Trusted Signing instead.
    pub trusted_signing: Option<TrustedSigningConfig>,
    /// The RFC 3161 time-stamping service that dates each signature, so it
    /// stays valid after its certificate expires: by default DigiCert's for a
    /// certificate file, and Microsoft's for Trusted Signing. See
    /// [`WindowsSigningConfig::timestamp_url`].
    pub timestamp_url: Option<Url>,
    /// A PEM file of the root certificates that may vouch for the
    /// time-stamping service's certificate, besides DigiCert's and
    /// Microsoft's, which the server trusts already. Required with a
    /// `timestamp_url` of another service.
    pub timestamp_roots: Option<PathBuf>,
}

/// An Azure Trusted Signing certificate profile, and the Microsoft Entra
/// application the server signs as, which needs the profile's "Trusted
/// Signing Certificate Profile Signer" role.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedSigningConfig {
    /// The account's regional endpoint, such as
    /// `https://eus.codesigning.azure.net`.
    pub endpoint: Url,
    /// The Trusted Signing account's name.
    pub account: String,
    /// The certificate profile's name.
    pub certificate_profile: String,
    /// The application's directory (tenant) ID.
    pub tenant_id: String,
    /// The application's (client) ID.
    pub client_id: String,
    /// A file holding only one of the application's client secrets.
    pub client_secret_file: PathBuf,
    /// Microsoft Entra's sign-in service; another cloud's, such as
    /// `https://login.microsoftonline.us`, if the account is there.
    #[serde(default = "default_entra_authority")]
    pub authority: Url,
}

impl WindowsSigningConfig {
    fn validate(&self) -> anyhow::Result<()> {
        match (&self.certificate, &self.trusted_signing) {
            (Some(_), None) => {}
            (None, Some(trusted_signing)) => {
                if self.certificate_password_file.is_some() || self.private_key.is_some() {
                    bail!(
                        "downloads.windows_signing.certificate_password_file and private_key go with certificate, not trusted_signing"
                    );
                }
                trusted_signing.validate()?;
            }
            _ => bail!(
                "downloads.windows_signing needs either certificate or trusted_signing, not both"
            ),
        }
        let url = self.timestamp_url();
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            bail!("downloads.windows_signing.timestamp_url must be an http:// or https:// URL");
        }
        if self.timestamp_roots.is_none()
            && !url
                .host_str()
                .is_some_and(|host| BUNDLED_TIMESTAMP_HOSTS.contains(&host))
        {
            bail!(
                "downloads.windows_signing.timestamp_roots must name a PEM file of the root certificates that vouch for {url}'s time-stamping certificates: the server trusts only DigiCert's and Microsoft's without it"
            );
        }
        Ok(())
    }

    /// The time-stamping service: `timestamp_url`, or by default DigiCert's
    /// for a certificate file and Microsoft's, over HTTPS, for Trusted
    /// Signing.
    pub fn timestamp_url(&self) -> Url {
        self.timestamp_url.clone().unwrap_or_else(|| {
            let default = if self.trusted_signing.is_some() {
                MICROSOFT_TIMESTAMP_URL
            } else {
                DIGICERT_TIMESTAMP_URL
            };
            Url::parse(default).expect("the default timestamp URLs are valid")
        })
    }
}

impl TrustedSigningConfig {
    fn validate(&self) -> anyhow::Result<()> {
        // The client secret and access token go to these.
        for (name, url) in [("endpoint", &self.endpoint), ("authority", &self.authority)] {
            if !is_https_or_loopback(url) {
                bail!("downloads.windows_signing.trusted_signing.{name} must be an https:// URL");
            }
        }
        // These go into URL paths.
        for (name, value) in [
            ("account", &self.account),
            ("certificate_profile", &self.certificate_profile),
            ("tenant_id", &self.tenant_id),
            ("client_id", &self.client_id),
        ] {
            if value.is_empty()
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
            {
                bail!(
                    "downloads.windows_signing.trusted_signing.{name} must be a name or ID of letters, digits, '-', '.' and '_'"
                );
            }
        }
        Ok(())
    }
}

/// An `https` URL, or an `http` one on this computer.
fn is_https_or_loopback(url: &Url) -> bool {
    match (url.scheme(), url.host()) {
        ("https", Some(_)) => true,
        ("http", Some(Host::Domain("localhost"))) => true,
        ("http", Some(Host::Ipv4(address))) => address.is_loopback(),
        ("http", Some(Host::Ipv6(address))) => address.is_loopback(),
        _ => false,
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolboxConfig {
    /// The largest library file a user may upload, in bytes. A reverse proxy
    /// in front of the server may cap request bodies lower; Cloudflare's
    /// proxy refuses bodies over 100 MB on its free plan.
    #[serde(default = "default_max_toolbox_file_bytes")]
    pub max_file_bytes: u64,
}

impl Default for ToolboxConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: default_max_toolbox_file_bytes(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteConfig {
    /// How long a remote session lasts after its viewer was last heard from.
    #[serde(default = "default_remote_idle_timeout_seconds")]
    pub idle_timeout_seconds: u64,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            idle_timeout_seconds: default_remote_idle_timeout_seconds(),
        }
    }
}

/// The built-in STUN/TURN server remote sessions use to get through NAT.
///
/// Agents and viewers reach it over UDP and IPv4 only, so `host` must have an
/// A record and must not go through an HTTP proxy.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnConfig {
    /// Without it, peers that can't reach each other directly can't connect.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// The host name or IPv4 address in the STUN and TURN URLs given to
    /// peers. Defaults to the host of `public_url`.
    pub host: Option<String>,
    /// The address relayed traffic appears to come from. Defaults to the
    /// IPv4 address `host` resolves to at startup.
    pub public_ip: Option<Ipv4Addr>,
    /// The UDP address STUN and TURN requests arrive at.
    #[serde(default = "default_turn_listen")]
    pub listen: SocketAddr,
    /// The UDP ports relays are opened on. Each peer of a remote session
    /// opens a relay while it gathers ICE candidates, whether or not the
    /// session ends up relayed, and keeps it until it closes, so each live
    /// session holds two.
    #[serde(default = "default_relay_port_min")]
    pub relay_port_min: u16,
    #[serde(default = "default_relay_port_max")]
    pub relay_port_max: u16,
    /// Addresses relays never send to or accept from, in addition to
    /// loopback, link-local, multicast and broadcast addresses and `listen`'s
    /// port on any address.
    #[serde(default)]
    pub blocked_peers: Vec<IpNet>,
}

impl TurnConfig {
    /// How many relay ports there are.
    pub fn relay_ports(&self) -> u32 {
        u32::from(self.relay_port_max.saturating_sub(self.relay_port_min)) + 1
    }

    /// How many remote sessions the relay ports serve at once: each of a
    /// session's two peers holds one.
    pub fn relay_sessions(&self) -> u32 {
        self.relay_ports() / 2
    }
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            host: None,
            public_ip: None,
            listen: default_turn_listen(),
            relay_port_min: default_relay_port_min(),
            relay_port_max: default_relay_port_max(),
            blocked_peers: Vec::new(),
        }
    }
}

/// Where backups go and the passphrase that encrypts them, which the website
/// takes but never shows. When they run is in the database.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupsConfig {
    /// A file holding only the passphrase that encrypts and restores
    /// backups. A backup can't be read without it.
    pub passphrase_file: PathBuf,
    /// A directory to keep backups in.
    pub directory: Option<PathBuf>,
    /// An S3-compatible bucket to keep backups in, besides or instead of
    /// `directory`.
    pub s3: Option<S3Config>,
}

/// A bucket in Amazon S3, or in another service that speaks its API.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3Config {
    pub bucket: String,
    /// The bucket's region; services other than Amazon mostly ignore it.
    #[serde(default = "default_s3_region")]
    pub region: String,
    /// The service's address, such as `https://s3.example.com`, without the
    /// bucket. Defaults to Amazon S3 in `region`.
    pub endpoint: Option<Url>,
    /// A folder in the bucket to keep backups in.
    #[serde(default)]
    pub prefix: String,
    pub access_key_id: String,
    /// A file holding only the access key's secret.
    pub secret_access_key_file: PathBuf,
}

impl BackupsConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if self.directory.is_none() && self.s3.is_none() {
            bail!("backups needs a directory, an s3 bucket, or both");
        }
        for (name, path) in [
            ("passphrase_file", Some(&self.passphrase_file)),
            ("directory", self.directory.as_ref()),
            (
                "s3.secret_access_key_file",
                self.s3.as_ref().map(|s3| &s3.secret_access_key_file),
            ),
        ] {
            if path.is_some_and(|path| !path.is_absolute()) {
                bail!("backups.{name} must be an absolute path");
            }
        }
        if let Some(s3) = &self.s3 {
            if s3.bucket.is_empty() || s3.bucket.contains('/') {
                bail!("backups.s3.bucket must be a bucket's name");
            }
            if let Some(endpoint) = &s3.endpoint
                && (!matches!(endpoint.scheme(), "http" | "https")
                    || !endpoint.has_host()
                    || endpoint.path() != "/"
                    || endpoint.query().is_some())
            {
                bail!(
                    "backups.s3.endpoint must be the service's http:// or https:// address, without the bucket"
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    /// A `tracing` filter such as `info` or `meshrmm_server=debug,info`.
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub format: LogFormat,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: LogFormat::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

/// An output of the audit log: exactly one of `file` and `syslog`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditExportConfig {
    /// A file that gets a line of JSON for each event.
    pub file: Option<PathBuf>,
    /// A syslog collector, as `udp://host:514`, `tcp://host:514`,
    /// `tls://host:6514`, or `unix:///dev/log` for the local one.
    pub syslog: Option<Url>,
    /// How messages are told apart over TCP and TLS.
    pub framing: Option<SyslogFraming>,
    /// A PEM file of the certificates that may vouch for a TLS collector's,
    /// instead of the operating system's trusted roots.
    pub ca_file: Option<PathBuf>,
    /// The PEM client certificate and key a TLS collector asks for.
    pub certificate: Option<PathBuf>,
    pub private_key: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyslogFraming {
    /// Each message after its length (RFC 5425, and RFC 6587's first way).
    #[default]
    OctetCounting,
    /// Each message ends in a newline (RFC 6587's second way).
    Newline,
}

fn default_public_url() -> Url {
    Url::parse(UNSET_PUBLIC_URL).expect("the default public URL is valid")
}

fn default_data_dir() -> PathBuf {
    PathBuf::from(DEFAULT_DATA_DIR)
}

fn default_downloads_dir() -> PathBuf {
    PathBuf::from(DEFAULT_DOWNLOADS_DIR)
}

fn default_rcodesign() -> PathBuf {
    PathBuf::from(DEFAULT_RCODESIGN)
}

fn default_entra_authority() -> Url {
    Url::parse(DEFAULT_ENTRA_AUTHORITY).expect("the default Entra authority is valid")
}

fn default_acquire_timeout_seconds() -> u64 {
    db::ACQUIRE_TIMEOUT.as_secs()
}

fn default_write_timeout_seconds() -> u64 {
    db::WRITE_TIMEOUT.as_secs()
}

fn default_max_toolbox_file_bytes() -> u64 {
    95 * 1024 * 1024
}

fn default_remote_idle_timeout_seconds() -> u64 {
    15 * 60
}

fn default_enabled() -> bool {
    true
}

fn default_turn_listen() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::UNSPECIFIED, 3478))
}

// 1,024 ports, enough for 512 sessions at once. They sit below Linux's
// ephemeral ports (32768-60999) and the IANA dynamic range (49152-65535),
// which outgoing sockets take their ports from, and below Kubernetes'
// NodePort range (30000-32767).
fn default_relay_port_min() -> u16 {
    23000
}

fn default_relay_port_max() -> u16 {
    24023
}

fn default_s3_region() -> String {
    "us-east-1".to_owned()
}

fn default_log_level() -> String {
    "info".to_owned()
}

fn default_acme_directory() -> Url {
    Url::parse(LETS_ENCRYPT_DIRECTORY).expect("the Let's Encrypt directory URL is valid")
}

fn default_trusted_proxies() -> Vec<IpNet> {
    vec![
        IpNet::from(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        IpNet::from(IpAddr::V6(Ipv6Addr::LOCALHOST)),
    ]
}

impl Config {
    /// Loads the configuration from `path` (if it exists), the environment
    /// and what the website saved in the data directory, then validates it. A
    /// missing file is an error only when `required`.
    pub fn load(path: &Path, required: bool) -> anyhow::Result<Self> {
        Self::from_sources(&Sources::read(path, required)?)
            .with_context(|| format!("invalid configuration (file {})", path.display()))
    }

    /// [`Config::load`], with the file and the environment read already.
    pub fn from_sources(sources: &Sources) -> anyhow::Result<Self> {
        sources.with(server_settings::Store::new(&sources.data_dir()?).settings()?)
    }

    /// Parses and validates a configuration given as TOML text, as if it were
    /// the configuration file, without what the website saved.
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        Sources {
            overrides: Figment::new().merge(Toml::string(text)),
            merged: Figment::new(),
        }
        .with(Vec::new())
    }

    /// This configuration with what the website has saved since.
    pub fn reloaded(&self) -> anyhow::Result<Self> {
        self.sources
            .with(server_settings::Store::new(&self.data_dir).settings()?)
    }

    fn validate(&mut self) -> anyhow::Result<()> {
        validate_public_url(&self.public_url)?;
        if let TlsConfig::Acme { domains, .. } = &mut self.tls
            && domains.is_empty()
        {
            match self.public_url.host() {
                Some(Host::Domain(domain)) => domains.push(domain.to_owned()),
                _ => bail!(
                    "tls.mode = \"acme\" needs public_url to name a DNS host, not an IP address"
                ),
            }
        }
        if let TlsConfig::Proxy { trusted_proxies } = &self.tls
            && trusted_proxies.is_empty()
        {
            bail!("tls.trusted_proxies must list at least one address");
        }
        if self.database.max_connections == Some(0) {
            bail!("database.max_connections must be at least 1");
        }
        if !(1..=300).contains(&self.database.acquire_timeout_seconds) {
            bail!("database.acquire_timeout_seconds must be between 1 and 300");
        }
        if !(1..=300).contains(&self.database.write_timeout_seconds) {
            bail!("database.write_timeout_seconds must be between 1 and 300");
        }
        if self.toolbox.max_file_bytes == 0 {
            bail!("toolbox.max_file_bytes must be at least 1");
        }
        if !(60..=3600).contains(&self.remote.idle_timeout_seconds) {
            bail!("remote.idle_timeout_seconds must be between 60 and 3600");
        }
        if !self.data_dir.is_absolute() {
            bail!("data_dir must be an absolute path");
        }
        if self
            .database
            .postgres_bin_dir
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            bail!("database.postgres_bin_dir must be an absolute path");
        }
        if let Some(signing) = &self.downloads.windows_signing {
            signing.validate()?;
        }
        if let Some(signing) = &mut self.downloads.macos_signing {
            signing.rcodesign.clone_from(&self.downloads.rcodesign);
        }
        tracing_subscriber::EnvFilter::try_new(&self.log.level)
            .with_context(|| format!("log.level {:?} isn't a filter", self.log.level))?;
        self.validate_audit_export()?;
        if let Some(backups) = &self.backups {
            backups.validate()?;
        }
        self.validate_turn()
    }

    fn validate_audit_export(&self) -> anyhow::Result<()> {
        let mut destinations = Vec::new();
        for (name, output) in &self.audit_export {
            if name.is_empty()
                || name.len() > 64
                || !name.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'-' | b'_')
                })
            {
                bail!(
                    "audit_export.{name}: an output's name is up to 64 lowercase letters, digits, '-' and '_'"
                );
            }
            let destination = audit_export::Destination::new(output)
                .with_context(|| format!("audit_export.{name}"))?
                .to_string();
            if destinations.contains(&destination) {
                bail!("audit_export.{name}: another output goes to {destination} already");
            }
            destinations.push(destination);
        }
        Ok(())
    }

    fn validate_turn(&self) -> anyhow::Result<()> {
        let turn = &self.turn;
        if !turn.listen.is_ipv4() {
            bail!("turn.listen must be an IPv4 address; Agents and viewers use TURN over IPv4");
        }
        if turn.relay_port_min == 0 || turn.relay_port_min > turn.relay_port_max {
            bail!("turn.relay_port_min must be at least 1 and no more than turn.relay_port_max");
        }
        let relays = turn.relay_port_min..=turn.relay_port_max;
        if turn.listen.port() != 0 && relays.contains(&turn.listen.port()) {
            bail!("turn.listen's port must be outside the relay ports");
        }
        match &turn.host {
            Some(host) => match Host::parse(host) {
                Ok(Host::Domain(_) | Host::Ipv4(_)) if !host.contains([':', '/']) => {}
                _ => bail!("turn.host must be a host name or an IPv4 address, with no port"),
            },
            None if turn.enabled && matches!(self.public_url.host(), Some(Host::Ipv6(_))) => {
                bail!(
                    "public_url's host is an IPv6 address; set turn.host to a name or IPv4 address"
                )
            }
            None => {}
        }
        Ok(())
    }

    /// `https://host[:port]` with no trailing slash.
    pub fn public_origin(&self) -> String {
        self.public_url.origin().ascii_serialization()
    }

    /// [`Config::public_origin`] for a link someone opens, with a gap to fill
    /// in while nobody has set it.
    pub fn link_origin(&self) -> String {
        if self.public_url_set {
            self.public_origin()
        } else {
            "https://<this server's address>".to_owned()
        }
    }

    pub fn database_url(&self) -> String {
        match &self.database.url {
            Some(url) => url.clone(),
            None => format!("sqlite://{}", self.data_dir.join("meshrmm.db").display()),
        }
    }

    /// `database.max_connections`, or the default for the database's backend.
    pub fn database_limits(&self) -> db::Limits {
        db::Limits {
            connections: self
                .database
                .max_connections
                .unwrap_or_else(|| db::default_connections(&self.database_url())),
            acquire_timeout: Duration::from_secs(self.database.acquire_timeout_seconds),
            write_timeout: Duration::from_secs(self.database.write_timeout_seconds),
        }
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.http.listen.unwrap_or(match self.tls {
            TlsConfig::Proxy { .. } => SocketAddr::from((Ipv4Addr::LOCALHOST, 8080)),
            _ => SocketAddr::from((Ipv4Addr::UNSPECIFIED, HTTPS_PORT)),
        })
    }

    /// The host in the STUN and TURN URLs.
    pub fn turn_host(&self) -> String {
        match &self.turn.host {
            Some(host) => host.clone(),
            None => self.public_url.host_str().unwrap_or_default().to_owned(),
        }
    }

    /// The proxies whose forwarding headers are trusted. Empty unless the
    /// server runs behind a reverse proxy.
    pub fn trusted_proxies(&self) -> &[IpNet] {
        match &self.tls {
            TlsConfig::Proxy { trusted_proxies } => trusted_proxies,
            _ => &[],
        }
    }
}

/// Agents and viewers only speak HTTPS, so the public URL must be HTTPS. Plain
/// HTTP is allowed for a loopback host, for development.
fn validate_public_url(url: &Url) -> anyhow::Result<()> {
    let loopback = match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => bail!("public_url must include a host"),
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => bail!("public_url must be an https:// URL"),
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        bail!("public_url must be an origin, with no path, query or fragment");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("public_url must not contain credentials");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACME: &str = r#"
        public_url = "https://rmm.example.com"
        [tls]
        mode = "acme"
        contact_email = "ops@example.com"
    "#;

    #[test]
    fn acme_defaults_its_domain_to_the_public_host() {
        let config = Config::from_toml(ACME).unwrap();
        let TlsConfig::Acme {
            domains,
            directory_url,
            ..
        } = &config.tls
        else {
            panic!("expected ACME");
        };
        assert_eq!(domains, &["rmm.example.com"]);
        assert_eq!(directory_url.as_str(), LETS_ENCRYPT_DIRECTORY);
        assert_eq!(config.listen_addr(), "0.0.0.0:443".parse().unwrap());
        assert_eq!(config.public_origin(), "https://rmm.example.com");
        assert_eq!(
            config.database_url(),
            "sqlite:///var/lib/meshrmm/meshrmm.db"
        );
        assert!(config.trusted_proxies().is_empty());
    }

    #[test]
    fn a_server_starts_with_no_configuration() {
        let config = Config::from_toml("").unwrap();
        assert!(!config.public_url_set);
        assert!(matches!(config.tls, TlsConfig::SelfSigned));
        assert_eq!(config.listen_addr(), "0.0.0.0:443".parse().unwrap());
        assert!(Config::from_toml(ACME).unwrap().public_url_set);
    }

    #[test]
    fn saved_settings_fill_in_what_the_file_leaves_open() {
        let file = Config::from_toml(
            "public_url = \"https://rmm.example.com\"\nturn.host = \"turn.example.com\"\n[audit_export.siem]\nsyslog = \"udp://logs\"",
        )
        .unwrap();
        let saved =
            |text: &str| -> toml::Value { toml::from_str::<toml::Table>(text).unwrap().into() };
        let config = file
            .sources
            .with(vec![
                ("public_url".into(), "https://other.example.com".into()),
                ("tls".into(), saved("mode = \"proxy\"")),
                ("turn.host".into(), "elsewhere.example.com".into()),
                ("turn.relay_port_max".into(), 24999.into()),
                ("audit_export.siem".into(), saved("file = \"/audit\"")),
                ("audit_export.archive".into(), saved("file = \"/audit\"")),
            ])
            .unwrap();
        assert_eq!(config.public_origin(), "https://rmm.example.com");
        assert!(matches!(config.tls, TlsConfig::Proxy { .. }));
        assert_eq!(config.turn_host(), "turn.example.com");
        assert_eq!(config.turn.relay_port_max, 24999);
        assert!(config.audit_export["siem"].file.is_none());
        assert!(config.audit_export["archive"].file.is_some());
        assert!(config.sources.overridden("turn.host").is_some());
        assert!(config.sources.overridden("turn.relay_port_max").is_none());
        assert_eq!(
            config.sources.value("turn.relay_port_max"),
            Some(24999.into())
        );
        assert_eq!(config.sources.value("turn.listen"), None);
    }

    #[test]
    fn acme_rejects_an_ip_address_host() {
        let error = Config::from_toml(
            r#"
            public_url = "https://203.0.113.5"
            tls.mode = "acme"
        "#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("DNS host"), "{error}");
    }

    #[test]
    fn proxy_mode_listens_on_loopback_and_trusts_loopback_proxies() {
        let config = Config::from_toml(
            r#"
            public_url = "https://rmm.example.com"
            tls.mode = "proxy"
        "#,
        )
        .unwrap();
        assert_eq!(config.listen_addr(), "127.0.0.1:8080".parse().unwrap());
        assert_eq!(
            config.trusted_proxies(),
            &[
                "127.0.0.1/32".parse::<IpNet>().unwrap(),
                "::1/128".parse().unwrap()
            ]
        );
    }

    #[test]
    fn files_mode_needs_both_paths() {
        assert!(
            Config::from_toml(
                r#"
                public_url = "https://rmm.example.com"
                tls = { mode = "files", cert_path = "/etc/meshrmm/cert.pem" }
            "#
            )
            .is_err()
        );
        let config = Config::from_toml(
            r#"
            public_url = "https://rmm.example.com"
            data_dir = "/srv/meshrmm"
            database.url = "postgres://meshrmm@db/meshrmm"
            http.listen = "[::]:8443"
            tls = { mode = "files", cert_path = "/etc/meshrmm/cert.pem", key_path = "/etc/meshrmm/key.pem" }
        "#,
        )
        .unwrap();
        assert_eq!(config.database_url(), "postgres://meshrmm@db/meshrmm");
        assert_eq!(config.listen_addr(), "[::]:8443".parse().unwrap());
    }

    #[test]
    fn public_url_must_be_an_https_origin() {
        for url in [
            "http://rmm.example.com",
            "https://rmm.example.com/meshrmm",
            "https://rmm.example.com/?a=b",
            "https://user:pass@rmm.example.com",
            "ftp://rmm.example.com",
        ] {
            let text = format!("public_url = \"{url}\"\ntls.mode = \"proxy\"");
            assert!(Config::from_toml(&text).is_err(), "{url} was accepted");
        }
        for url in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "https://rmm.example.com/",
        ] {
            let text = format!("public_url = \"{url}\"\ntls.mode = \"proxy\"");
            Config::from_toml(&text).unwrap_or_else(|error| panic!("{url}: {error}"));
        }
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let error = Config::from_toml(
            r#"
            public_url = "https://rmm.example.com"
            tls.mode = "proxy"
            databse.url = "sqlite:///tmp/x.db"
        "#,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("databse"), "{error:#}");
    }

    #[test]
    #[allow(
        clippy::result_large_err,
        reason = "figment::Jail's closure returns figment::Error"
    )]
    fn environment_overrides_the_file_and_ignores_unrelated_variables() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("server.toml", ACME)?;
            jail.set_env("MESHRMM_TLS__MODE", "proxy");
            jail.set_env("MESHRMM_DATABASE__URL", "postgres://env@db/meshrmm");
            jail.set_env("MESHRMM_AUDIT_EXPORT__SIEM__SYSLOG", "tcp://logs:601");
            jail.set_env("MESHRMM_SERVER", "https://agent-setting.example.com");
            let config =
                Config::load(Path::new("server.toml"), true).map_err(|error| error.to_string())?;
            assert!(matches!(config.tls, TlsConfig::Proxy { .. }));
            assert_eq!(config.database_url(), "postgres://env@db/meshrmm");
            assert!(config.audit_export["siem"].syslog.is_some());
            assert_eq!(
                config.sources.overridden("tls").as_deref(),
                Some("the environment variable MESHRMM_TLS__MODE")
            );
            assert_eq!(
                config.sources.overridden("database.url").as_deref(),
                Some("the environment variable MESHRMM_DATABASE__URL")
            );
            let file = config.sources.overridden("public_url").unwrap();
            assert!(file.ends_with("server.toml"), "{file}");
            Ok(())
        });
    }

    #[test]
    fn the_example_configuration_sets_nothing_and_names_every_setting() {
        let example = include_str!("../server.example.toml");
        assert_eq!(example.parse::<toml::Table>().unwrap(), toml::Table::new());
        for path in crate::server_settings::SETTINGS_PATHS {
            let key = path.rsplit('.').next().unwrap();
            assert!(
                example.contains(&format!("# {key} = "))
                    || example.contains(&format!("# [{path}]")),
                "{path}"
            );
        }
    }

    #[test]
    fn windows_signing_takes_a_certificate_file_or_trusted_signing() {
        let config = |signing: &str| {
            Config::from_toml(&format!("{ACME}\n[downloads.windows_signing]\n{signing}"))
        };
        let signing = config("certificate = \"/etc/meshrmm/code-signing.pfx\"\ncertificate_password_file = \"/etc/meshrmm/code-signing.password\"\n")
            .unwrap()
            .downloads
            .windows_signing
            .unwrap();
        assert_eq!(
            signing.timestamp_url().as_str(),
            "http://timestamp.digicert.com/"
        );
        assert!(signing.trusted_signing.is_none());

        let trusted = "[downloads.windows_signing.trusted_signing]\nendpoint = \"https://eus.codesigning.azure.net\"\naccount = \"contoso\"\ncertificate_profile = \"contoso-public\"\ntenant_id = \"72f988bf-86f1-41af-91ab-2d7cd011db47\"\nclient_id = \"00000000-0000-0000-0000-000000000000\"\nclient_secret_file = \"/etc/meshrmm/signing.secret\"\n";
        let signing = config(trusted).unwrap().downloads.windows_signing.unwrap();
        let trusted_signing = signing.trusted_signing.clone().unwrap();
        assert_eq!(
            trusted_signing.authority.as_str(),
            "https://login.microsoftonline.com/"
        );
        assert_eq!(trusted_signing.account, "contoso");
        assert_eq!(
            signing.timestamp_url().as_str(),
            "https://timestamp.acs.microsoft.com/"
        );

        // Another time-stamping service needs the roots that vouch for it.
        let certificate = "certificate = \"/etc/meshrmm/code-signing.pfx\"\n";
        for url in [
            "http://timestamp.digicert.com/",
            "http://timestamp.acs.microsoft.com",
            "https://timestamp.acs.microsoft.com",
        ] {
            let signing = config(&format!("{certificate}timestamp_url = \"{url}\"\n"))
                .unwrap()
                .downloads
                .windows_signing
                .unwrap();
            assert_eq!(signing.timestamp_url, Some(Url::parse(url).unwrap()));
        }
        let other = format!("{certificate}timestamp_url = \"http://timestamp.sectigo.com\"\n");
        let error = config(&other).unwrap_err().to_string();
        assert!(error.contains("timestamp_roots"), "{error}");
        let signing = config(&format!(
            "{other}timestamp_roots = \"/etc/meshrmm/sectigo-roots.pem\"\n"
        ))
        .unwrap()
        .downloads
        .windows_signing
        .unwrap();
        assert_eq!(
            signing.timestamp_roots,
            Some(PathBuf::from("/etc/meshrmm/sectigo-roots.pem"))
        );

        for wrong in [
            String::new(),
            format!("certificate = \"/etc/meshrmm/code-signing.pfx\"\n{trusted}"),
            format!("private_key = \"/etc/meshrmm/key.pem\"\n{trusted}"),
            trusted.replace("https://eus", "http://eus"),
            trusted.replace("\"contoso\"", "\"contoso/../other\""),
            "certificate = \"/etc/meshrmm/code-signing.pfx\"\ntimestamp_url = \"ftp://timestamp.example.com\"\n".to_owned(),
        ] {
            assert!(config(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn macos_signing_needs_a_certificate_and_its_password() {
        let config = Config::from_toml(&format!(
            "{ACME}\n[downloads.macos_signing]\ncertificate = \"/etc/meshrmm/id.p12\"\ncertificate_password_file = \"/etc/meshrmm/id.password\"\n"
        ))
        .unwrap();
        let signing = config.downloads.macos_signing.unwrap();
        assert_eq!(signing.rcodesign, PathBuf::from(DEFAULT_RCODESIGN));
        assert_eq!(signing.notary_api_key, None);
        assert!(
            Config::from_toml(&format!(
                "{ACME}\n[downloads.macos_signing]\ncertificate = \"/etc/meshrmm/id.p12\"\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn database_limits_default_by_backend_unless_set() {
        let proxy = "public_url = \"https://rmm.example.com\"\ntls.mode = \"proxy\"";
        let config = Config::from_toml(proxy).unwrap();
        assert_eq!(
            config.database_limits(),
            db::Limits::new(db::default_connections("sqlite://meshrmm.db"))
        );
        let config = Config::from_toml(&format!(
            "{proxy}\ndatabase.url = \"postgres://db.internal/meshrmm\""
        ))
        .unwrap();
        assert_eq!(
            config.database_limits().connections,
            db::default_connections("postgres://db.internal/meshrmm")
        );
        let config = Config::from_toml(&format!(
            "{proxy}\n[database]\nmax_connections = 3\nacquire_timeout_seconds = 2\nwrite_timeout_seconds = 30"
        ))
        .unwrap();
        assert_eq!(
            config.database_limits(),
            db::Limits {
                connections: 3,
                acquire_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(30),
            }
        );
        for bad in [
            "max_connections = 0",
            "acquire_timeout_seconds = 0",
            "write_timeout_seconds = 301",
        ] {
            assert!(
                Config::from_toml(&format!("{proxy}\n[database]\n{bad}")).is_err(),
                "{bad} was accepted"
            );
        }
    }

    #[test]
    fn the_remote_idle_timeout_is_bounded() {
        for seconds in [0, 59, 3601] {
            let text = format!(
                "public_url = \"https://rmm.example.com\"\ntls.mode = \"proxy\"\nremote.idle_timeout_seconds = {seconds}"
            );
            assert!(Config::from_toml(&text).is_err(), "{seconds} was accepted");
        }
    }

    #[test]
    fn turn_defaults_to_the_public_host() {
        let config = Config::from_toml(ACME).unwrap();
        assert!(config.turn.enabled);
        assert_eq!(config.turn_host(), "rmm.example.com");
        assert_eq!(config.turn.listen, "0.0.0.0:3478".parse().unwrap());
        assert_eq!(
            (config.turn.relay_port_min, config.turn.relay_port_max),
            (23000, 24023)
        );
        assert_eq!(config.turn.relay_ports(), 1024);
        assert_eq!(config.turn.relay_sessions(), 512);
        let defaults = TurnConfig::default();
        assert_eq!(
            (defaults.relay_port_min, defaults.relay_port_max),
            (23000, 24023)
        );
        let config = Config::from_toml(
            r#"
            public_url = "https://rmm.example.com"
            tls.mode = "proxy"
            turn = { host = "turn.example.com", public_ip = "203.0.113.5", blocked_peers = ["10.0.0.0/8"] }
        "#,
        )
        .unwrap();
        assert_eq!(config.turn_host(), "turn.example.com");
        assert_eq!(config.turn.public_ip, Some("203.0.113.5".parse().unwrap()));
    }

    #[test]
    fn turn_settings_are_checked() {
        for turn in [
            "turn.listen = \"[::]:3478\"",
            "turn.relay_port_min = 0",
            "turn = { relay_port_min = 50000, relay_port_max = 49999 }",
            // The listener inside the default relay ports, at either end or between.
            "turn.listen = \"0.0.0.0:23000\"",
            "turn.listen = \"0.0.0.0:23517\"",
            "turn.listen = \"0.0.0.0:24023\"",
            "turn = { listen = \"0.0.0.0:49170\", relay_port_min = 49160, relay_port_max = 49200 }",
            "turn.host = \"turn.example.com:3478\"",
            "turn.host = \"[2001:db8::1]\"",
            "turn.host = \"2001:db8::1\"",
            "turn.public_ip = \"2001:db8::1\"",
        ] {
            let text =
                format!("public_url = \"https://rmm.example.com\"\ntls.mode = \"proxy\"\n{turn}");
            assert!(Config::from_toml(&text).is_err(), "{turn} was accepted");
        }
        let text = "public_url = \"https://rmm.example.com\"\ntls.mode = \"proxy\"\nturn.host = \"198.51.100.7\"";
        assert_eq!(Config::from_toml(text).unwrap().turn_host(), "198.51.100.7");
    }

    #[test]
    fn audit_exports_are_checked() {
        let config = |outputs: &str| Config::from_toml(&format!("{ACME}\n{outputs}"));
        let good = config(
            r#"
            [audit_export.archive]
            file = "/var/log/meshrmm/audit.jsonl"
            [audit_export.siem]
            syslog = "tls://logs.example.com"
            ca_file = "/etc/meshrmm/ca.pem"
            [audit_export.udp]
            syslog = "udp://[2001:db8::1]:5514"
            [audit_export.tcp]
            syslog = "tcp://192.0.2.1"
            framing = "newline"
            [audit_export.local]
            syslog = "unix:///dev/log"
        "#,
        )
        .unwrap();
        let shown: Vec<String> = good
            .audit_export
            .values()
            .map(|output| audit_export::Destination::new(output).unwrap().to_string())
            .collect();
        assert_eq!(
            shown,
            [
                "/var/log/meshrmm/audit.jsonl",
                "unix:///dev/log",
                "tls://logs.example.com:6514",
                "tcp://192.0.2.1:514",
                "udp://[2001:db8::1]:5514",
            ]
        );
        for bad in [
            "[audit_export.x]",
            "[audit_export.X]\nfile = \"/a\"",
            "[audit_export.x]\nfile = \"audit.jsonl\"",
            "[audit_export.x]\nfile = \"/a\"\nsyslog = \"udp://h\"",
            "[audit_export.x]\nfile = \"/a\"\nframing = \"newline\"",
            "[audit_export.x]\nfile = \"/a\"\n[audit_export.y]\nfile = \"/a\"",
            "[audit_export.x]\nsyslog = \"https://h\"",
            "[audit_export.x]\nsyslog = \"udp://\"",
            "[audit_export.x]\nsyslog = \"udp://user@h\"",
            "[audit_export.x]\nsyslog = \"tcp://h/path\"",
            "[audit_export.x]\nsyslog = \"unix://dev/log\"",
            "[audit_export.x]\nsyslog = \"udp://h\"\nframing = \"newline\"",
            "[audit_export.x]\nsyslog = \"tcp://h\"\nca_file = \"/ca.pem\"",
            "[audit_export.x]\nsyslog = \"tls://h\"\ncertificate = \"/c.pem\"",
        ] {
            assert!(config(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn a_required_file_must_exist() {
        let error = Config::load(Path::new("/nonexistent/meshrmm.toml"), true).unwrap_err();
        assert!(error.to_string().contains("does not exist"), "{error}");
    }
}
