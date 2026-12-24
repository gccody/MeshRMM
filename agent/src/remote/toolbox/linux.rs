use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context;
use meshrmm_protocol::{
    FileDeliveryDestination, FileDeliveryRequest, ScriptLanguage, ScriptRunReport,
    ScriptRunRequest, ScriptRunStatus,
};

use super::{Output, decode_output, download, failed, script_file, unique_name, valid_id};
use crate::remote::config::{Config, ExecutionMode};

/// How long output readers may outlast the script. Programs the script
/// started in the background can hold its output open indefinitely.
const OUTPUT_DRAIN: Duration = Duration::from_secs(2);
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Where files go for everyone, or when nobody is signed in, as on a server.
const SHARED_FOLDER: &str = "/srv";

/// The user signed in on the console, for an Agent running as root.
struct User {
    uid: u32,
    gid: u32,
    name: String,
    home: PathBuf,
    groups: Vec<libc::gid_t>,
}

/// A new folder holding one run's script, readable only by the account
/// the script runs as, and removed with it.
struct ScriptDirectory(PathBuf);

impl ScriptDirectory {
    /// Makes the folder with the script in it. The folder is given to `user`
    /// last, and nothing is written through its path afterwards: they could
    /// have put anything there by then.
    fn create(
        run: &ScriptRunRequest,
        variables: &[(String, String)],
        user: Option<&User>,
    ) -> anyhow::Result<(Self, PathBuf)> {
        // In the shared temporary folder, the sticky bit keeps others from
        // replacing the root-created folder before it is given to the user.
        // Root's own scripts use the Agent's private folder.
        let parent = match user {
            Some(_) => PathBuf::from("/tmp"),
            None if running_as_root() => crate::installer::config_directory()?.join("scripts"),
            None => std::env::temp_dir(),
        };
        std::fs::create_dir_all(&parent)?;
        let path = parent.join(format!("meshrmm-script-{}", run.run_id));
        // A folder that already exists could be anyone's.
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        let directory = Self(path);
        let script = directory.write(run, variables, user)?;
        if let Some(user) = user {
            std::os::unix::fs::chown(&directory.0, Some(user.uid), Some(user.gid))?;
        }
        Ok((directory, script))
    }

