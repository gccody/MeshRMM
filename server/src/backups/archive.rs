//! A backup file: a gzipped tar archive encrypted with the backup passphrase
//! in the age format (scrypt, then ChaCha20-Poly1305 in authenticated chunks
//! whose last one is marked), which the `age` tool also opens. A file that
//! was changed or cut short anywhere fails to open, so it can't pass for a
//! complete one.
//!
//! The archive starts with [`Manifest`], then holds the instance key, the
//! database, and the data directory's [`FOLDERS`]. Everything is streamed.
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
};

use age::{DecryptError, Decryptor, Encryptor, scrypt, secrecy::SecretString};
use anyhow::{Context, bail};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};

use crate::{db::Backend, server_settings, storage::create_private};

const MANIFEST: &str = "manifest.json";
pub const INSTANCE_KEY: &str = "instance.key";
/// A SQLite database file, or a `pg_dump` archive in its custom format.
pub const DATABASE: &str = "database";
/// The data directory's folders a restored server needs: the toolbox
/// library, generated reports, the Let's Encrypt account and certificate, and
/// what the website's Server page saved.
/// Thumbnails, which Agents send again within the hour, and the signed
/// Agent and viewer builds, which the server signs again, stay out.
pub const FOLDERS: [&str; 4] = ["toolbox", "reports", "acme", server_settings::FOLDER];
/// Raised when an older server could no longer read what this one writes.
const FORMAT: u32 = 3;
/// The format before, without the settings, which this server reads, too.
const FORMAT_WITHOUT_SETTINGS: u32 = 2;
/// scrypt's cost, as a power of two: 128 MiB of memory and about half a
/// second for each guess of the passphrase, OWASP's recommendation.
const WORK_FACTOR: u8 = 17;
/// The costliest file worth opening: 1 GiB of memory.
const MAX_WORK_FACTOR: u8 = 20;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// What a backup says about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The release that made it.
    pub server_version: String,
    pub created_at: i64,
    pub public_url: String,
    pub backend: Backend,
    /// The PostgreSQL server's major version.
    pub postgres_version: Option<u32>,
    pub migrations: Vec<Migration>,
    /// What asked for it, so a restored server can list the backup it came
    /// from, which its database was copied too early to know.
    pub request: super::Request,
}

/// A migration the backed up database has, with its checksum in hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Migration {
    pub version: i64,
    pub checksum: String,
}

impl Manifest {
    pub fn new(
        created_at: i64,
        public_url: String,
        backend: Backend,
        postgres_version: Option<u32>,
        migrations: Vec<Migration>,
        request: super::Request,
    ) -> Self {
        Self {
            format: FORMAT,
            server_version: meshrmm_self_update::CURRENT_VERSION.to_owned(),
            created_at,
            public_url,
            backend,
            postgres_version,
            migrations,
            request,
        }
    }
}

/// Free space a backup or restore leaves on a disk, so that it never takes
/// the last of what the running server's database needs.
const SPACE_RESERVE: u64 = 64 * 1024 * 1024;
const SPACE_CHECK_EVERY: u64 = 16 * 1024 * 1024;

