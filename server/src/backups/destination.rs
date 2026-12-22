//! Where backups are kept: a directory, or an S3-compatible bucket. A backup
//! appears there under its name only once it is complete.
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use futures_util::TryStreamExt;
use object_store::{
    ClientOptions, ObjectStore, ObjectStoreExt, PutPayload,
    aws::{AmazonS3, AmazonS3Builder},
    path::Path as ObjectPath,
};

use super::archive::SpaceGuard;
use crate::{
    config::{BackupsConfig, S3Config},
    storage::create_private,
};

const PREFIX: &str = "meshrmm-";
const SUFFIX: &str = ".tar.gz.age";
const TIME_FORMAT: &str = "%Y%m%dT%H%M%SZ";
/// What is read, sent or held in memory at once. S3 takes at most 10,000
/// parts, so a backup over 156 GiB goes in larger ones.
const PART_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
/// For one request, which carries at most a part.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// A backup's name: `meshrmm-<server>-<UTC time>.tar.gz.age`. The server is
/// its public host, so servers that share a destination neither restore nor
/// delete each other's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub server: String,
    pub at_ms: i64,
}

impl Name {
    /// Names have whole seconds.
    pub fn new(public_url: &url::Url, at_ms: i64) -> Self {
        Self {
            server: server_name(public_url),
            at_ms: at_ms - at_ms.rem_euclid(1000),
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (server, at) = text
            .strip_prefix(PREFIX)?
            .strip_suffix(SUFFIX)?
            .rsplit_once('-')?;
        let at = NaiveDateTime::parse_from_str(at, TIME_FORMAT).ok()?;
        (!server.is_empty()).then(|| Self {
            server: server.to_owned(),
            at_ms: at.and_utc().timestamp_millis(),
        })
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = DateTime::<Utc>::from_timestamp_millis(self.at_ms).unwrap_or_default();
        write!(
            formatter,
            "{PREFIX}{}-{}{SUFFIX}",
            self.server,
            at.format(TIME_FORMAT)
        )
    }
}

/// The public host, and its port if it isn't HTTPS's, as part of a file name.
pub fn server_name(public_url: &url::Url) -> String {
    let mut name: String = public_url
        .host_str()
        .unwrap_or("server")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if let Some(port) = public_url.port() {
        name.push_str(&format!("_{port}"));
    }
    name
}

/// A backup in a destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub name: Name,
    pub size_bytes: u64,
}

pub enum Destination {
    Directory(PathBuf),
    S3(Bucket),
}

pub struct Bucket {
    store: AmazonS3,
    prefix: String,
    label: String,
}

impl fmt::Display for Destination {
    /// Where it is, for messages.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Directory(path) => write!(formatter, "{}", path.display()),
            Self::S3(bucket) => formatter.write_str(&bucket.label),
        }
    }
}

/// Where the bucket is, without its key.
pub fn describe_s3(config: &S3Config) -> String {
    let prefix = config.prefix.trim_matches('/');
    let folder = if prefix.is_empty() {
        String::new()
    } else {
        format!("/{prefix}")
    };
    match &config.endpoint {
        Some(endpoint) => format!(
            "s3://{}{folder} at {}",
            config.bucket,
            endpoint.as_str().trim_end_matches('/')
        ),
        None => format!("s3://{}{folder}", config.bucket),
    }
}

/// Every destination `config` names, each with why it can't be used.
pub fn all(config: &BackupsConfig) -> Vec<(String, anyhow::Result<Destination>)> {
    let mut all = Vec::new();
    if let Some(directory) = &config.directory {
        all.push((
            directory.display().to_string(),
            Ok(Destination::Directory(directory.clone())),
        ));
    }
    if let Some(s3) = &config.s3 {
        all.push((describe_s3(s3), bucket(s3).map(Destination::S3)));
    }
    all
}

