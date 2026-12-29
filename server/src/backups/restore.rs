//! `meshrmm-server backup ...` and `meshrmm-server restore`: making,
//! listing, checking and restoring backups from the command line.
//!
//! A restore unpacks and checks the whole backup in a folder of the data
//! directory first. Only then does it write [`INCOMPLETE`], put the database
//! and files in place, and remove it again; a server refuses to start while
//! it is there, so one stopped halfway can't run on half of a backup. What
//! was there before is moved aside, not deleted, except a PostgreSQL
//! database's tables, which are replaced in one transaction.
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use age::secrecy::SecretString;
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde_json::json;

use super::{
    Outcome, Request, Staging, Trigger,
    archive::{self, Manifest},
    back_up,
    database::{self, Postgres},
    destination::{self, Destination, Name, Stored, sync_directory},
    lock_backups, lock_data_dir, read_passphrase, utc,
};
use crate::{
    audit::{self, Actor, Target},
    config::{BackupsConfig, Config},
    db::{self, Backend, Database},
    reports::document::format_bytes,
    secrets::{self, InstanceKey},
    server_settings,
    time::now_ms,
};

pub const RESTORE_STAGING: &str = "restore-staging";
pub const VERIFY_STAGING: &str = "verify-staging";
/// In the data directory while a restore puts things in place.
const INCOMPLETE: &str = "restore-incomplete";
const BUSY: &str = "a backup is being made already; try again once it's done";

/// Fails if a restore was stopped halfway.
pub fn ensure_complete(data_dir: &Path) -> anyhow::Result<()> {
    if data_dir.join(INCOMPLETE).exists() {
        bail!(
            "a restore into {} stopped halfway, so its data can't be used; run `meshrmm-server restore <backup> --replace` again",
            data_dir.display()
        );
    }
    Ok(())
}

fn backups(config: &Config) -> anyhow::Result<&BackupsConfig> {
    config
        .backups
        .as_ref()
        .context("the configuration has no [backups] section")
}

fn passphrase(config: &Config, file: Option<&Path>) -> anyhow::Result<SecretString> {
    match (file, &config.backups) {
        (Some(file), _) => read_passphrase(file),
        (None, Some(backups)) => read_passphrase(&backups.passphrase_file),
        (None, None) => bail!(
            "name the file with the backup's passphrase with --passphrase-file, or set backups.passphrase_file"
        ),
    }
}

async fn open_database(config: &Config) -> anyhow::Result<Database> {
    let url = config.database_url();
    if let Some(path) = db::sqlite_path(&url)?
        && !path.exists()
    {
        bail!("there is no database at {}", path.display());
    }
    Database::connect(&url, 1).await
}

/// Makes a backup: in every configured destination, or only as `output`.
pub async fn create(config: &Config, output: Option<&Path>) -> anyhow::Result<String> {
    ensure_complete(&config.data_dir)?;
    if !config.data_dir.join(archive::INSTANCE_KEY).exists() {
        bail!(
            "there is no server to back up in {}",
            config.data_dir.display()
        );
    }
    let request = Request::new(Trigger::Cli, &Actor::cli(), now_ms());
    let lock = lock_backups(&config.data_dir)?.context(BUSY)?;
    let database = open_database(config).await?;
    let result = match output {
        Some(output) => create_file(config, &database, output, &request).await,
        None => create_stored(config, &database, &request, &lock).await,
    };
    database.close().await;
    result
}

async fn create_stored(
    config: &Config,
    database: &Database,
    request: &Request,
    lock: &super::Lock,
) -> anyhow::Result<String> {
    let retention_days = super::load_schedule(&mut &*database).await?.retention_days;
    let backups = backups(config)?;
    let outcome = back_up(config, backups, database, retention_days, request, lock).await;
    if let Err(error) = super::record(database, request, &Actor::cli(), &outcome).await {
        tracing::warn!(%error, "could not record the backup in the database");
    }
    match outcome {
        Outcome {
            error: Some(error), ..
        } => bail!("{error}"),
        Outcome {
            name, size_bytes, ..
        } => Ok(format!(
            "Backed up as {} ({}).",
            name.unwrap_or_default(),
            size(size_bytes.unwrap_or(0))
        )),
    }
}