/// Fails unless the disk that holds `path` has room for `bytes` more and
/// [`SPACE_RESERVE`] besides.
pub fn ensure_space(path: &Path, bytes: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        let disk = rustix::fs::statvfs(path)?;
        let free = disk.f_bavail.saturating_mul(disk.f_frsize);
        if free < bytes.saturating_add(SPACE_RESERVE) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!(
                    "the disk that holds {} is too full: {} MiB are free and {} MiB are needed",
                    path.display(),
                    free / (1024 * 1024),
                    bytes.saturating_add(SPACE_RESERVE).div_ceil(1024 * 1024),
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (path, bytes);
    Ok(())
}

/// A file being written that stops before it fills the disk.
pub struct SpaceGuard<W> {
    inner: W,
    path: PathBuf,
    unchecked: u64,
}

impl<W> SpaceGuard<W> {
    /// `path` is the file, or anything else on its disk.
    pub fn new(inner: W, path: &Path) -> io::Result<Self> {
        ensure_space(path, 0)?;
        Ok(Self {
            inner,
            path: path.to_owned(),
            unchecked: 0,
        })
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for SpaceGuard<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.unchecked >= SPACE_CHECK_EVERY {
            ensure_space(&self.path, 0)?;
            self.unchecked = 0;
        }
        let written = self.inner.write(bytes)?;
        self.unchecked += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Writes a backup to a new file at `path` and flushes it to disk. Returns
/// its size. `database` is the database's snapshot; the rest is read from
/// `data_dir`, after the snapshot was taken, so every file it names is there
/// unless it was deleted since.
pub fn write(
    path: &Path,
    passphrase: &SecretString,
    manifest: &Manifest,
    database: &Path,
    data_dir: &Path,
) -> anyhow::Result<u64> {
    let file = create_private(path)
        .with_context(|| format!("could not create the backup file {}", path.display()))?;
    let mut recipient = scrypt::Recipient::new(passphrase.clone());
    recipient.set_work_factor(WORK_FACTOR);
    let encrypted = Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
        .context("could not encrypt the backup")?
        .wrap_output(BufWriter::new(SpaceGuard::new(file, path)?))
        .context("could not write the backup")?;
    let mut archive = tar::Builder::new(GzEncoder::new(encrypted, Compression::fast()));
    let text = serde_json::to_vec_pretty(manifest).context("could not describe the backup")?;
    append(&mut archive, MANIFEST, text.len() as u64, text.as_slice())?;
    append_file(&mut archive, INSTANCE_KEY, &data_dir.join(INSTANCE_KEY))?
        .then_some(())
        .context("the instance key is missing from the data directory")?;
    append_file(&mut archive, DATABASE, database)?
        .then_some(())
        .context("the database's snapshot is missing")?;
    for folder in FOLDERS {
        append_folder(&mut archive, folder, &data_dir.join(folder))?;
    }
    let file = (|| {
        archive
            .into_inner()?
            .finish()?
            // Without this last chunk the file doesn't open.
            .finish()?
            .into_inner()
            .map_err(io::IntoInnerError::into_error)
    })()
    .context("could not write the backup")?
    .into_inner();
    file.sync_all()
        .context("could not flush the backup to disk")?;
    Ok(file.metadata()?.len())
}

fn append<W: Write>(
    archive: &mut tar::Builder<W>,
    name: &str,
    size: u64,
    contents: impl Read,
) -> anyhow::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o600);
    archive
        .append_data(
            &mut header,
            name,
            Exactly {
                inner: contents,
                left: size,
            },
        )
        .with_context(|| format!("could not add {name} to the backup"))
}

/// Whether the file was there; one deleted since it was listed is left out.
fn append_file<W: Write>(
    archive: &mut tar::Builder<W>,
    name: &str,
    path: &Path,
) -> anyhow::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    let size = file
        .metadata()
        .with_context(|| format!("could not read {}", path.display()))?
        .len();
    append(archive, name, size, file)?;
    Ok(true)
}

fn append_folder<W: Write>(
    archive: &mut tar::Builder<W>,
    name: &str,
    path: &Path,
) -> anyhow::Result<()> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("could not read {}", path.display()))?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        // Files still being written.
        if file_name.starts_with('.') {
            continue;
        }
        let kind = match entry.file_type() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            kind => kind.with_context(|| format!("could not read {}", path.display()))?,
        };
        let name = format!("{name}/{file_name}");
        if kind.is_dir() {
            append_folder(archive, &name, &entry.path())?;
        } else if kind.is_file() {
            append_file(archive, &name, &entry.path())?;
        }
    }
    Ok(())
}