fn bucket(config: &S3Config) -> anyhow::Result<Bucket> {
    let secret = super::read_secret(&config.secret_access_key_file, "s3.secret_access_key_file")?;
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(&config.bucket)
        .with_region(&config.region)
        .with_access_key_id(&config.access_key_id)
        .with_secret_access_key(secret)
        // Not every S3-compatible service deletes in bulk.
        .with_disable_bulk_delete(true)
        .with_client_options(
            ClientOptions::new()
                .with_timeout(REQUEST_TIMEOUT)
                // Backups are encrypted, and requests signed rather than
                // carrying the key, so a bucket on the local network may be
                // reached without TLS.
                .with_allow_http(true),
        );
    if let Some(endpoint) = &config.endpoint {
        builder = builder.with_endpoint(endpoint.as_str().trim_end_matches('/'));
    }
    Ok(Bucket {
        store: builder.build().context("the S3 settings are invalid")?,
        prefix: config.prefix.trim_matches('/').to_owned(),
        label: describe_s3(config),
    })
}

/// What went wrong, once: each layer of an S3 error repeats those below it.
/// Of the document a service answers with, only its code and message.
fn s3_error(error: object_store::Error) -> anyhow::Error {
    let cause = anyhow!(error).root_cause().to_string();
    let element = |name: &str| {
        let (_, after) = cause.split_once(&format!("<{name}>"))?;
        Some(after.split_once("</")?.0)
    };
    match (element("Code"), element("Message")) {
        (Some(code), Some(message)) => anyhow!("{code}: {message}"),
        _ => anyhow!(cause),
    }
}

impl Bucket {
    fn path(&self, name: &str) -> ObjectPath {
        if self.prefix.is_empty() {
            ObjectPath::from(name)
        } else {
            ObjectPath::from(format!("{}/{name}", self.prefix))
        }
    }

    async fn upload(&self, path: &ObjectPath, file: &Path, size: u64) -> anyhow::Result<()> {
        let mut file = File::open(file)?;
        if size <= PART_BYTES {
            let mut contents = Vec::new();
            file.read_to_end(&mut contents)?;
            self.store
                .put(path, contents.into())
                .await
                .map_err(s3_error)?;
            return Ok(());
        }
        let part = part_size(size);
        let mut upload = self.store.put_multipart(path).await.map_err(s3_error)?;
        let sent = async {
            loop {
                let (returned, contents) = tokio::task::spawn_blocking(move || {
                    let mut contents = Vec::new();
                    (&mut file).take(part).read_to_end(&mut contents)?;
                    io::Result::Ok((file, contents))
                })
                .await??;
                file = returned;
                if contents.is_empty() {
                    break;
                }
                upload
                    .put_part(PutPayload::from(contents))
                    .await
                    .map_err(s3_error)?;
            }
            upload.complete().await.map_err(s3_error)?;
            anyhow::Ok(())
        }
        .await;
        if sent.is_err() {
            // The parts sent so far take up space until they are dropped.
            let _ = upload.abort().await;
        }
        sent
    }
}

/// The size of an upload's parts, all alike but the last, as some services
/// require.
fn part_size(size: u64) -> u64 {
    PART_BYTES.max(size.div_ceil(MAX_PARTS).next_multiple_of(1024 * 1024))
}

impl Destination {
    /// Stores the finished backup `file` as `name`.
    pub async fn store(&self, name: &Name, file: &Path) -> anyhow::Result<()> {
        let size = fs::metadata(file)?.len();
        match self {
            Self::Directory(directory) => {
                // Rather than made: a disk that isn't mounted would have its
                // backups written to the one below it.
                if !directory.is_dir() {
                    bail!("the directory doesn't exist; create it, or mount its disk");
                }
                let (directory, name, file) =
                    (directory.clone(), name.to_string(), file.to_owned());
                tokio::task::spawn_blocking(move || copy_into(&directory, &name, &file)).await?
            }
            Self::S3(bucket) => {
                let path = bucket.path(&name.to_string());
                bucket
                    .upload(&path, file, size)
                    .await
                    .context("the upload failed")?;
                let stored = bucket
                    .store
                    .head(&path)
                    .await
                    .map_err(s3_error)
                    .context("the uploaded backup can't be found")?;
                if stored.size != size {
                    bail!(
                        "the upload arrived incomplete: {} of {size} bytes",
                        stored.size
                    );
                }
                Ok(())
            }
        }
    }

