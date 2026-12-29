//! What the website's Server page sets: the server's address, HTTPS, TURN,
//! where backups and the audit log go, how builds are signed, and limits.
//!
//! They are kept in the data directory rather than the database, since the
//! server needs them before it opens that, in the format of its
//! configuration file:
//!
//! - `settings/server.toml`: the settings, without what the configuration
//!   file or the environment sets, which come first (see [`crate::config`]);
//! - `settings/files/`: the certificates, keys and passwords uploaded for
//!   them, each named `files/<name>` where server.toml uses it;
//! - `database.toml`: the PostgreSQL database chosen at first-run setup. It
//!   is apart because backups hold `settings/`, and one restored elsewhere
//!   must not point the server back at the old database.
//!
//! The server restarts to use new settings, and does so on trial: until it
//! listens with them, `settings-trial.json` holds the ones before. If it
//! can't start, or is stopped before it has, those come back and
//! `settings-refused.json` says why, so a wrong setting can't take the
//! website away from whoever would correct it.
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::{
    config::Config,
    secrets::{self, hex, random_bytes},
    storage::create_private,
    time::now_ms,
};

/// The folder that holds the settings, which backups include.
pub const FOLDER: &str = "settings";
const SETTINGS: &str = "server.toml";
const FILES: &str = "files";
const DATABASE: &str = "database.toml";
const TRIAL: &str = "settings-trial.json";
const REFUSED: &str = "settings-refused.json";
/// The largest file worth uploading: a certificate chain, a key.
const MAX_FILE_BYTES: usize = 256 * 1024;

/// The settings the website changes, by their paths in the configuration
/// file. Each is overridden, set and reset as a whole. What isn't here is
/// only in the file and the environment: where data and downloads are, and
/// the programs the server runs.
pub const SETTINGS_PATHS: &[&str] = &[
    "public_url",
    "tls",
    "http.listen",
    "turn.enabled",
    "turn.host",
    "turn.public_ip",
    "turn.listen",
    "turn.relay_port_min",
    "turn.relay_port_max",
    "turn.blocked_peers",
    "remote.idle_timeout_seconds",
    "toolbox.max_file_bytes",
    "downloads.macos_signing",
    "downloads.windows_signing",
    "backups",
    "database.max_connections",
    "database.acquire_timeout_seconds",
    "database.write_timeout_seconds",
    "log.level",
    "log.format",
];
/// Each of the audit log's outputs is a setting of its own, so those in the
/// configuration file stay whatever the website adds.
const AUDIT_EXPORT: &str = "audit_export";

/// The fields of a setting that name a file, which can be uploaded instead.
fn file_fields(path: &str) -> &'static [&'static str] {
    match path {
        "tls" => &["cert_path", "key_path"],
        "downloads.macos_signing" => {
            &["certificate", "certificate_password_file", "notary_api_key"]
        }
        "downloads.windows_signing" => &[
            "certificate",
            "certificate_password_file",
            "private_key",
            "timestamp_roots",
            "trusted_signing.client_secret_file",
        ],
        "backups" => &["passphrase_file", "s3.secret_access_key_file"],
        _ if path.starts_with(AUDIT_EXPORT) => &["ca_file", "certificate", "private_key"],
        _ => &[],
    }
}

/// Whether the website sets the setting at `path`.
pub fn known(path: &str) -> bool {
    SETTINGS_PATHS.contains(&path)
        || path
            .strip_prefix(AUDIT_EXPORT)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|name| !name.is_empty() && !name.contains('.'))
}

/// The settings saved in one data directory.
#[derive(Debug, Clone)]
pub struct Store {
    data_dir: PathBuf,
}

/// The settings before the ones on trial, as they were in their files.
#[derive(Debug, Serialize, Deserialize)]
struct Trial {
    settings: Option<String>,
    database: Option<String>,
    /// The server began to start with the new ones.
    started: bool,
}