async fn create_file(
    config: &Config,
    database: &Database,
    output: &Path,
    request: &Request,
) -> anyhow::Result<String> {
    let output = std::path::absolute(output)?;
    let directory = output.parent().context("the output needs a file name")?;
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .context("the output needs a file name")?;
    if !directory.is_dir() {
        bail!("the directory {} doesn't exist", directory.display());
    }
    if output.exists() {
        bail!("{} already exists", output.display());
    }
    let passphrase = passphrase(config, None)?;
    let staging = Staging::for_backup(&config.data_dir, request)?;
    let at_ms = request.started_at;
    let (file, bytes) = super::make(config, passphrase, database, &staging, request, at_ms).await?;
    destination::copy_into(directory, name, &file)?;
    let recorded = audit::record(
        &mut &*database,
        &Actor::cli(),
        "backup.create",
        Target::backup(name),
        json!({ "trigger": "cli", "size_bytes": bytes, "output": output.display().to_string() }),
    )
    .await;
    if let Err(error) = recorded {
        tracing::warn!(%error, "could not record the backup in the audit log");
    }
    Ok(format!(
        "Backed up to {} ({}).",
        output.display(),
        size(bytes)
    ))
}

/// What the destinations hold.
pub async fn list(config: &Config) -> anyhow::Result<String> {
    let mut text = String::new();
    for (label, destination) in destination::all(backups(config)?) {
        let stored = destination?.list().await?;
        text.push_str(&format!("{label}: {} backups\n", stored.len()));
        for stored in stored {
            text.push_str(&format!("  {}  {}\n", stored.name, size(stored.size_bytes)));
        }
    }
    Ok(text.trim_end().to_owned())
}

/// Finds `source` (a file, `latest`, or the name of a backup in one of the
/// destinations) and returns its name and its file, copied into `staging`
/// from a bucket.
async fn find(
    config: &Config,
    source: &str,
    staging: &Staging,
) -> anyhow::Result<(String, PathBuf)> {
    let path = Path::new(source);
    if path.is_file() {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        return Ok((name.into_owned(), path.to_owned()));
    }
    let wanted = Name::parse(source);
    if source != "latest" && wanted.is_none() {
        bail!(
            "{source} is neither a file nor a backup's name; `meshrmm-server backup list` shows their names"
        );
    }
    let server = destination::server_name(&config.public_url);
    let mut best: Option<(Destination, Stored)> = None;
    let mut others = 0;
    let mut failures = Vec::new();
    for (label, destination) in destination::all(backups(config)?) {
        let listed = async {
            let destination = destination?;
            let stored = destination.list().await?;
            anyhow::Ok((destination, stored))
        }
        .await;
        let (destination, stored) = match listed {
            Ok(listed) => listed,
            // The other destination may have it.
            Err(error) => {
                failures.push(format!("{label}: {error:#}"));
                continue;
            }
        };
        others += stored.len();
        let found = stored.into_iter().find(|stored| match &wanted {
            Some(name) => stored.name == *name,
            None => stored.name.server == server,
        });
        if let Some(found) = found
            && best
                .as_ref()
                .is_none_or(|(_, best)| found.name.at_ms > best.name.at_ms)
        {
            best = Some((destination, found));
        }
    }
    for failure in &failures {
        eprintln!("Could not look in {failure}");
    }
    let Some((destination, stored)) = best else {
        if wanted.is_some() {
            bail!("no destination has {source}");
        }
        bail!(
            "there is no backup of {server}, and {others} of other servers; to restore one of those, name it as `meshrmm-server backup list` shows it"
        );
    };
    eprintln!("Reading {} from {destination}.", stored.name);
    let name = stored.name.to_string();
    if let Destination::Directory(directory) = &destination {
        let path = directory.join(&name);
        return Ok((name, path));
    }
    let into = staging.join("backup");
    destination.fetch(&stored, &into).await?;
    Ok((name, into))
}