    /// The backups kept here, of any server, newest first.
    pub async fn list(&self) -> anyhow::Result<Vec<Stored>> {
        let mut found = Vec::new();
        match self {
            Self::Directory(directory) => {
                for entry in fs::read_dir(directory)
                    .with_context(|| format!("could not read {}", directory.display()))?
                {
                    let entry = entry?;
                    let Some(name) = entry.file_name().to_str().and_then(Name::parse) else {
                        continue;
                    };
                    let metadata = entry.metadata()?;
                    if metadata.is_file() {
                        found.push(Stored {
                            name,
                            size_bytes: metadata.len(),
                        });
                    }
                }
            }
            Self::S3(bucket) => {
                let prefix =
                    (!bucket.prefix.is_empty()).then(|| ObjectPath::from(bucket.prefix.as_str()));
                let objects: Vec<_> = bucket
                    .store
                    .list(prefix.as_ref())
                    .try_collect()
                    .await
                    .map_err(s3_error)
                    .with_context(|| format!("could not list {}", bucket.label))?;
                for object in objects {
                    let Some(name) = object.location.filename().and_then(Name::parse) else {
                        continue;
                    };
                    // Only the folder's own objects, not those below it.
                    if object.location == bucket.path(&name.to_string()) {
                        found.push(Stored {
                            name,
                            size_bytes: object.size,
                        });
                    }
                }
            }
        }
        found.sort_by_key(|stored| std::cmp::Reverse(stored.name.at_ms));
        Ok(found)
    }

    /// Copies a backup to `into`, a new file.
    pub async fn fetch(&self, stored: &Stored, into: &Path) -> anyhow::Result<()> {
        let mut file = SpaceGuard::new(create_private(into)?, into)?;
        match self {
            Self::Directory(directory) => {
                let mut from = File::open(directory.join(stored.name.to_string()))?;
                io::copy(&mut from, &mut file)?;
            }
            Self::S3(bucket) => {
                let path = bucket.path(&stored.name.to_string());
                let mut at = 0;
                while at < stored.size_bytes {
                    let end = stored.size_bytes.min(at + PART_BYTES);
                    let part = bucket
                        .store
                        .get_range(&path, at..end)
                        .await
                        .map_err(s3_error)
                        .context("the download failed")?;
                    file.write_all(&part)?;
                    at = end;
                }
            }
        }
        Ok(())
    }

    async fn remove(&self, name: &Name) -> anyhow::Result<()> {
        match self {
            Self::Directory(directory) => fs::remove_file(directory.join(name.to_string()))?,
            Self::S3(bucket) => bucket
                .store
                .delete(&bucket.path(&name.to_string()))
                .await
                .map_err(s3_error)?,
        }
        Ok(())
    }