/// New settings the server couldn't start with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refused {
    pub at: i64,
    pub error: String,
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    fn folder(&self) -> PathBuf {
        self.data_dir.join(FOLDER)
    }

    fn settings_file(&self) -> PathBuf {
        self.folder().join(SETTINGS)
    }

    fn table(&self) -> anyhow::Result<toml::Table> {
        parse(&self.settings_file())
    }

    /// What names the settings as they are now, to notice a change by
    /// someone else.
    pub fn revision(&self) -> anyhow::Result<String> {
        let text = read(&self.settings_file())?.unwrap_or_default();
        Ok(hex(&Sha256::digest(text.as_bytes())[..8]))
    }

    /// The saved settings by their paths, with uploaded files where they are.
    pub fn settings(&self) -> anyhow::Result<Vec<(String, toml::Value)>> {
        let table = self.table()?;
        let mut settings = Vec::new();
        for path in paths(&table) {
            let Some(mut value) = get(&table, &path).cloned() else {
                continue;
            };
            for field in file_fields(&path) {
                if let Some(toml::Value::String(file)) = value_at_mut(&mut value, field)
                    && let Some(name) = uploaded(file)
                {
                    *file = self.path_of(name)?;
                }
            }
            settings.push((path, value));
        }
        if let Some(url) = parse(&self.data_dir.join(DATABASE))?.remove("url") {
            settings.push(("database.url".to_owned(), url));
        }
        Ok(settings)
    }

    fn path_of(&self, name: &str) -> anyhow::Result<String> {
        self.folder()
            .join(FILES)
            .join(name)
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("the data directory isn't UTF-8"))
    }

    /// The setting's value for the website: files uploaded for it say so
    /// instead of where they are.
    pub fn shown(&self, path: &str, mut value: Value) -> Value {
        let folder = self.folder().join(FILES);
        for field in file_fields(path) {
            if let Some(file) = json_at_mut(&mut value, field)
                && file
                    .as_str()
                    .is_some_and(|file| Path::new(file).starts_with(&folder))
            {
                *file = serde_json::json!({ "uploaded": true });
            }
        }
        value
    }

    /// `message` without the names the server gave uploaded files, which mean
    /// nothing to whoever uploaded them.
    pub fn worded(&self, message: &str) -> String {
        let folder = format!("{}/", self.folder().join(FILES).display());
        let mut parts = message.split(&folder);
        let mut worded = parts.next().unwrap_or_default().to_owned();
        for part in parts {
            worded.push_str("(uploaded)");
            worded.push_str(part.trim_start_matches(|digit: char| digit.is_ascii_hexdigit()));
        }
        worded
    }

    /// The saved settings with `changes` made: a value for each setting's
    /// path, or null for its default. Nothing is changed until
    /// [`Draft::save`].
    pub fn draft(&self, changes: &BTreeMap<String, Value>) -> Result<Draft, Invalid> {
        let mut table = self.table().map_err(Invalid::other)?;
        let mut files = Files {
            store: self.clone(),
            written: Vec::new(),
        };
        for (path, value) in changes {
            if !known(path) {
                return Err(Invalid(format!("{path} isn't a setting")));
            }
            let mut value = value.clone();
            strip_nulls(&mut value);
            if value.is_null() {
                remove(&mut table, path);
                continue;
            }
            for field in file_fields(path) {
                let Some(file) = json_at_mut(&mut value, field) else {
                    continue;
                };
                let kept = get(&table, path)
                    .and_then(|saved| value_at(saved, field))
                    .and_then(toml::Value::as_str)
                    .filter(|file| uploaded(file).is_some());
                *file = files.take(path, field, file, kept)?.into();
            }
            let value = toml::Value::try_from(&value)
                .map_err(|error| Invalid(format!("{path} can't be saved: {error}")))?;
            set(&mut table, path, value);
        }
        Ok(Draft { table, files })
    }

    /// Chooses the database, or with `None` the default one, before the
    /// server has any data of its own.
    pub fn choose_database(&self, url: Option<&str>) -> anyhow::Result<()> {
        self.begin_trial()?;
        let file = self.data_dir.join(DATABASE);
        match url {
            Some(url) => {
                let table = toml::Table::from_iter([("url".to_owned(), url.into())]);
                write(&file, &table.to_string())
            }
            None => remove_file(&file),
        }
    }

    /// Keeps the settings as they are now, whatever was on trial: a restore
    /// put them there.
    pub fn forget_trial(&self) -> anyhow::Result<()> {
        remove_file(&self.data_dir.join(TRIAL))
    }

    /// Notes the settings as they are, before new ones are saved.
    fn begin_trial(&self) -> anyhow::Result<()> {
        let trial = Trial {
            settings: read(&self.settings_file())?,
            database: read(&self.data_dir.join(DATABASE))?,
            started: false,
        };
        self.write_trial(&trial)
    }

    fn write_trial(&self, trial: &Trial) -> anyhow::Result<()> {
        write(&self.data_dir.join(TRIAL), &serde_json::to_string(trial)?)
    }

    fn trial(&self) -> anyhow::Result<Option<Trial>> {
        read(&self.data_dir.join(TRIAL))?
            .map(|text| {
                serde_json::from_str(&text)
                    .with_context(|| format!("{TRIAL} in the data directory can't be read"))
            })
            .transpose()
    }

    /// Before the server starts. Settings on trial that it began to start
    /// with once already, and never did, are taken back.
    pub fn start_trial(&self) -> anyhow::Result<()> {
        match self.trial()? {
            Some(trial) if trial.started => self
                .refuse("the server stopped before it had started with them")
                .map(|_| ()),
            Some(trial) => self.write_trial(&Trial {
                started: true,
                ..trial
            }),
            None => Ok(()),
        }
    }

    /// The server is up: whatever was on trial stays.
    pub fn accept(&self) -> anyhow::Result<()> {
        if self.trial()?.is_none() {
            return Ok(());
        }
        remove_file(&self.data_dir.join(REFUSED))?;
        remove_file(&self.data_dir.join(TRIAL))?;
        self.sweep()
    }

    /// The server couldn't start: takes back the settings on trial, if any
    /// are, and returns whether there were.
    pub fn refuse(&self, error: &str) -> anyhow::Result<bool> {
        let Some(trial) = self.trial()? else {
            return Ok(false);
        };
        let refused = Refused {
            at: now_ms(),
            error: error.to_owned(),
        };
        write(
            &self.data_dir.join(REFUSED),
            &serde_json::to_string(&refused)?,
        )?;
        for (path, previous) in [
            (self.settings_file(), trial.settings),
            (self.data_dir.join(DATABASE), trial.database),
        ] {
            match previous {
                Some(text) => write(&path, &text)?,
                None => remove_file(&path)?,
            }
        }
        remove_file(&self.data_dir.join(TRIAL))?;
        Ok(true)
    }

    /// The last new settings the server couldn't start with, if none were
    /// saved since.
    pub fn refused(&self) -> Option<Refused> {
        let text = read(&self.data_dir.join(REFUSED)).ok()??;
        serde_json::from_str(&text).ok()
    }

    /// Forgets everything saved, or only the settings at `paths`, for
    /// `meshrmm-server admin reset-settings`. Returns what it forgot.
    pub fn reset(&self, only: &[String]) -> anyhow::Result<Vec<String>> {
        let mut table = self.table().or_else(|error| {
            // Unreadable, it can still be forgotten as a whole.
            if only.is_empty() {
                Ok(toml::Table::new())
            } else {
                Err(error)
            }
        })?;
        let saved = paths(&table);
        for path in only {
            if !known(path) {
                bail!(
                    "{path} isn't a setting of the website's Server page; they are {}, and {AUDIT_EXPORT}.<name>",
                    SETTINGS_PATHS.join(", ")
                );
            }
        }
        let forgotten: Vec<String> = saved
            .into_iter()
            .filter(|path| only.is_empty() || only.contains(path))
            .collect();
        for path in &forgotten {
            remove(&mut table, path);
        }
        if only.is_empty() {
            remove_file(&self.settings_file())?;
        } else {
            write(&self.settings_file(), &table.to_string())?;
        }
        remove_file(&self.data_dir.join(TRIAL))?;
        Ok(forgotten)
    }

    /// Deletes uploaded files no setting uses any more.
    fn sweep(&self) -> anyhow::Result<()> {
        let table = self.table()?;
        let used: Vec<String> = paths(&table)
            .iter()
            .flat_map(|path| {
                let value = get(&table, path);
                file_fields(path).iter().filter_map(move |field| {
                    uploaded(value_at(value?, field)?.as_str()?).map(str::to_owned)
                })
            })
            .collect();
        let entries = match fs::read_dir(self.folder().join(FILES)) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            entries => entries.context("could not read the uploaded files")?,
        };
        for entry in entries {
            let entry = entry?;
            if !used.iter().any(|name| entry.file_name() == name.as_str()) {
                remove_file(&entry.path())?;
            }
        }
        Ok(())
    }
}