    /// Writes the script. The folder is new and private, so the file
    /// cannot already exist. It starts with lines that export `variables`,
    /// so they reach the script however it is started (`sudo` drops a
    /// process's environment).
    fn write(
        &self,
        run: &ScriptRunRequest,
        variables: &[(String, String)],
        user: Option<&User>,
    ) -> anyhow::Result<PathBuf> {
        let (name, script) = script_file(run.language, &run.body);
        let folder = crate::script_fields::agent_folder();
        let mut contents = crate::script_fields::shell_exports(
            variables,
            folder.as_deref().and_then(std::path::Path::to_str),
        )
        .into_bytes();
        contents.extend_from_slice(&script);
        let path = self.0.join(name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.write_all(&contents)?;
        if let Some(user) = user {
            std::os::unix::fs::fchown(&file, Some(user.uid), Some(user.gid))?;
        }
        Ok(path)
    }
}

impl Drop for ScriptDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn runs(language: ScriptLanguage) -> bool {
    language == ScriptLanguage::Shell
}

fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn signed_in_user(mode: ExecutionMode) -> Option<User> {
    // A console Agent already runs as the user.
    if mode == ExecutionMode::Console || !running_as_root() {
        return None;
    }
    account(crate::remote::linux::session_close::console_user()?)
}

/// The user with this ID, while they are signed in to a desktop.
fn user_with_id(mode: ExecutionMode, id: &str) -> Option<User> {
    if mode == ExecutionMode::Console || !running_as_root() {
        return None;
    }
    crate::remote::support::get()?
        .signed_in(id)
        .then(|| account(id.parse().ok()?))
        .flatten()
}

fn account(uid: u32) -> Option<User> {
    // SAFETY: getpwuid returns static storage or null.
    let entry = unsafe { libc::getpwuid(uid).as_ref() }?;
    // SAFETY: a password entry's name and home are NUL-terminated.
    let text = |field| {
        unsafe { std::ffi::CStr::from_ptr(field) }
            .to_string_lossy()
            .into_owned()
    };
    let name = text(entry.pw_name);
    let gid = entry.pw_gid;
    let home = PathBuf::from(text(entry.pw_dir));
    let mut groups = vec![0 as libc::gid_t; 256];
    let mut count = groups.len() as libc::c_int;
    let c_name = std::ffi::CString::new(name.clone()).ok()?;
    // SAFETY: the list holds `count` entries.
    if unsafe { libc::getgrouplist(c_name.as_ptr(), gid, groups.as_mut_ptr(), &mut count) } < 0 {
        count = 0;
    }
    groups.truncate(count.max(0) as usize);
    if groups.is_empty() {
        groups.push(gid);
    }
    Some(User {
        uid,
        gid,
        name,
        home,
        groups,
    })
}

fn user_name(uid: u32) -> String {
    // SAFETY: getpwuid returns static storage or null.
    let entry = unsafe { libc::getpwuid(uid) };
    // SAFETY: a non-null entry has a NUL-terminated name.
    unsafe { entry.as_ref() }
        .map(|entry| {
            unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| format!("user {uid}"))
}

pub(super) fn own_account() -> String {
    // SAFETY: geteuid has no preconditions.
    user_name(unsafe { libc::geteuid() })
}

/// A command that runs as `user`, with their groups and the environment of
/// their login session.
fn as_user(user: &User, program: &str) -> Command {
    let mut command = Command::new(program);
    let runtime = format!("/run/user/{}", user.uid);
    command
        .env_clear()
        .env("HOME", &user.home)
        .env("USER", &user.name)
        .env("LOGNAME", &user.name)
        .env("PATH", PATH)
        .env(
            "LANG",
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_owned()),
        )
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .env("XDG_RUNTIME_DIR", runtime);
    let (uid, gid, groups) = (user.uid, user.gid, user.groups.clone());
    // SAFETY: the closure neither allocates nor takes locks; it makes only
    // async-signal-safe system calls.
    unsafe {
        command.pre_exec(move || {
            if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

/// bash, which every distribution has, or the POSIX shell.
fn shell() -> &'static str {
    if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    }
}

pub(super) fn execute_script(
    mode: ExecutionMode,
    run: &ScriptRunRequest,
    variables: &[(String, String)],
) -> ScriptRunReport {
    let user =
        match super::shared::run_as(run, || signed_in_user(mode), |id| user_with_id(mode, id)) {
            Ok(user) => user,
            Err(report) => return report,
        };
    let ran_as = user
        .as_ref()
        .map_or_else(own_account, |user| user.name.clone());
    if !valid_id(&run.run_id) {
        return failed(ran_as, "The run has an invalid ID.");
    }
    // Removed once the script has run.
    let (_directory, script) = match ScriptDirectory::create(run, variables, user.as_ref()) {
        Ok(created) => created,
        Err(error) => {
            return failed(ran_as, format!("Could not prepare the script: {error:#}"));
        }
    };
    let (mut command, working_directory) = match &user {
        Some(user) => (as_user(user, shell()), user.home.clone()),
        None => {
            let mut command = Command::new(shell());
            // systemd starts services without HOME.
            if running_as_root() && std::env::var_os("HOME").is_none() {
                command.env("HOME", "/root");
            }
            (command, PathBuf::from("/"))
        }
    };
    command
        .arg(&script)
        .current_dir(working_directory)
        .env("PATH", PATH)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    match execute(command, run) {
        Ok((status, exit_code, stdout, stderr, truncated)) => ScriptRunReport {
            status,
            ran_as,
            exit_code,
            stdout,
            stderr,
            output_truncated: truncated,
            error: (status == ScriptRunStatus::TimedOut).then(|| {
                format!(
                    "The script was stopped after {} seconds.",
                    run.timeout_seconds
                )
            }),
        },
        Err(error) => failed(ran_as, format!("Could not run the script: {error:#}")),
    }
}

type Outcome = (ScriptRunStatus, Option<i32>, String, String, bool);

fn execute(mut command: Command, run: &ScriptRunRequest) -> anyhow::Result<Outcome> {
    let mut child = command.spawn().context("could not start the shell")?;
    let stdout = Arc::new(Mutex::new(Output::default()));
    let stderr = Arc::new(Mutex::new(Output::default()));
    let (drained_tx, drained) = mpsc::channel();
    for (pipe, output) in [
        (
            child
                .stdout
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
            &stdout,
        ),
        (
            child
                .stderr
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
            &stderr,
        ),
    ] {
        let Some(mut pipe) = pipe else { continue };
        let output = Arc::clone(output);
        let drained_tx = drained_tx.clone();
        std::thread::spawn(move || {
            let mut chunk = [0; 16 * 1024];
            while let Ok(read) = pipe.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(&chunk[..read]);
            }
            let _ = drained_tx.send(());
        });
    }
    drop(drained_tx);
    let deadline = Instant::now() + Duration::from_secs(run.timeout_seconds.into());
    let pid = child.id() as libc::pid_t;
    let (status, exit_code) = loop {
        if let Some(exit) = child.try_wait()? {
            break (ScriptRunStatus::Completed, exit.code());
        }
        if Instant::now() >= deadline {
            // SAFETY: the script leads its own process group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let _ = child.wait();
            break (ScriptRunStatus::TimedOut, None);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Background programs the script left behind can keep its output open.
    for _ in 0..2 {
        if drained.recv_timeout(OUTPUT_DRAIN).is_err() {
            break;
        }
    }
    let take = |output: &Arc<Mutex<Output>>| {
        let output = std::mem::take(&mut *output.lock().unwrap_or_else(|e| e.into_inner()));
        let text = decode_output(&output.bytes, |bytes| {
            String::from_utf8_lossy(bytes).into_owned()
        });
        (text, output.truncated)
    };
    let (stdout, stdout_truncated) = take(&stdout);
    let (stderr, stderr_truncated) = take(&stderr);
    Ok((
        status,
        exit_code,
        stdout,
        stderr,
        stdout_truncated || stderr_truncated,
    ))
}

/// Where downloads wait to be saved: a folder only the Agent's account can read.
pub(super) fn staging_folder(mode: ExecutionMode) -> anyhow::Result<PathBuf> {
    let folder = if mode == ExecutionMode::Console {
        std::env::temp_dir().join("meshrmm-deliveries")
    } else {
        crate::installer::config_directory()?.join("deliveries")
    };
    std::fs::create_dir_all(&folder)?;
    Ok(folder)
}

pub(super) fn save_delivery(
    config: &Config,
    mode: ExecutionMode,
    delivery: &FileDeliveryRequest,
) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        valid_id(&delivery.delivery_id),
        "the delivery has an invalid ID"
    );
    anyhow::ensure!(
        meshrmm_protocol::valid_file_name(&delivery.file_name),
        "the file name is not one the dashboard allows"
    );
    let staged = download(config, mode, delivery)?;
    let user = signed_in_user(mode);
    let documents = match (&user, delivery.destination) {
        (Some(user), FileDeliveryDestination::User) => user.home.join("Documents"),
        (None, FileDeliveryDestination::User) if !running_as_root() => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join("Documents")
        }
        _ => PathBuf::from(SHARED_FOLDER),
    };
    let folder = documents.join(meshrmm_file_transfer::TRANSFER_FOLDER);
    match &user {
        // Written as the user, so a link they control cannot redirect a
        // root write.
        Some(user) if delivery.destination == FileDeliveryDestination::User => {
            let status = as_user(user, "mkdir")
                .arg("-p")
                .arg(&folder)
                .status()
                .context("could not create the transfer folder")?;
            anyhow::ensure!(status.success(), "could not create {}", folder.display());
            let path = free_path(&folder, &delivery.file_name)?;
            let mut writer = as_user(user, "/bin/sh")
                .args(["-c", "set -C && cat > \"$1\"", "sh"])
                .arg(&path)
                .stdin(Stdio::piped())
                .spawn()
                .context("could not save the file as the signed-in user")?;
            let mut source = std::fs::File::open(&staged.0)?;
            let copied = std::io::copy(&mut source, writer.stdin.as_mut().context("no input")?);
            drop(writer.stdin.take());
            let status = writer.wait()?;
            anyhow::ensure!(
                copied.is_ok() && status.success(),
                "could not write {}",
                path.display()
            );
            Ok(path)
        }
        _ => {
            std::fs::create_dir_all(&folder)
                .with_context(|| format!("could not create {}", folder.display()))?;
            // Only root can create folders in /srv, so nobody can replace
            // one this account owns there.
            let metadata = std::fs::symlink_metadata(&folder)?;
            // SAFETY: geteuid has no preconditions.
            let owner = unsafe { libc::geteuid() };
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink() && metadata.uid() == owner,
                "{} is not a plain folder",
                folder.display()
            );
            let path = free_path(&folder, &delivery.file_name)?;
            let mut destination = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .with_context(|| format!("could not create {}", path.display()))?;
            let mut source = std::fs::File::open(&staged.0)?;
            if let Err(error) = std::io::copy(&mut source, &mut destination) {
                let _ = std::fs::remove_file(&path);
                return Err(error).with_context(|| format!("could not write {}", path.display()));
            }
            Ok(path)
        }
    }
}