/// A backup unpacked and checked, ready to be put in place.
struct Checked {
    manifest: Manifest,
    unpacked: PathBuf,
    /// The backup's own name and size.
    name: String,
    size_bytes: u64,
}

async fn check(
    config: &Config,
    source: &str,
    passphrase: SecretString,
    staging: &Staging,
) -> anyhow::Result<Checked> {
    let (name, file) = find(config, source, staging).await?;
    let size_bytes = fs::metadata(&file)
        .with_context(|| format!("could not read {}", file.display()))?
        .len();
    let unpacked = staging.join("unpacked");
    secrets::ensure_data_dir(&unpacked)?;
    let (from, into) = (file.clone(), unpacked.clone());
    let manifest =
        tokio::task::spawn_blocking(move || archive::unpack(&from, &passphrase, &into)).await??;
    if file.starts_with(&staging.path) {
        fs::remove_file(&file).context("could not remove the downloaded file")?;
    }
    InstanceKey::read(&unpacked.join(archive::INSTANCE_KEY))
        .context("the backup's instance key can't be used")?;
    if manifest.backend == Backend::Sqlite {
        database::check_sqlite(&unpacked.join(archive::DATABASE)).await?;
    }
    Ok(Checked {
        manifest,
        unpacked,
        name,
        size_bytes,
    })
}

/// Decrypts and checks a whole backup, changing nothing.
pub async fn verify(
    config: &Config,
    source: &str,
    passphrase_file: Option<&Path>,
) -> anyhow::Result<String> {
    let passphrase = passphrase(config, passphrase_file)?;
    // A machine that never ran the server has no data directory; what is
    // unpacked holds secrets, so it goes in a private folder all the same.
    let running = config.data_dir.join(archive::INSTANCE_KEY).exists();
    let _lock = running
        .then(|| -> anyhow::Result<_> { lock_backups(&config.data_dir)?.context(BUSY) })
        .transpose()?;
    let staging = if running {
        Staging::create(&config.data_dir, VERIFY_STAGING)?
    } else {
        Staging::create(
            &std::env::temp_dir(),
            &format!("meshrmm-{VERIFY_STAGING}-{}", std::process::id()),
        )?
    };
    let Checked {
        manifest, unpacked, ..
    } = check(config, source, passphrase, &staging).await?;
    let mut notes = String::new();
    if manifest.backend == Backend::Postgres {
        let bin_dir = config.database.postgres_bin_dir.clone();
        let dump = unpacked.join(archive::DATABASE);
        let version = manifest.postgres_version.unwrap_or_default();
        tokio::task::spawn_blocking(move || Postgres::offline(bin_dir, version).check_dump(&dump))
            .await?
            .context("the file is whole, but its PostgreSQL dump could not be checked")?;
    }
    if !usable(&manifest) {
        notes.push_str(&format!(
            "\nThis release can't restore it: restore it with release {}.",
            manifest.server_version
        ));
    }
    Ok(format!(
        "The backup is whole and the passphrase opens it.\n{}{notes}",
        describe(&manifest)
    ))
}

fn describe(manifest: &Manifest) -> String {
    format!(
        "It holds {} as of {}, made by release {} from {}.",
        manifest.public_url,
        utc(manifest.created_at),
        manifest.server_version,
        match (manifest.backend, manifest.postgres_version) {
            (Backend::Sqlite, _) => "SQLite".to_owned(),
            (Backend::Postgres, Some(version)) => format!("PostgreSQL {version}"),
            (Backend::Postgres, None) => "PostgreSQL".to_owned(),
        }
    )
}

/// Whether this release can run on the backup's database.
fn usable(manifest: &Manifest) -> bool {
    manifest.migrations.iter().all(|migration| {
        manifest
            .backend
            .ships(migration.version, &migration.checksum)
    })
}