/// Reads exactly as much as the archive's header says: a file that grew is
/// cut there, and one that shrank is an error rather than a broken archive.
struct Exactly<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Exactly<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let most = usize::try_from(self.left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = self.inner.read(&mut buffer[..most])?;
        if read == 0 && most > 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the file changed while it was read",
            ));
        }
        self.left -= read as u64;
        Ok(read)
    }
}

/// Decrypts and checks the whole backup at `path`, unpacking it into
/// `into`, an empty directory. Only what passed the check is there when it
/// returns `Ok`.
pub fn unpack(path: &Path, passphrase: &SecretString, into: &Path) -> anyhow::Result<Manifest> {
    let file = File::open(path)
        .with_context(|| format!("could not open the backup {}", path.display()))?;
    let encrypted =
        Decryptor::new_buffered(BufReader::with_capacity(128 * 1024, file)).map_err(|error| {
            match error {
                DecryptError::InvalidMac => anyhow::anyhow!("the backup is damaged"),
                error => {
                    anyhow::anyhow!("{} isn't a backup, or is damaged: {error}", path.display())
                }
            }
        })?;
    if !encrypted.is_scrypt() {
        bail!(
            "{} isn't a backup: it isn't encrypted with a passphrase",
            path.display()
        );
    }
    let mut identity = scrypt::Identity::new(passphrase.clone());
    identity.set_max_work_factor(MAX_WORK_FACTOR);
    let decrypted = encrypted
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|error| match error {
            DecryptError::DecryptionFailed
            | DecryptError::KeyDecryptionFailed
            | DecryptError::NoMatchingKeys => {
                anyhow::anyhow!("the passphrase is wrong for this backup")
            }
            DecryptError::InvalidMac => anyhow::anyhow!("the backup is damaged"),
            error => anyhow::anyhow!("the backup can't be decrypted: {error}"),
        })?;
    let mut archive = tar::Archive::new(GzDecoder::new(decrypted));
    let mut manifest = None;
    let mut found = Vec::new();
    for entry in archive.entries().context(DAMAGED)? {
        let mut entry = entry.context(DAMAGED)?;
        let name = entry.path().context(DAMAGED)?.into_owned();
        if manifest.is_none() {
            if name != Path::new(MANIFEST) {
                bail!("the file isn't a MeshRMM backup");
            }
            manifest = Some(read_manifest(&mut entry)?);
            continue;
        }
        if !entry.header().entry_type().is_file() || !expected(&name) {
            bail!("the backup holds an unexpected entry, {}", name.display());
        }
        let target = into.join(&name);
        if let Some(parent) = target.parent() {
            crate::secrets::ensure_data_dir(parent)?;
        }
        copy(&mut entry, &target)?;
        found.push(name);
    }
    // The archive's end, and what follows it: the checksum, and the marked
    // last chunk without which the file was cut short.
    let mut rest = archive.into_inner();
    io::copy(&mut rest, &mut io::sink()).context(DAMAGED)?;
    io::copy(&mut rest.into_inner(), &mut io::sink()).context(DAMAGED)?;
    let manifest = manifest.context("the backup is empty")?;
    for name in [INSTANCE_KEY, DATABASE] {
        if !found.iter().any(|found| found == Path::new(name)) {
            bail!("the backup has no {name}");
        }
    }
    Ok(manifest)
}

const DAMAGED: &str = "the backup is damaged or was cut short";

fn read_manifest(entry: &mut impl Read) -> anyhow::Result<Manifest> {
    #[derive(Deserialize)]
    struct Format {
        format: u32,
    }
    let mut text = Vec::new();
    entry
        .take(MAX_MANIFEST_BYTES)
        .read_to_end(&mut text)
        .context(DAMAGED)?;
    let Format { format } =
        serde_json::from_slice(&text).context("the backup's description can't be read")?;
    if !(FORMAT_WITHOUT_SETTINGS..=FORMAT).contains(&format) {
        bail!("the backup was made by a newer release; restore it with that release");
    }
    serde_json::from_slice(&text).context("the backup's description can't be read")
}

