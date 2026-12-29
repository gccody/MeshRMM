//! The database's part of a backup: a snapshot taken while the server runs
//! and, for PostgreSQL, restoring it. SQLite's is a copy `VACUUM INTO`
//! makes, and PostgreSQL's what `pg_dump` writes; both are consistent as of
//! the moment they start.
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    str::FromStr,
};

use anyhow::{Context, bail};
use sqlx::{
    ConnectOptions, Connection, PgConnection,
    sqlite::{SqliteConnectOptions, SqliteConnection},
};
use url::Url;

use super::archive::{SpaceGuard, ensure_space};
use crate::{db, storage::create_private};

/// Copies the SQLite database at `url` to `into`, a new file. Writes to the
/// database go on meanwhile.
pub async fn snapshot_sqlite(url: &str, into: &Path) -> anyhow::Result<()> {
    let path = db::sqlite_path(url)?.context("the database isn't SQLite")?;
    if !path.exists() {
        bail!("there is no database at {}", path.display());
    }
    let mut connection = SqliteConnectOptions::from_str(url)
        .context("invalid SQLite database URL")?
        .create_if_missing(false)
        .busy_timeout(db::ACQUIRE_TIMEOUT)
        .connect()
        .await
        .context("could not open the database")?;
    let copied = copy_sqlite(&mut connection, into).await;
    let _ = connection.close().await;
    copied
}

async fn copy_sqlite(connection: &mut SqliteConnection, into: &Path) -> anyhow::Result<()> {
    let (pages, unused, page_size): (i64, i64, i64) = sqlx::query_as(
        "SELECT page_count, freelist_count, page_size \
         FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
    )
    .fetch_one(&mut *connection)
    .await
    .context("could not read the database's size")?;
    let size = u64::try_from((pages - unused).max(0) * page_size).unwrap_or(0);
    let parent = into.parent().context("the snapshot has no directory")?;
    // The copy shares the running database's disk, which must not fill up.
    ensure_space(parent, size)?;
    sqlx::query("VACUUM INTO ?")
        .bind(into.to_str().context("the data directory isn't UTF-8")?)
        .execute(connection)
        .await
        .context("could not copy the database")?;
    Ok(())
}

/// Checks a SQLite file from end to end.
pub async fn check_sqlite(path: &Path) -> anyhow::Result<()> {
    let mut connection = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await
        .context("the backup's database can't be opened")?;
    let result: Result<(String,), _> = sqlx::query_as("PRAGMA integrity_check(1)")
        .fetch_one(&mut connection)
        .await;
    let _ = connection.close().await;
    match result {
        Ok((result,)) if result == "ok" => Ok(()),
        Ok((result,)) => bail!("the backup's database is corrupt: {result}"),
        Err(error) => Err(error).context("the backup's database can't be read"),
    }
}

/// PostgreSQL's client programs and how they reach the server's database.
pub struct Postgres {
    bin_dir: Option<PathBuf>,
    url: String,
    /// The settings the programs read from the environment, which keeps the
    /// password off their command lines.
    environment: Vec<(&'static str, OsString)>,
    /// The PostgreSQL server's major version.
    pub version: u32,
}

impl Postgres {
    pub async fn connect(url: &str, bin_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut connection = PgConnection::connect(url)
            .await
            .context("could not connect to PostgreSQL")?;
        let version: Result<(String,), _> = sqlx::query_as("SHOW server_version_num")
            .fetch_one(&mut connection)
            .await;
        let _ = connection.close().await;
        let version: u32 = version
            .context("could not read PostgreSQL's version")?
            .0
            .parse()
            .context("could not read PostgreSQL's version")?;
        Ok(Self {
            bin_dir,
            url: url.to_owned(),
            environment: environment(url)?,
            version: version / 10_000,
        })
    }

    /// Only for reading a dump of a PostgreSQL `version` database.
    pub fn offline(bin_dir: Option<PathBuf>, version: u32) -> Self {
        Self {
            bin_dir,
            url: String::new(),
            environment: Vec::new(),
            version,
        }
    }