/// What a restore would replace, or `None` on an empty server.
async fn occupied(config: &Config, postgres: Option<&Postgres>) -> anyhow::Result<Option<String>> {
    let data_dir = &config.data_dir;
    for name in [archive::INSTANCE_KEY, INCOMPLETE] {
        if data_dir.join(name).exists() {
            return Ok(Some(format!("{} has {name}", data_dir.display())));
        }
    }
    for folder in archive::FOLDERS {
        let filled =
            fs::read_dir(data_dir.join(folder)).is_ok_and(|mut entries| entries.next().is_some());
        if filled {
            return Ok(Some(format!(
                "{} has a {folder} folder",
                data_dir.display()
            )));
        }
    }
    if let Some(path) = db::sqlite_path(&config.database_url())?
        && path.exists()
    {
        return Ok(Some(format!("there is a database at {}", path.display())));
    }
    if let Some(postgres) = postgres
        && postgres.has_tables().await?
    {
        return Ok(Some("the PostgreSQL database has tables".to_owned()));
    }
    Ok(None)
}

/// Restores a backup into `config`'s data directory and database.
pub async fn restore(
    config: &Config,
    source: &str,
    passphrase_file: Option<&Path>,
    replace: bool,
) -> anyhow::Result<String> {
    let passphrase = passphrase(config, passphrase_file)?;
    let data_dir = &config.data_dir;
    secrets::ensure_data_dir(data_dir)?;
    let _lock = lock_data_dir(data_dir)?.with_context(|| {
        format!(
            "the server is running on {}; stop it first",
            data_dir.display()
        )
    })?;
    let url = config.database_url();
    let sqlite = db::sqlite_path(&url)?;
    let postgres = match &sqlite {
        Some(_) => None,
        None => {
            let bin_dir = config.database.postgres_bin_dir.clone();
            Some(Postgres::connect(&url, bin_dir).await?)
        }
    };
    if !replace && let Some(what) = occupied(config, postgres.as_ref()).await? {
        bail!(
            "this server isn't empty: {what}. To replace what it holds with the backup, add --replace"
        );
    }

    let staging = Staging::create(data_dir, RESTORE_STAGING)?;
    let Checked {
        manifest,
        unpacked,
        name,
        size_bytes,
    } = check(config, source, passphrase, &staging).await?;
    let backend = if sqlite.is_some() {
        Backend::Sqlite
    } else {
        Backend::Postgres
    };
    if manifest.backend != backend {
        bail!(
            "the backup's database is {:?} and database.url is {backend:?}; a backup restores only into the database it was made from",
            manifest.backend
        );
    }
    if !usable(&manifest) {
        bail!(
            "the backup was made by release {}, whose database this release ({}) can't use; restore it with that release",
            manifest.server_version,
            meshrmm_self_update::CURRENT_VERSION
        );
    }
    let dump = unpacked.join(archive::DATABASE);
    let postgres = match postgres {
        Some(postgres) => {
            if let Some(version) = manifest.postgres_version
                && version > postgres.version
            {
                bail!(
                    "the backup is from PostgreSQL {version}, and this server is the older PostgreSQL {}",
                    postgres.version
                );
            }
            let dump = dump.clone();
            Some(
                tokio::task::spawn_blocking(move || postgres.check_dump(&dump).map(|()| postgres))
                    .await??,
            )
        }
        None => None,
    };
    // A database elsewhere may be on another disk, where only a copy of the
    // file gets, and copying can fail; so that comes first too.
    let ready = match &sqlite {
        Some(target) if target.parent() != Some(data_dir.as_path()) => {
            let parent = target.parent().context("database.url names no file")?;
            let ready = parent.join(".meshrmm-restore.db");
            secrets::ensure_data_dir(parent)?;
            let _ = fs::remove_file(&ready);
            copy_synced(&dump, &ready).inspect_err(|_| {
                let _ = fs::remove_file(&ready);
            })?;
            ready
        }
        _ => dump.clone(),
    };

    // Everything is checked and on its disk: from here on things change.
    let incomplete = data_dir.join(INCOMPLETE);
    fs::write(&incomplete, "").context("could not write to the data directory")?;
    sync_directory(data_dir)?;
    if let Some(postgres) = postgres {
        let restored =
            tokio::task::spawn_blocking(move || postgres.restore(&dump, replace)).await?;
        if let Err(error) = restored {
            // The transaction was undone, so nothing has changed.
            let _ = fs::remove_file(&incomplete);
            return Err(error).context("the database could not be restored; nothing was changed");
        }
    }
    let aside = put_in_place(data_dir, &unpacked, sqlite.as_deref(), &ready).with_context(|| {
        "the restore stopped halfway and the server won't start on it; solve this and run it again with --replace"
    })?;
    // Before the database is opened: SQLite gives the files it makes beside a
    // database to that database's owner.
    #[cfg(unix)]
    give_to_owner(data_dir, sqlite.as_deref())
        .context("could not give the restored files to the data directory's owner")?;
    note_restore(config, &manifest, &name, size_bytes).await;
    fs::remove_file(&incomplete).context("could not finish the restore")?;
    sync_directory(data_dir)?;
    drop(staging);

    let mut text = format!("Restored. {}\n", describe(&manifest));
    if !aside.is_empty() {
        text.push_str("What was there before is kept in:\n");
        for path in &aside {
            text.push_str(&format!("  {}\n", path.display()));
        }
        text.push_str("Delete it once the server works; it holds the old instance key.\n");
    }
    // The backup's settings may say another address than those it replaced.
    let reloaded = config.reloaded();
    let config = reloaded.as_ref().unwrap_or(config);
    if let Err(error) = &reloaded {
        text.push_str(&format!(
            "The backup's server settings can't be used here: {error:#}. `meshrmm-server admin reset-server-settings` forgets them.\n"
        ));
    }
    if manifest.public_url != config.public_origin() {
        text.push_str(&format!(
            "Agents, passkeys and links know the server as {}, but public_url is {}: they won't find it there.\n",
            manifest.public_url,
            config.public_origin()
        ));
    }
    text.push_str("Start the server to use it.");
    Ok(text)
}