    /// Deletes `server`'s backups made before `before_ms`, except its
    /// newest [`ALWAYS_KEPT`]. Returns how many it deleted.
    pub async fn prune(&self, server: &str, before_ms: i64) -> anyhow::Result<usize> {
        let mut stored = self.list().await?;
        stored.retain(|stored| stored.name.server == server);
        let mut removed = 0;
        for old in expired(&stored, before_ms) {
            self.remove(&old.name)
                .await
                .with_context(|| format!("could not delete {}", old.name))?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Removes what a server that stopped while it copied a backup here left.
    pub fn sweep(&self, server: &str) {
        let Self::Directory(directory) = self else {
            return;
        };
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let partial = name
                .to_str()
                .and_then(|name| name.strip_prefix('.')?.strip_suffix(PARTIAL))
                .and_then(Name::parse);
            if partial.is_some_and(|partial| partial.server == server) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

const PARTIAL: &str = ".part";

/// How many of a server's newest backups are kept however old they are, so
/// that a change of clock or retention can't leave it without any.
pub const ALWAYS_KEPT: usize = 3;

/// Those of `newest_first` to delete.
fn expired(newest_first: &[Stored], before_ms: i64) -> impl Iterator<Item = &Stored> {
    newest_first
        .iter()
        .skip(ALWAYS_KEPT)
        .filter(move |stored| stored.name.at_ms < before_ms)
}

/// Copies `file` into `directory` under a hidden name, flushes it to disk
/// and gives it its name.
pub fn copy_into(directory: &Path, name: &str, file: &Path) -> anyhow::Result<()> {
    let target = directory.join(name);
    if target.exists() {
        bail!("{} already exists", target.display());
    }
    let partial = directory.join(format!(".{name}{PARTIAL}"));
    let _ = fs::remove_file(&partial);
    let copied = (|| {
        let mut to = SpaceGuard::new(create_private(&partial)?, &partial)?;
        io::copy(&mut File::open(file)?, &mut to)?;
        to.into_inner().sync_all()?;
        fs::rename(&partial, &target)?;
        sync_directory(directory)
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&partial);
    }
    copied.with_context(|| format!("could not write {}", target.display()))
}

/// Makes renames in `directory` survive a power cut.
pub fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::DAY_MS;

    const AT: i64 = 1_766_286_000_000; // 2025-12-21T03:00:00Z

    fn url(text: &str) -> url::Url {
        text.parse().unwrap()
    }

    #[test]
    fn names_hold_the_server_and_the_time() {
        let name = Name::new(&url("https://rmm.example-2.com"), AT + 123);
        assert_eq!(
            name.to_string(),
            "meshrmm-rmm.example-2.com-20251221T030000Z.tar.gz.age"
        );
        assert_eq!(Name::parse(&name.to_string()), Some(name));
        assert_eq!(server_name(&url("https://[::1]:8443")), "___1__8443");
        for other in [
            "meshrmm-20251221T030000Z.tar.gz.age",
            "meshrmm--20251221T030000Z.tar.gz.age",
            "meshrmm-rmm-20251221.tar.gz.age",
            "meshrmm-rmm-20251221T030000Z.tar.gz.age.part",
            ".meshrmm-rmm-20251221T030000Z.tar.gz.age",
            "notes.txt",
        ] {
            assert_eq!(Name::parse(other), None, "{other}");
        }
    }

    #[test]
    fn parts_fit_the_largest_backups() {
        assert_eq!(part_size(PART_BYTES + 1), PART_BYTES);
        let huge = 1024 * 1024 * 1024 * 1024;
        assert!(huge / part_size(huge) < MAX_PARTS);
    }

    fn stored(server: &str, days_ago: i64) -> Name {
        Name {
            server: server.into(),
            at_ms: AT - days_ago * DAY_MS,
        }
    }

    #[tokio::test]
    async fn retention_deletes_only_this_servers_old_backups() {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Vec::new();
        for days in [0, 5, 10, 20, 30, 40] {
            names.push(stored("rmm", days));
        }
        names.push(stored("other", 100));
        for name in &names {
            fs::write(dir.path().join(name.to_string()), "backup").unwrap();
        }
        fs::write(dir.path().join("notes.txt"), "mine").unwrap();
        let destination = Destination::Directory(dir.path().to_owned());
        assert_eq!(destination.prune("rmm", AT - 15 * DAY_MS).await.unwrap(), 3);
        // The newest three stay, however short the retention.
        assert_eq!(destination.prune("rmm", AT).await.unwrap(), 0);
        let left: Vec<_> = destination
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|stored| (stored.name.server, (AT - stored.name.at_ms) / DAY_MS))
            .collect();
        assert_eq!(
            left,
            [
                ("rmm".to_owned(), 0),
                ("rmm".to_owned(), 5),
                ("rmm".to_owned(), 10),
                ("other".to_owned(), 100)
            ]
        );
        assert!(dir.path().join("notes.txt").exists());
    }

    #[tokio::test]
    async fn a_missing_directory_is_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "backup").unwrap();
        let missing = dir.path().join("mount");
        let error = Destination::Directory(missing.clone())
            .store(&stored("rmm", 0), &file)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("doesn't exist"), "{error}");
        assert!(!missing.exists());
    }

    #[test]
    fn a_stopped_copy_is_swept_and_never_listed() {
        let dir = tempfile::tempdir().unwrap();
        let partial = |server: &str| {
            let path = dir.path().join(format!(".{}{PARTIAL}", stored(server, 0)));
            fs::write(&path, "half").unwrap();
            path
        };
        let (mine, other) = (partial("rmm"), partial("other"));
        Destination::Directory(dir.path().to_owned()).sweep("rmm");
        assert!(!mine.exists() && other.exists());
    }
}