/// Whether a backup holds a file of this name, which also keeps every file
/// inside the directory it is unpacked into.
fn expected(name: &Path) -> bool {
    let mut parts = Vec::new();
    for component in name.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return false,
        }
    }
    match parts.as_slice() {
        [name] => *name == INSTANCE_KEY || *name == DATABASE,
        [folder, _, ..] => FOLDERS.iter().any(|known| folder == known),
        [] => false,
    }
}

fn copy(from: &mut impl Read, path: &Path) -> anyhow::Result<()> {
    let writing = || format!("could not write {}", path.display());
    let file = create_private(path).with_context(writing)?;
    let mut file = SpaceGuard::new(file, path)?;
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let read = from.read(&mut buffer).context(DAMAGED)?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read]).with_context(writing)?;
    }
    file.into_inner().sync_all().with_context(writing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passphrase(text: &str) -> SecretString {
        SecretString::from(text.to_owned())
    }

    fn manifest() -> Manifest {
        Manifest::new(
            1_700_000_000_000,
            "https://rmm.example.com/".into(),
            Backend::Sqlite,
            None,
            vec![Migration {
                version: 1,
                checksum: "ab".into(),
            }],
            crate::backups::Request {
                trigger: crate::backups::Trigger::Schedule,
                requested_by: "backup schedule".into(),
                user_id: None,
                started_at: 1_699_999_999_000,
            },
        )
    }

    /// A data directory with a file of each kind, and the backup of it.
    fn backup(dir: &Path) -> PathBuf {
        let data = dir.join("data");
        fs::create_dir_all(data.join("toolbox")).unwrap();
        fs::create_dir_all(data.join("reports")).unwrap();
        fs::create_dir_all(data.join("acme")).unwrap();
        fs::create_dir_all(data.join("thumbnails/ab")).unwrap();
        fs::write(data.join(INSTANCE_KEY), "key").unwrap();
        // Several of age's 64 KiB chunks that don't compress.
        let mut noise = vec![0; 300_000];
        getrandom::fill(&mut noise).unwrap();
        fs::write(data.join("toolbox/file-1"), &noise).unwrap();
        fs::write(data.join("toolbox/.file-2.part"), "partial").unwrap();
        fs::write(data.join("reports/report.json"), "{}").unwrap();
        fs::write(data.join("acme/account"), "account").unwrap();
        fs::write(data.join("thumbnails/ab/device.jpg"), "jpg").unwrap();
        fs::write(dir.join("snapshot"), "database").unwrap();
        let path = dir.join("backup.age");
        let size = write(
            &path,
            &passphrase("correct horse battery"),
            &manifest(),
            &dir.join("snapshot"),
            &data,
        )
        .unwrap();
        assert_eq!(size, fs::metadata(&path).unwrap().len());
        path
    }

    fn unpack_fails(path: &Path, passphrase_text: &str) -> String {
        let into = tempfile::tempdir().unwrap();
        format!(
            "{:#}",
            unpack(path, &passphrase(passphrase_text), into.path()).unwrap_err()
        )
    }

    #[test]
    fn a_backup_unpacks_to_what_a_restore_needs() {
        let dir = tempfile::tempdir().unwrap();
        let path = backup(dir.path());
        let into = tempfile::tempdir().unwrap();
        let read = unpack(&path, &passphrase("correct horse battery"), into.path()).unwrap();
        assert_eq!(read, manifest());
        assert_eq!(
            fs::read(into.path().join("toolbox/file-1")).unwrap(),
            fs::read(dir.path().join("data/toolbox/file-1")).unwrap()
        );
        assert_eq!(fs::read(into.path().join(DATABASE)).unwrap(), b"database");
        assert_eq!(fs::read(into.path().join(INSTANCE_KEY)).unwrap(), b"key");
        assert!(into.path().join("acme/account").exists());
        assert!(into.path().join("reports/report.json").exists());
        assert!(!into.path().join("thumbnails").exists());
        assert!(!into.path().join("toolbox/.file-2.part").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(into.path().join(INSTANCE_KEY)), 0o600);
            assert_eq!(mode(into.path().join("toolbox")), 0o700);
            assert_eq!(mode(path), 0o600);
        }
    }

    #[test]
    fn a_wrong_passphrase_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = backup(dir.path());
        assert_eq!(
            unpack_fails(&path, "wrong horse battery"),
            "the passphrase is wrong for this backup"
        );
    }

    #[test]
    fn nothing_in_a_backup_is_readable_without_the_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let path = backup(dir.path());
        let bytes = fs::read(path).unwrap();
        for secret in ["rmm.example.com", MANIFEST, INSTANCE_KEY, "file-1"] {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "{secret} is readable"
            );
        }
    }

    #[test]
    fn a_cut_or_changed_backup_never_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = backup(dir.path());
        let whole = fs::read(&path).unwrap();
        let broken = dir.path().join("broken.age");
        // age's header, then its nonce, then 64 KiB chunks with 16-byte tags.
        let marker = b"\n--- ";
        let header = whole
            .windows(marker.len())
            .position(|window| window == marker)
            .unwrap();
        let header = header
            + 1
            + whole[header + 1..]
                .iter()
                .position(|b| *b == b'\n')
                .unwrap()
            + 1;
        let chunk = |n: usize| header + 16 + n * (64 * 1024 + 16);
        for length in [
            0,
            10,
            header,
            chunk(0),
            // Exactly at a chunk's end, where every chunk left is genuine.
            chunk(1),
            chunk(3),
            whole.len() / 2,
            whole.len() - 1,
        ] {
            fs::write(&broken, &whole[..length]).unwrap();
            let error = unpack_fails(&broken, "correct horse battery");
            assert!(
                error.contains("damaged"),
                "cut to {length} of {}: {error}",
                whole.len()
            );
        }
        for at in [chunk(0), chunk(2) + 7, whole.len() - 1] {
            let mut changed = whole.clone();
            changed[at] ^= 1;
            fs::write(&broken, &changed).unwrap();
            let error = unpack_fails(&broken, "correct horse battery");
            assert!(error.contains("damaged"), "changed at {at}: {error}");
        }
        let mut longer = whole.clone();
        longer.extend_from_slice(b"more");
        fs::write(&broken, &longer).unwrap();
        assert!(unpack_fails(&broken, "correct horse battery").contains("damaged"));
        fs::write(&broken, "just some text that is no backup at all").unwrap();
        assert!(unpack_fails(&broken, "correct horse battery").contains("isn't a backup"));
    }

    #[test]
    fn only_known_names_are_unpacked() {
        for name in [
            "instance.key",
            "database",
            "toolbox/a",
            "acme/a/b",
            "settings/server.toml",
            "settings/files/a",
        ] {
            assert!(expected(Path::new(name)), "{name}");
        }
        for name in [
            "",
            "toolbox",
            "server.toml",
            "database.toml",
            "/etc/passwd",
            "../instance.key",
            "toolbox/../../x",
            "thumbnails/a",
        ] {
            assert!(!expected(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn a_file_that_shrinks_while_it_is_read_fails_the_backup() {
        let mut archive = tar::Builder::new(Vec::new());
        assert!(append(&mut archive, "database", 10, &b"short"[..]).is_err());
        append(&mut archive, "database", 4, &b"longer"[..]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_disk_without_room_is_refused() {
        let error = ensure_space(Path::new("/"), u64::MAX / 2).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(error.to_string().contains("too full"), "{error}");
        ensure_space(Path::new("/"), 0).unwrap();
    }
}