/// Moves what the data directory holds aside and what was unpacked in.
/// Returns where the old things are.
fn put_in_place(
    data_dir: &Path,
    unpacked: &Path,
    sqlite: Option<&Path>,
    database: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let stamp = DateTime::<Utc>::from(std::time::SystemTime::now()).format("%Y%m%dT%H%M%SZ");
    let folder = format!("replaced-{stamp}");
    let mut aside = Vec::new();
    let mut set_aside = |path: &Path| -> anyhow::Result<()> {
        if path.symlink_metadata().is_err() {
            return Ok(());
        }
        let into = path.parent().unwrap_or(data_dir).join(&folder);
        secrets::ensure_data_dir(&into)?;
        rename(path, &into.join(path.file_name().unwrap_or_default()))?;
        if !aside.contains(&into) {
            aside.push(into);
        }
        Ok(())
    };
    let items = [archive::INSTANCE_KEY]
        .into_iter()
        .chain(archive::FOLDERS)
        .map(|name| (data_dir.join(name), unpacked.join(name)));
    for (target, new) in items {
        // Files the backup doesn't know go, too, but a certificate and this
        // server's settings are worth keeping if the backup has none.
        let kept = ["acme", server_settings::FOLDER];
        if new.exists() || !kept.iter().any(|name| target.ends_with(name)) {
            set_aside(&target)?;
        }
        if new.exists() {
            rename(&new, &target)?;
        }
    }
    if let Some(target) = sqlite {
        // The write-ahead log belongs to the old database: beside the new
        // one, SQLite would replay it into that.
        for suffix in ["", "-wal", "-shm"] {
            let mut name = target.as_os_str().to_owned();
            name.push(suffix);
            set_aside(Path::new(&name))?;
        }
        rename(database, target)?;
        if let Some(parent) = target.parent() {
            sync_directory(parent)?;
        }
    }
    server_settings::Store::new(data_dir).forget_trial()?;
    sync_directory(data_dir)?;
    Ok(aside)
}