/// Why changes can't be saved, for whoever made them.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub String);

impl Invalid {
    fn other(error: anyhow::Error) -> Self {
        Self(format!("{error:#}"))
    }
}

/// Changed settings, not saved yet. Dropped, it deletes the files it wrote.
#[derive(Debug)]
pub struct Draft {
    table: toml::Table,
    files: Files,
}

impl Draft {
    pub fn has(&self, path: &str) -> bool {
        get(&self.table, path).is_some()
    }

    pub fn set(&mut self, path: &str, value: impl Into<toml::Value>) {
        set(&mut self.table, path, value.into());
    }

    /// The configuration the server would start with.
    pub fn config(&self, current: &Config) -> anyhow::Result<Config> {
        let folder = self.files.store.folder();
        // Read as the saved ones will be, from a table that isn't saved yet.
        let mut settings = Vec::new();
        for path in paths(&self.table) {
            let Some(mut value) = get(&self.table, &path).cloned() else {
                continue;
            };
            for field in file_fields(&path) {
                if let Some(toml::Value::String(file)) = value_at_mut(&mut value, field)
                    && uploaded(file).is_some()
                {
                    *file = folder.join(&*file).display().to_string();
                }
            }
            settings.push((path, value));
        }
        if let Some(url) = parse(&self.files.store.data_dir.join(DATABASE))?.remove("url") {
            settings.push(("database.url".to_owned(), url));
        }
        current.sources.with(settings)
    }