    /// Checks that `program` is installed and new enough for the server:
    /// `pg_dump` refuses a newer server than itself.
    pub fn check_program(&self, program: &str) -> anyhow::Result<()> {
        let output = self
            .command(program)
            .arg("--version")
            .output()
            .map_err(|error| self.not_run(program, &error))?;
        let text = String::from_utf8_lossy(&output.stdout);
        let version = major_version(&text).with_context(|| {
            format!(
                "could not tell {program}'s version from {:?}{}",
                text.trim(),
                String::from_utf8_lossy(&output.stderr).trim_end()
            )
        })?;
        if version < self.version {
            bail!(
                "{program} is version {version}, too old for this PostgreSQL {server} server; install PostgreSQL {server}'s client programs, and set database.postgres_bin_dir if they aren't first on PATH",
                server = self.version
            );
        }
        Ok(())
    }

    fn not_run(&self, program: &str, error: &io::Error) -> anyhow::Error {
        if error.kind() == io::ErrorKind::NotFound {
            let place = match &self.bin_dir {
                Some(dir) => format!("in database.postgres_bin_dir ({})", dir.display()),
                None => "on PATH".to_owned(),
            };
            anyhow::anyhow!(
                "{program} isn't {place}; install PostgreSQL's client programs, version {} or newer, or set database.postgres_bin_dir to where they are",
                self.version
            )
        } else {
            anyhow::anyhow!("could not run {program}: {error}")
        }
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(match &self.bin_dir {
            Some(dir) => dir.join(program),
            None => PathBuf::from(program),
        });
        command.envs(self.environment.iter().map(|(name, value)| (name, value)));
        command.stdin(Stdio::null());
        command
    }

    /// Dumps the database to `into`, a new file, with `pg_dump`.
    pub fn dump(&self, into: &Path) -> anyhow::Result<()> {
        self.check_program("pg_dump")?;
        let errors = Errors::of("pg_dump", into)?;
        let mut child = self
            .command("pg_dump")
            .args([
                "--format=custom",
                "--no-password",
                "--lock-wait-timeout=60s",
            ])
            .stdout(Stdio::piped())
            .stderr(errors.writer()?)
            .spawn()
            .map_err(|error| self.not_run("pg_dump", &error))?;
        let written = (|| {
            let mut output = child.stdout.take().expect("the output is piped");
            // Through the server, so that a dump stops before it fills the
            // disk.
            let mut file = SpaceGuard::new(create_private(into)?, into)?;
            io::copy(&mut output, &mut file)?;
            file.into_inner().sync_all()
        })();
        if let Err(error) = written {
            stop(&mut child);
            return Err(error).context("could not write the database's dump");
        }
        errors.check("pg_dump", child.wait())
    }

    /// Checks that `archive` is a whole dump this `pg_restore` can read.
    pub fn check_dump(&self, archive: &Path) -> anyhow::Result<()> {
        self.check_program("pg_restore")?;
        self.check_program("psql")?;
        let errors = Errors::of("pg_restore", archive)?;
        let status = self
            .command("pg_restore")
            // Writes the whole script to nowhere, reading all of the dump.
            .args(["--file=/dev/null"])
            .arg(archive)
            .stdout(Stdio::null())
            .stderr(errors.writer()?)
            .status();
        errors.check("pg_restore", status)
    }

    /// Whether the database has any tables.
    pub async fn has_tables(&self) -> anyhow::Result<bool> {
        let mut connection = PgConnection::connect(&self.url)
            .await
            .context("could not connect to PostgreSQL")?;
        let found: Result<(bool,), _> = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM pg_tables WHERE schemaname = current_schema())",
        )
        .fetch_one(&mut connection)
        .await;
        let _ = connection.close().await;
        Ok(found.context("could not look into the database")?.0)
    }

    /// Restores a dump in one transaction, which drops the database's tables
    /// first when `replace` is set: either all of it happens or none.
    pub fn restore(&self, archive: &Path, replace: bool) -> anyhow::Result<()> {
        let restore_errors = Errors::of("pg_restore", archive)?;
        let load_errors = Errors::of("psql", archive)?;
        let mut load = self
            .command("psql")
            .args([
                "--no-psqlrc",
                "--no-password",
                "--quiet",
                "--set=ON_ERROR_STOP=1",
                "--file=-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(load_errors.writer()?)
            .spawn()
            .map_err(|error| self.not_run("psql", &error))?;
        let mut restore = match self
            .command("pg_restore")
            .args(["--no-owner", "--no-privileges", "--file=-"])
            .arg(archive)
            .stdout(Stdio::piped())
            .stderr(restore_errors.writer()?)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                stop(&mut load);
                return Err(self.not_run("pg_restore", &error));
            }
        };
        let mut script = load.stdin.take().expect("the input is piped");
        let mut statements = BufReader::new(restore.stdout.take().expect("the output is piped"));
        let piped = (|| {
            script.write_all(b"BEGIN;\n")?;
            if replace {
                script.write_all(DROP_TABLES.as_bytes())?;
            }
            copy_script(&mut statements, &mut script, self.version)
        })();
        drop(statements);
        let restored = if piped.is_err() {
            stop(&mut restore);
            Ok(())
        } else {
            restore_errors.check("pg_restore", restore.wait())
        };
        // Ending the script without its COMMIT, whatever went wrong, makes
        // PostgreSQL undo it.
        let committed = if restored.is_ok() && piped.is_ok() {
            script.write_all(b"\nCOMMIT;\n")
        } else {
            Ok(())
        };
        drop(script);
        let loaded = load_errors.check("psql", load.wait());
        restored?;
        // psql stopping is why writing to it failed, so what it said is first.
        loaded?;
        piped
            .and(committed)
            .context("could not send the dump to psql")
    }
}