fn rename(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::rename(from, to)
        .with_context(|| format!("could not move {} to {}", from.display(), to.display()))
}

fn copy_synced(from: &Path, to: &Path) -> anyhow::Result<()> {
    (|| {
        let file = crate::storage::create_private(to)?;
        let mut file = archive::SpaceGuard::new(file, to)?;
        io::copy(&mut fs::File::open(from)?, &mut file)?;
        file.into_inner().sync_all()
    })()
    .with_context(|| format!("could not write {}", to.display()))
}

/// Run by root, a restore would leave files the server's own user can't
/// read: they go to whoever owns the data directory.
#[cfg(unix)]
fn give_to_owner(data_dir: &Path, sqlite: Option<&Path>) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, chown};
    fn give(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
        let metadata = match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            metadata => metadata?,
        };
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                give(&entry?.path(), uid, gid)?;
            }
        }
        if (metadata.uid(), metadata.gid()) == (uid, gid) || metadata.is_symlink() {
            return Ok(());
        }
        chown(path, Some(uid), Some(gid))
    }
    let owner = fs::metadata(data_dir)?;
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    for name in [archive::INSTANCE_KEY].into_iter().chain(archive::FOLDERS) {
        give(&data_dir.join(name), owner.uid(), owner.gid())?;
    }
    if let Some(database) = sqlite {
        give(database, owner.uid(), owner.gid())?;
    }
    Ok(())
}

/// Leaves the restore in the restored server's audit log, and the backup in
/// its list of them.
async fn note_restore(config: &Config, manifest: &Manifest, name: &str, size_bytes: u64) {
    let note = async |database: &Database| {
        let mut transaction = database.begin().await?;
        super::resume_after_restore(&mut transaction, manifest, name, size_bytes, now_ms()).await?;
        audit::record(
            &mut transaction,
            &Actor::cli(),
            "backup.restore",
            Target::backup(&utc(manifest.created_at)),
            json!({
                "created_at": manifest.created_at,
                "server_version": manifest.server_version,
                "public_url": manifest.public_url,
            }),
        )
        .await?;
        transaction.commit().await?;
        anyhow::Ok(())
    };
    let noted = async {
        let database = open_database(config).await?;
        let noted = note(&database).await;
        database.close().await;
        noted
    }
    .await;
    if let Err(error) = noted {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not record the restore in the restored server"
        );
    }
}

/// Checks the settings for `check-config`: the passphrase, the PostgreSQL
/// programs, and that each destination can be reached and read.
pub async fn check_config(config: &Config) -> anyhow::Result<()> {
    let Some(backups) = &config.backups else {
        println!("backups are off: no destination is set");
        return Ok(());
    };
    for (label, stored) in check_destinations(backups).await? {
        println!("backups will go to {label}, which has {stored}");
    }
    check_programs(config).await
}

/// Checks the passphrase and that each destination can be read, and returns
/// how many backups each has.
pub async fn check_destinations(backups: &BackupsConfig) -> anyhow::Result<Vec<(String, usize)>> {
    read_passphrase(&backups.passphrase_file)?;
    let mut destinations = Vec::new();
    for (label, destination) in destination::all(backups) {
        let stored = destination?.list().await?;
        destinations.push((label, stored.len()));
    }
    Ok(destinations)
}

/// Checks the programs that back up PostgreSQL, if the server uses it.
pub async fn check_programs(config: &Config) -> anyhow::Result<()> {
    let url = config.database_url();
    if db::sqlite_path(&url)?.is_none() {
        let postgres = Postgres::connect(&url, config.database.postgres_bin_dir.clone()).await?;
        for program in ["pg_dump", "pg_restore", "psql"] {
            postgres.check_program(program)?;
        }
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    format_bytes(i64::try_from(bytes).unwrap_or(i64::MAX))
}