    /// Saves the settings, on trial until the server has started with them.
    pub fn save(mut self) -> anyhow::Result<()> {
        let store = &self.files.store;
        store.begin_trial()?;
        write(&store.settings_file(), &self.table.to_string())?;
        self.files.written.clear();
        Ok(())
    }
}

/// Files uploaded for a draft.
#[derive(Debug)]
struct Files {
    store: Store,
    written: Vec<PathBuf>,
}

impl Files {
    /// What to save for a file the website sent: the absolute path of one on
    /// the server, or `files/<name>` for one uploaded now or, with
    /// `{"uploaded": true}`, before, which `kept` names.
    fn take(
        &mut self,
        path: &str,
        field: &str,
        file: &Value,
        kept: Option<&str>,
    ) -> Result<String, Invalid> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "snake_case")]
        enum Sent {
            /// As it is, for a password or a PEM file.
            Text(String),
            Base64(String),
            Uploaded(bool),
        }
        let invalid = |reason: &str| Invalid(format!("{path}.{field} {reason}"));
        if let Some(file) = file.as_str() {
            return if Path::new(file).is_absolute() {
                Ok(file.to_owned())
            } else {
                Err(invalid("must be the absolute path of a file on the server"))
            };
        }
        let contents = match serde_json::from_value(file.clone()) {
            Ok(Sent::Text(text)) => text.into_bytes(),
            Ok(Sent::Base64(text)) => STANDARD
                .decode(text)
                .map_err(|_| invalid("isn't valid base64"))?,
            Ok(Sent::Uploaded(true)) => {
                return kept
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("was never uploaded"));
            }
            _ => return Err(invalid("must be a path or a file")),
        };
        if contents.is_empty() {
            return Err(invalid("is empty"));
        }
        if contents.len() > MAX_FILE_BYTES {
            return Err(invalid("is larger than 256 KiB"));
        }
        let name = hex(&random_bytes::<16>());
        let folder = self.store.folder().join(FILES);
        let target = folder.join(&name);
        self.written.push(target.clone());
        (|| {
            secrets::ensure_data_dir(&folder)?;
            let mut file = create_private(&target)?;
            file.write_all(&contents)?;
            file.sync_all()?;
            anyhow::Ok(())
        })()
        .context("could not store an uploaded file")
        .map_err(Invalid::other)?;
        Ok(format!("{FILES}/{name}"))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        for path in &self.written {
            let _ = fs::remove_file(path);
        }
    }
}