/// Drops what the server's migrations made, and nothing outside its schema.
const DROP_TABLES: &str = "DO $drop$
DECLARE
  name text;
BEGIN
  FOR name IN SELECT tablename FROM pg_tables WHERE schemaname = current_schema() LOOP
    EXECUTE format('DROP TABLE %I.%I CASCADE', current_schema(), name);
  END LOOP;
END
$drop$;
";

/// Copies `pg_restore`'s script for a PostgreSQL `version` server. Since
/// version 17, `pg_restore` opens it with a setting that older servers don't
/// have, and psql is to stop at any error.
fn copy_script(from: &mut impl BufRead, to: &mut impl Write, version: u32) -> io::Result<()> {
    if version < 17 {
        let mut line = Vec::new();
        // The settings come first, up to the search path.
        while !line.starts_with(b"SELECT ") {
            line.clear();
            if from.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !line.starts_with(b"SET transaction_timeout ") {
                to.write_all(&line)?;
            }
        }
    }
    io::copy(from, to).map(|_| ())
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// A program's error output, kept in a file so that it can't fill a pipe
/// nobody reads.
struct Errors(PathBuf);

impl Errors {
    /// `program`'s, in a file beside `path`.
    fn of(program: &str, path: &Path) -> anyhow::Result<Self> {
        let path = path.with_file_name(format!("{program}.stderr"));
        create_private(&path).with_context(|| format!("could not create {}", path.display()))?;
        Ok(Self(path))
    }

    fn writer(&self) -> anyhow::Result<File> {
        fs::OpenOptions::new()
            .append(true)
            .open(&self.0)
            .with_context(|| format!("could not open {}", self.0.display()))
    }

    fn check(
        &self,
        program: &str,
        status: io::Result<std::process::ExitStatus>,
    ) -> anyhow::Result<()> {
        let status = status.with_context(|| format!("could not run {program}"))?;
        if status.success() {
            return Ok(());
        }
        let mut text = Vec::new();
        if let Ok(file) = File::open(&self.0) {
            let _ = file.take(16 * 1024).read_to_end(&mut text);
        }
        let text = String::from_utf8_lossy(&text);
        // The first lines say what happened; the rest is usually its context.
        let said: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(5)
            .collect();
        if said.is_empty() {
            bail!("{program} failed ({status})");
        }
        bail!("{program} failed: {}", said.join(" "));
    }
}

impl Drop for Errors {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `17` of `pg_dump (PostgreSQL) 17.2 (Debian 17.2-1.pgdg120+1)`.
fn major_version(text: &str) -> Option<u32> {
    let version = text.split_once("(PostgreSQL)")?.1.trim_start();
    let digits = version.find(|c: char| !c.is_ascii_digit());
    version[..digits.unwrap_or(version.len())].parse().ok()
}

/// The database URL as the environment variables libpq reads. The server's
/// own driver ignores options it doesn't know, which libpq refuses in a URL.
fn environment(url: &str) -> anyhow::Result<Vec<(&'static str, OsString)>> {
    let url = Url::parse(url).context("invalid PostgreSQL URL")?;
    let decode = |text: &str| {
        percent_encoding::percent_decode_str(text)
            .decode_utf8()
            .map(std::borrow::Cow::into_owned)
            .context("the PostgreSQL URL isn't UTF-8")
    };
    let mut values: Vec<(&'static str, String)> = Vec::new();
    if let Some(host) = url.host_str().filter(|host| !host.is_empty()) {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        values.push(("PGHOST", decode(host)?));
    }
    if let Some(port) = url.port() {
        values.push(("PGPORT", port.to_string()));
    }
    if !url.username().is_empty() {
        values.push(("PGUSER", decode(url.username())?));
    }
    if let Some(password) = url.password() {
        values.push(("PGPASSWORD", decode(password)?));
    }
    let database = url.path().trim_start_matches('/');
    if !database.is_empty() {
        values.push(("PGDATABASE", decode(database)?));
    }
    for (key, value) in url.query_pairs() {
        let name = match key.as_ref() {
            "host" => "PGHOST",
            "hostaddr" => "PGHOSTADDR",
            "port" => "PGPORT",
            "user" => "PGUSER",
            "password" => "PGPASSWORD",
            "dbname" => "PGDATABASE",
            "sslmode" | "ssl-mode" => "PGSSLMODE",
            "sslrootcert" | "ssl-root-cert" | "ssl-ca" => "PGSSLROOTCERT",
            "sslcert" | "ssl-cert" => "PGSSLCERT",
            "sslkey" | "ssl-key" => "PGSSLKEY",
            "options" => "PGOPTIONS",
            _ => continue,
        };
        values.retain(|(known, _)| *known != name);
        values.push((name, value.into_owned()));
    }
    let has = |name: &str| values.iter().any(|(known, _)| *known == name);
    let verifies = values
        .iter()
        .any(|(name, mode)| *name == "PGSSLMODE" && mode.starts_with("verify"));
    if verifies && !has("PGSSLROOTCERT") {
        // The server's driver trusts the system's roots by default; libpq
        // has to be told to.
        let bundle = "/etc/ssl/certs/ca-certificates.crt";
        let roots = if Path::new(bundle).exists() {
            bundle
        } else {
            "system"
        };
        values.push(("PGSSLROOTCERT", roots.to_owned()));
    }
    Ok(values
        .into_iter()
        .map(|(name, value)| (name, OsString::from(value)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(url: &str) -> Vec<(&'static str, String)> {
        environment(url)
            .unwrap()
            .into_iter()
            .map(|(name, value)| (name, value.into_string().unwrap()))
            .collect()
    }

    #[test]
    fn a_url_becomes_libpqs_environment() {
        assert_eq!(
            variables(
                "postgres://mesh:p%40ss%2Fword@db.internal:5433/mesh%20rmm?sslmode=require&statement-cache-capacity=10"
            ),
            [
                ("PGHOST", "db.internal".into()),
                ("PGPORT", "5433".into()),
                ("PGUSER", "mesh".into()),
                ("PGPASSWORD", "p@ss/word".into()),
                ("PGDATABASE", "mesh rmm".into()),
                ("PGSSLMODE", "require".into()),
            ]
        );
        assert_eq!(
            variables("postgres:///meshrmm?host=/run/postgresql&user=mesh"),
            [
                ("PGDATABASE", "meshrmm".into()),
                ("PGHOST", "/run/postgresql".into()),
                ("PGUSER", "mesh".to_owned()),
            ]
        );
        assert_eq!(
            variables("postgres://%2Frun%2Fpostgresql/meshrmm")[0],
            ("PGHOST", "/run/postgresql".into())
        );
        assert_eq!(
            variables("postgres://[::1]/meshrmm")[0],
            ("PGHOST", "::1".into())
        );
        let verified = variables("postgres://db/x?sslmode=verify-full&sslrootcert=/ca.pem");
        assert!(verified.contains(&("PGSSLROOTCERT", "/ca.pem".into())));
        let verified = variables("postgres://db/x?sslmode=verify-full");
        assert!(verified.iter().any(|(name, _)| *name == "PGSSLROOTCERT"));
    }

    #[test]
    fn versions_are_read_from_what_the_programs_print() {
        for (text, version) in [
            ("pg_dump (PostgreSQL) 17.2 (Debian 17.2-1.pgdg120+1)\n", 17),
            ("pg_dump (PostgreSQL) 18beta1", 18),
            ("psql (PostgreSQL) 9.6.24", 9),
        ] {
            assert_eq!(major_version(text), Some(version));
        }
        assert_eq!(major_version("something else"), None);
    }

    #[cfg(unix)]
    fn postgres(bin_dir: &Path) -> Postgres {
        Postgres {
            bin_dir: Some(bin_dir.to_owned()),
            url: String::new(),
            environment: Vec::new(),
            version: 17,
        }
    }

    #[cfg(unix)]
    fn program(dir: &Path, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_or_older_pg_dump_is_explained() {
        let dir = tempfile::tempdir().unwrap();
        let postgres = postgres(dir.path());
        let into = dir.path().join("dump");
        let error = postgres.dump(&into).unwrap_err().to_string();
        assert!(
            error.starts_with("pg_dump isn't in database.postgres_bin_dir")
                && error.contains("version 17 or newer"),
            "{error}"
        );
        program(dir.path(), "pg_dump", "echo 'pg_dump (PostgreSQL) 16.4'");
        let error = postgres.dump(&into).unwrap_err().to_string();
        assert!(
            error.starts_with("pg_dump is version 16, too old for this PostgreSQL 17 server"),
            "{error}"
        );
        assert!(!into.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_dump_says_what_pg_dump_said() {
        let dir = tempfile::tempdir().unwrap();
        program(
            dir.path(),
            "pg_dump",
            "if [ \"$1\" = --version ]; then echo 'pg_dump (PostgreSQL) 17.1'; exit; fi\n\
             echo half; echo 'pg_dump: error: the connection was lost' >&2; exit 1",
        );
        let error = postgres(dir.path())
            .dump(&dir.path().join("dump"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "pg_dump failed: pg_dump: error: the connection was lost"
        );
    }

    #[test]
    fn an_older_server_is_spared_a_setting_it_does_not_have() {
        let script = "--\nSET lock_timeout = 0;\nSET transaction_timeout = 0;\nSELECT pg_catalog.set_config('search_path', '', false);\nCOPY a (b) FROM stdin;\nSET transaction_timeout = 0;\n\\.\n";
        let copied = |version| {
            let mut copy = Vec::new();
            copy_script(&mut script.as_bytes(), &mut copy, version).unwrap();
            String::from_utf8(copy).unwrap()
        };
        assert_eq!(copied(17), script);
        // Only among the settings, not in a table's rows.
        assert_eq!(
            copied(16),
            script.replacen("SET transaction_timeout = 0;\n", "", 1)
        );
    }

    /// A dump that ends early must not be committed: psql's script ends
    /// without its COMMIT.
    #[cfg(unix)]
    #[test]
    fn a_restore_commits_only_a_whole_dump() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("database");
        fs::write(&archive, "dump").unwrap();
        let loaded = dir.path().join("loaded");
        program(dir.path(), "psql", &format!("cat > '{}'", loaded.display()));
        program(dir.path(), "pg_restore", "echo 'CREATE TABLE a ();'");
        postgres(dir.path()).restore(&archive, false).unwrap();
        assert_eq!(
            fs::read_to_string(&loaded).unwrap(),
            "BEGIN;\nCREATE TABLE a ();\n\nCOMMIT;\n"
        );
        postgres(dir.path()).restore(&archive, true).unwrap();
        assert!(
            fs::read_to_string(&loaded)
                .unwrap()
                .starts_with("BEGIN;\nDO $drop$")
        );

        program(
            dir.path(),
            "pg_restore",
            "echo 'CREATE TABLE a ();'; echo 'could not read from input file' >&2; exit 1",
        );
        let error = postgres(dir.path()).restore(&archive, true).unwrap_err();
        assert!(error.to_string().contains("could not read"), "{error}");
        assert!(!fs::read_to_string(&loaded).unwrap().contains("COMMIT"));

        program(dir.path(), "pg_restore", "echo 'CREATE TABLE a ();'");
        program(
            dir.path(),
            "psql",
            "echo 'ERROR: permission denied' >&2; exit 3",
        );
        let error = postgres(dir.path()).restore(&archive, false).unwrap_err();
        assert!(error.to_string().contains("permission denied"), "{error}");
    }
}