fn free_path(folder: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let name = unique_name(name, |candidate| {
        std::fs::symlink_metadata(folder.join(candidate)).is_ok()
    })
    .context("the transfer folder already has too many files with this name")?;
    Ok(folder.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As root it is another user's: run the tests as root for that part.
    #[test]
    fn a_script_is_written_before_its_folder_is_given_away() {
        // SAFETY: both have no preconditions.
        let (own, group) = unsafe { (libc::geteuid(), libc::getegid()) };
        let (uid, gid) = if own == 0 {
            (65534, 65534)
        } else {
            (own, group)
        };
        let user = User {
            uid,
            gid,
            name: "someone".into(),
            home: "/".into(),
            groups: vec![gid],
        };
        let run = ScriptRunRequest {
            run_id: uuid::Uuid::new_v4().simple().to_string(),
            language: ScriptLanguage::Shell,
            body: "echo hello".into(),
            run_as: meshrmm_protocol::RunAs::User,
            timeout_seconds: 30,
            fields: Vec::new(),
            parameters: Vec::new(),
            device: None,
            self_service: None,
        };
        let (directory, script) = ScriptDirectory::create(&run, &[], Some(&user)).unwrap();
        let folder = directory.0.clone();
        assert!(
            std::fs::read_to_string(&script)
                .unwrap()
                .contains("echo hello")
        );
        for (path, mode) in [(&folder, 0o700), (&script, 0o600)] {
            let metadata = std::fs::symlink_metadata(path).unwrap();
            assert_eq!((metadata.uid(), metadata.gid()), (uid, gid));
            assert_eq!(metadata.mode() & 0o777, mode);
        }
        // Nor does it take over a folder that is there already.
        assert!(ScriptDirectory::create(&run, &[], Some(&user)).is_err());
        drop(directory);
        assert!(!folder.exists());
    }
}