/// The name of an uploaded file, if `file` is one.
fn uploaded(file: &str) -> Option<&str> {
    let name = file.strip_prefix(FILES)?.strip_prefix('/')?;
    (!name.is_empty() && name.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(name)
}

/// The paths of the settings `table` has.
fn paths(table: &toml::Table) -> Vec<String> {
    let outputs = table
        .get(AUDIT_EXPORT)
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|outputs| outputs.keys().map(|name| format!("{AUDIT_EXPORT}.{name}")));
    SETTINGS_PATHS
        .iter()
        .filter(|path| get(table, path).is_some())
        .map(|path| (*path).to_owned())
        .chain(outputs)
        .collect()
}

fn get<'a>(table: &'a toml::Table, path: &str) -> Option<&'a toml::Value> {
    match path.split_once('.') {
        Some((first, rest)) => value_at(table.get(first)?, rest),
        None => table.get(path),
    }
}

fn value_at<'a>(value: &'a toml::Value, path: &str) -> Option<&'a toml::Value> {
    path.split('.').try_fold(value, |value, key| value.get(key))
}

fn value_at_mut<'a>(value: &'a mut toml::Value, path: &str) -> Option<&'a mut toml::Value> {
    path.split('.')
        .try_fold(value, |value, key| value.get_mut(key))
}

fn json_at_mut<'a>(value: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    path.split('.')
        .try_fold(value, |value, key| value.get_mut(key))
}

fn set(table: &mut toml::Table, path: &str, value: toml::Value) {
    match path.split_once('.') {
        Some((first, rest)) => {
            let inner = table
                .entry(first)
                .or_insert_with(|| toml::Table::new().into());
            if !inner.is_table() {
                *inner = toml::Table::new().into();
            }
            if let Some(inner) = inner.as_table_mut() {
                set(inner, rest, value);
            }
        }
        None => {
            table.insert(path.to_owned(), value);
        }
    }
}

/// Removes the setting, and the tables it leaves empty.
fn remove(table: &mut toml::Table, path: &str) {
    let Some((first, rest)) = path.split_once('.') else {
        table.remove(path);
        return;
    };
    let Some(inner) = table.get_mut(first).and_then(toml::Value::as_table_mut) else {
        return;
    };
    remove(inner, rest);
    if inner.is_empty() {
        table.remove(first);
    }
}

/// TOML has no null: a field without a value isn't there.
fn strip_nulls(value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.retain(|_, value| !value.is_null());
        fields.values_mut().for_each(strip_nulls);
    }
}

fn read(path: &Path) -> anyhow::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn parse(path: &Path) -> anyhow::Result<toml::Table> {
    read(path)?
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("{} can't be read", path.display()))
}

/// Replaces the file, or leaves it as it was, whenever the server stops.
fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    let folder = path.parent().context("the file has no folder")?;
    (|| {
        secrets::ensure_data_dir(folder)?;
        let mut partial = path.as_os_str().to_owned();
        partial.push(".new");
        let partial = PathBuf::from(partial);
        remove_file(&partial)?;
        let mut file = create_private(&partial)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&partial, path)?;
        crate::backups::destination::sync_directory(folder)?;
        anyhow::Ok(())
    })()
    .with_context(|| format!("could not write {}", path.display()))
}

fn remove_file(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The certificate the server answers HTTPS with, for the Server page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CertificateStatus {
    /// The one the server made itself, which browsers warn about.
    pub self_signed: bool,
    /// Why there is no better one yet, or why a renewal failed.
    pub error: Option<String>,
    /// Of a certificate file: the names it is for and when it expires.
    pub names: Vec<String>,
    pub expires_at: Option<i64>,
}

/// The running server, as the Server page sees and restarts it.
#[derive(Debug, Default)]
pub struct Running {
    pub started_at: i64,
    listening: OnceLock<SocketAddr>,
    certificate: Mutex<CertificateStatus>,
    /// Held while settings are checked and saved.
    pub saving: tokio::sync::Mutex<()>,
    restarting: AtomicBool,
    restart: Notify,
}

impl Running {
    pub fn new() -> Self {
        Self {
            started_at: now_ms(),
            ..Self::default()
        }
    }

    /// Where the server listens, once it does.
    pub fn listening(&self) -> Option<SocketAddr> {
        self.listening.get().copied()
    }

    pub fn now_listening(&self, address: SocketAddr) {
        let _ = self.listening.set(address);
    }

    pub fn certificate(&self) -> CertificateStatus {
        self.lock_certificate().clone()
    }

    pub fn set_certificate(&self, status: CertificateStatus) {
        *self.lock_certificate() = status;
    }

    pub fn certificate_failed(&self, error: String) {
        self.lock_certificate().error = Some(error);
    }

    fn lock_certificate(&self) -> std::sync::MutexGuard<'_, CertificateStatus> {
        self.certificate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The server is about to [restart](Self::restart), so nothing else may
    /// change its settings.
    pub fn restart_soon(&self) {
        self.restarting.store(true, Ordering::Release);
    }

    pub fn restart(&self) {
        self.restart_soon();
        self.restart.notify_one();
    }

    /// The server is to stop instead.
    pub fn cancel_restart(&self) {
        self.restarting.store(false, Ordering::Release);
    }

    pub fn restarting(&self) -> bool {
        self.restarting.load(Ordering::Acquire)
    }

    pub async fn restart_requested(&self) {
        self.restart.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn changes(changes: &[(&str, Value)]) -> BTreeMap<String, Value> {
        changes
            .iter()
            .map(|(path, value)| ((*path).to_owned(), value.clone()))
            .collect()
    }

    fn settings(store: &Store) -> BTreeMap<String, toml::Value> {
        store.settings().unwrap().into_iter().collect()
    }

    fn uploads(store: &Store) -> usize {
        fs::read_dir(store.folder().join(FILES)).map_or(0, Iterator::count)
    }

    #[test]
    fn settings_are_saved_changed_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let empty = store.revision().unwrap();
        store
            .draft(&changes(&[
                ("public_url", json!("https://rmm.example.com")),
                ("turn.host", json!("turn.example.com")),
                ("turn.listen", json!("0.0.0.0:3479")),
                (
                    "audit_export.siem",
                    json!({ "syslog": "udp://logs", "framing": null }),
                ),
            ]))
            .unwrap()
            .save()
            .unwrap();
        assert_ne!(store.revision().unwrap(), empty);
        let saved = settings(&store);
        assert_eq!(saved["public_url"], "https://rmm.example.com".into());
        assert_eq!(saved["audit_export.siem"]["syslog"], "udp://logs".into());
        assert!(saved["audit_export.siem"].get("framing").is_none());

        store
            .draft(&changes(&[
                ("turn.host", Value::Null),
                ("audit_export.siem", Value::Null),
            ]))
            .unwrap()
            .save()
            .unwrap();
        let saved = settings(&store);
        assert_eq!(
            saved.keys().collect::<Vec<_>>(),
            ["public_url", "turn.listen"]
        );

        assert!(store.reset(&["turn".to_owned()]).is_err());
        assert_eq!(
            store.reset(&["turn.listen".to_owned()]).unwrap(),
            ["turn.listen"]
        );
        assert_eq!(settings(&store).len(), 1);
        assert_eq!(store.reset(&[]).unwrap(), ["public_url"]);
        assert!(settings(&store).is_empty());
    }

    #[test]
    fn uploaded_files_live_as_long_as_the_setting_that_uses_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let files = json!({
            "mode": "files",
            "cert_path": { "text": "certificate" },
            "key_path": { "base64": "a2V5" },
        });
        // A draft that isn't saved leaves nothing behind.
        drop(store.draft(&changes(&[("tls", files.clone())])).unwrap());
        assert_eq!(uploads(&store), 0);

        store
            .draft(&changes(&[("tls", files)]))
            .unwrap()
            .save()
            .unwrap();
        store.accept().unwrap();
        assert_eq!(uploads(&store), 2);
        let saved = settings(&store);
        let key = saved["tls"]["key_path"].as_str().unwrap().to_owned();
        assert_eq!(fs::read_to_string(&key).unwrap(), "key");
        let shown = store.shown("tls", serde_json::to_value(&saved["tls"]).unwrap());
        assert_eq!(shown["key_path"], json!({ "uploaded": true }));

        // One is kept and one replaced; the old one stays until the server
        // has started with the new one.
        let renewed = json!({
            "mode": "files",
            "cert_path": { "text": "renewed" },
            "key_path": { "uploaded": true },
        });
        store
            .draft(&changes(&[("tls", renewed)]))
            .unwrap()
            .save()
            .unwrap();
        assert_eq!(uploads(&store), 3);
        store.accept().unwrap();
        assert_eq!(uploads(&store), 2);
        assert_eq!(settings(&store)["tls"]["key_path"].as_str(), Some(&*key));

        for bad in [
            json!("relative.pem"),
            json!("files/00"),
            json!({ "text": "" }),
            json!({ "base64": "%" }),
            json!({ "text": "x".repeat(MAX_FILE_BYTES + 1) }),
            json!(5),
        ] {
            let tls = json!({ "mode": "files", "cert_path": bad });
            assert!(store.draft(&changes(&[("tls", tls)])).is_err(), "{bad}");
        }
        let never = json!({ "ca_file": { "uploaded": true } });
        assert!(
            store
                .draft(&changes(&[("audit_export.siem", never)]))
                .is_err()
        );
        assert_eq!(uploads(&store), 2);
    }

    #[test]
    fn settings_the_server_cant_start_with_are_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let save = |host: &str| {
            store
                .draft(&changes(&[("turn.host", json!(host))]))
                .unwrap()
                .save()
                .unwrap();
        };
        // Nothing is on trial.
        assert!(!store.refuse("no").unwrap());
        store.start_trial().unwrap();

        save("one");
        store.start_trial().unwrap();
        store.accept().unwrap();
        store.start_trial().unwrap();
        assert_eq!(settings(&store)["turn.host"], "one".into());

        save("two");
        store.start_trial().unwrap();
        assert!(store.refuse("the port is taken").unwrap());
        assert_eq!(settings(&store)["turn.host"], "one".into());
        assert_eq!(store.refused().unwrap().error, "the port is taken");

        // Killed while it started: the next start doesn't try again.
        save("three");
        store.start_trial().unwrap();
        store.start_trial().unwrap();
        assert_eq!(settings(&store)["turn.host"], "one".into());

        save("four");
        store.start_trial().unwrap();
        store.accept().unwrap();
        assert!(store.refused().is_none());
        assert_eq!(settings(&store)["turn.host"], "four".into());

        // The database chosen at setup is on trial, too.
        store
            .choose_database(Some("postgres://db/meshrmm"))
            .unwrap();
        assert!(settings(&store).contains_key("database.url"));
        store.start_trial().unwrap();
        assert!(store.refuse("no database").unwrap());
        assert!(!settings(&store).contains_key("database.url"));
        assert_eq!(settings(&store)["turn.host"], "four".into());
    }

    #[test]
    fn messages_dont_name_uploaded_files() {
        let store = Store::new(Path::new("/data"));
        assert_eq!(
            store.worded(
                "no certificate /data/settings/files/0af3 and key /data/settings/files/9b: bad"
            ),
            "no certificate (uploaded) and key (uploaded): bad"
        );
        assert_eq!(store.worded("no file /etc/a.pem"), "no file /etc/a.pem");
    }

    #[test]
    fn only_the_listed_settings_are_known() {
        for path in SETTINGS_PATHS {
            assert!(known(path));
        }
        assert!(known("audit_export.siem"));
        for path in [
            "data_dir",
            "database.url",
            "database.postgres_bin_dir",
            "downloads.dir",
            "downloads.rcodesign",
            "audit_export",
            "audit_export.",
            "audit_export.a.b",
            "turn",
        ] {
            assert!(!known(path), "{path}");
        }
    }
}
