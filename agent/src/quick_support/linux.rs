//! The Linux support program. Its executable is deleted as soon as it runs,
//! and it goes on from `/proc/self/exe`. KWin lends its screen capture and
//! input only to programs a desktop file lists by their path, so on KDE's
//! Wayland session it runs from a copy in its own directory instead, with a
//! desktop file of its own, until it ends.
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{mpsc, watch};

use super::guest::Enrollment;
use super::screen::{Action, Screen, TITLE};
use super::{Invitation, authorization, new_directory_name, parse_invitation, sha256};
use crate::remote::linux::window::{Shown, Spec, View, show};
use crate::running_program;

/// This process's executable, also once its file is deleted.
const RUNNING: &str = "/proc/self/exe";
/// What the administrator approves: takes the installer authorization, a line,
/// and the Agent from standard input, the Agent into a directory only root can
/// enter, and runs it from there if its SHA-256 is $1. The Agent checks that
/// the authorization's is $2. The person's own programs could change any file
/// they own, and what this program sends, between the approval and the start;
/// and every user of the computer can read these arguments meanwhile, so the
/// authorization isn't one.
const INSTALL: &str = r#"# Installs the MeshRMM Agent
PATH=/usr/sbin:/usr/bin:/sbin:/bin
umask 077
work=$(mktemp -d /var/tmp/meshrmm-agent-install.XXXXXX) || exit 1
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
agent="$work/meshrmm-agent"
IFS= read -r authorization || exit 1
cat >"$agent" && chmod 700 "$agent" && sum=$(sha256sum <"$agent") || exit 1
if [ "${sum%% *}" != "$1" ]; then
    echo "The program was changed on its way to the installer" >&2
    exit 1
fi
printf '%s' "$authorization" | "$agent" --install "$2" || exit 1"#;
/// How often the window looks for something new to show.
const POLL: Duration = Duration::from_millis(100);

/// What the website put in this program, if it is a support program.
pub fn invitation() -> anyhow::Result<Option<Invitation>> {
    Ok(
        crate::enrollment::split_appended(&running_program::read()?)?
            .and_then(|(_, payload)| parse_invitation(payload)),
    )
}

pub fn complain(text: &str) {
    eprintln!("{text}");
}

fn kwin_wayland() -> bool {
    crate::remote::linux::capture::wayland_session()
        && std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .any(|desktop| desktop == "KDE")
}

/// Makes the program's directory, and deletes the downloaded file.
pub fn prepare() -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some(),
        "the support program needs a desktop; run it in a terminal on the computer's own screen"
    );
    // Outlives the process with the window, which these signals also reach,
    // to clean up after it. A handler, unlike ignoring them, isn't inherited.
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        extern "C" fn outlive(_: libc::c_int) {}
        // SAFETY: the handler does nothing, so it is safe at any point.
        unsafe { libc::signal(signal, outlive as extern "C" fn(libc::c_int) as usize) };
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|runtime| runtime.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let directory = base.join(new_directory_name());
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .with_context(|| format!("could not create {}", directory.display()))?;
    if let Some(applications) = applications() {
        remove_stale_entries(&applications);
    }
    let downloaded = std::env::current_exe()?;
    if kwin_wayland() {
        let program = directory.join("meshrmm-support");
        write_program(&program, &running_program::read()?)?;
        if let Some(entry) = desktop_entry(&directory) {
            let written = entry
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&entry, desktop_file(&program)));
            if let Err(error) = written {
                complain(&format!("KDE may refuse to show the screen: {error}"));
            }
        }
    }
    if let Err(error) = std::fs::remove_file(&downloaded) {
        complain(&format!(
            "Delete {} yourself: {error}",
            downloaded.display()
        ));
    }
    Ok(directory)
}

fn write_program(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)
        .and_then(|mut file| file.write_all(bytes))
        .with_context(|| format!("could not write {}", path.display()))
}

/// The desktop file that names this program to KWin, which only
/// [`prepare`] writes.
fn desktop_entry(directory: &Path) -> Option<PathBuf> {
    let mut name = directory.file_name()?.to_owned();
    name.push(".desktop");
    Some(applications()?.join(name))
}

/// The folder of the person's own desktop files.
fn applications() -> Option<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME").filter(|data| !data.is_empty()) {
        Some(data) => PathBuf::from(data),
        None => Path::new(&std::env::var_os("HOME")?).join(".local/share"),
    };
    Some(data.join("applications"))
}

/// Removes the desktop files of support programs that were killed, or whose
/// computer lost power, before they could: unlike their directories, which
/// are in memory, they stay. One whose program is still there may be running.
fn remove_stale_entries(applications: &Path) {
    for entry in std::fs::read_dir(applications)
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let ours = name.to_str().is_some_and(|name| {
            name.starts_with(super::DIRECTORY_PREFIX) && name.ends_with(".desktop")
        });
        if !ours {
            continue;
        }
        let gone = std::fs::read_to_string(entry.path()).is_ok_and(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Exec="))
                .is_some_and(|program| !Path::new(program).exists())
        });
        if gone {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn desktop_file(program: &Path) -> String {
    format!(
        "[Desktop Entry]
Type=Application
Name={TITLE}
Exec={}
NoDisplay=true
X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input
",
        program.display()
    )
}

/// Starts this program again, for the process with the window.
pub fn command(directory: &Path) -> anyhow::Result<Command> {
    let copy = directory.join("meshrmm-support");
    let mut command = Command::new(if copy.exists() {
        &copy
    } else {
        Path::new(RUNNING)
    });
    // The graphics drivers would keep what they compile in the person's
    // cache: Mesa and NVIDIA.
    command
        .env("MESA_SHADER_CACHE_DISABLE", "true")
        .env("__GL_SHADER_DISK_CACHE", "0");
    Ok(command)
}

/// Removes everything the program left, but for the files the technician sent
/// to the person.
pub fn clean_up(directory: &Path) {
    if let Some(entry) = desktop_entry(directory) {
        let _ = std::fs::remove_file(entry);
    }
    let cache = directory
        .file_name()
        .and_then(|name| meshrmm_file_transfer::own_cache(name).ok());
    for directory in [Some(directory.to_owned()), cache].into_iter().flatten() {
        match std::fs::remove_dir_all(&directory) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                complain(&format!("Delete {} yourself: {error}", directory.display()));
            }
            _ => {}
        }
    }
}

/// Installs the Agent with the enrollment the person agreed to. The system
/// asks for an administrator's password.
pub fn install(enrollment: &Enrollment) -> anyhow::Result<()> {
    let bytes = running_program::read()?;
    let agent = crate::enrollment::split_appended(&bytes)?.map_or(&bytes[..], |(agent, _)| agent);
    let mut command = Command::new("pkexec");
    command.arg("/bin/sh");
    let output = run_installer(command, agent, &sha256(agent), &authorization(enrollment))
        .context(
            "This computer can't ask for an administrator's password, because pkexec isn't installed",
        )?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    tracing::warn!(status = %output.status, %said, "the Agent was not installed");
    match output.status.code() {
        // pkexec's own exit codes.
        Some(126 | 127) => anyhow::bail!("An administrator's approval was not given"),
        _ => anyhow::bail!(
            "{}",
            said.trim()
                .strip_prefix("Error: ")
                .unwrap_or(said.trim())
                .lines()
                .next()
                .unwrap_or("The installation failed")
        ),
    }
}

/// Runs [`INSTALL`] with `shell`, and gives it `authorization` and `agent`.
fn run_installer(
    mut shell: Command,
    agent: &[u8],
    approved: &str,
    authorization: &str,
) -> std::io::Result<Output> {
    let mut installer = shell
        .args(["-c", INSTALL, "sh", approved])
        .arg(sha256(authorization.as_bytes()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = installer.stdin.take() {
        // Fails when nothing was approved, which the exit code says.
        let _ = writeln!(input, "{authorization}").and_then(|()| input.write_all(agent));
    }
    installer.wait_with_output()
}

/// Shows the window until `screen`'s sender is gone.
pub fn open(
    mut screen: watch::Receiver<Screen>,
    act: mpsc::UnboundedSender<Action>,
) -> anyhow::Result<()> {
    let shown = show(
        Spec {
            title: TITLE.to_owned(),
            size: (460.0, 500.0),
            min_size: (380.0, 320.0),
            resizable: true,
            on_top: false,
            activate: true,
        },
        Box::new(SupportView {
            code: String::new(),
            shown: Screen::default(),
            screen: screen.clone(),
            act,
        }),
    )?;
    std::thread::Builder::new()
        .name("support-window".into())
        .spawn(move || refresh(&shown, &mut screen))?;
    Ok(())
}

/// Draws the window again when there is something new to show, in front of
/// the others when it asks something.
fn refresh(shown: &Shown, screen: &mut watch::Receiver<Screen>) {
    let mut asked = false;
    while let Ok(changed) = screen.has_changed() {
        if changed {
            let question = screen.borrow_and_update().question;
            shown.repaint();
            if question && !asked {
                shown.raise(true);
            }
            asked = question;
        }
        std::thread::sleep(POLL);
    }
}

struct SupportView {
    screen: watch::Receiver<Screen>,
    shown: Screen,
    /// What is in the code field.
    code: String,
    act: mpsc::UnboundedSender<Action>,
}

impl View for SupportView {
    fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        let screen = self.screen.borrow().clone();
        if screen.code != self.shown.code {
            self.code = screen.code.clone().unwrap_or_default();
        }
        self.shown = screen;
        let screen = &self.shown;
        let mut chosen = None;
        egui::Panel::bottom("buttons")
            .resizable(false)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                // One row high, as in the connection approval prompt.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 10.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        for button in screen.buttons.iter().rev() {
                            if ui.button(&button.label).clicked() {
                                chosen = Some(button.action.clone());
                            }
                        }
                    },
                );
                ui.add_space(8.0);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(egui::RichText::new(&screen.heading).heading()).wrap());
                    ui.add_space(8.0);
                    egui::Grid::new("facts").num_columns(2).show(ui, |ui| {
                        for (label, value) in &screen.facts {
                            ui.label(egui::RichText::new(label).weak());
                            ui.add(egui::Label::new(egui::RichText::new(value).strong()).wrap());
                            ui.end_row();
                        }
                    });
                    for paragraph in &screen.paragraphs {
                        ui.add_space(8.0);
                        ui.add(egui::Label::new(paragraph).wrap());
                    }
                    if screen.code.is_some() {
                        ui.add_space(8.0);
                        let field = ui.add(
                            egui::TextEdit::singleline(&mut self.code)
                                .hint_text("123 456 789")
                                .font(egui::TextStyle::Heading),
                        );
                        if field.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter))
                        {
                            chosen = Some(Action::Join(String::new()));
                        }
                    }
                    if let Some(warning) = &screen.warning {
                        ui.add_space(12.0);
                        let color = ui.visuals().warn_fg_color;
                        egui::Frame::new()
                            .stroke(egui::Stroke::new(1.0, color))
                            .corner_radius(4.0)
                            .inner_margin(10.0)
                            .show(ui, |ui| {
                                ui.add(egui::Label::new(warning).wrap());
                            });
                    }
                });
        });
        if let Some(action) = chosen {
            let _ = self.act.send(match action {
                Action::Join(_) => Action::Join(self.code.clone()),
                action => action,
            });
        }
        true
    }

    fn closed(&mut self) {
        let _ = self.act.send(Action::End);
    }
}

#[cfg(test)]
mod tests {
    use super::super::screen;
    use super::*;

    #[test]
    fn only_desktop_files_of_programs_that_are_gone_are_removed() {
        let folder = std::env::temp_dir().join(new_directory_name());
        std::fs::create_dir(&folder).unwrap();
        let running = folder.join("meshrmm-support");
        std::fs::write(&running, "").unwrap();
        let gone = folder.join("gone/meshrmm-support");
        for (name, program) in [
            ("meshrmm-support-1.desktop", &running),
            ("meshrmm-support-2.desktop", &gone),
            ("someones.desktop", &gone),
        ] {
            std::fs::write(folder.join(name), desktop_file(program)).unwrap();
        }
        remove_stale_entries(&folder);
        let left = |name| folder.join(name).exists();
        assert!(left("meshrmm-support-1.desktop"));
        assert!(!left("meshrmm-support-2.desktop"));
        assert!(left("someones.desktop"));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn root_runs_only_the_program_that_was_approved() {
        // Stands in for the Agent.
        let agent = b"#!/bin/sh\necho \"$0 $* $(cat)\" >&2\n";
        let run = |sent: &[u8]| {
            run_installer(Command::new("/bin/sh"), sent, &sha256(agent), "7b7d").unwrap()
        };
        let installed = run(agent);
        let said = String::from_utf8(installed.stderr).unwrap();
        assert!(installed.status.success(), "{said}");
        // The authorization itself is on the input, not among the arguments.
        let given = format!(" --install {} 7b7d\n", sha256(b"7b7d"));
        let program = said.strip_suffix(&given).unwrap();
        assert!(program.starts_with("/var/tmp/meshrmm-agent-install."));
        assert!(!Path::new(program).parent().unwrap().exists());

        let refused = run(b"#!/bin/sh\necho something else >&2\n");
        assert_eq!(refused.status.code(), Some(1));
        assert_eq!(
            String::from_utf8(refused.stderr).unwrap(),
            "The program was changed on its way to the installer\n"
        );
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn the_code_goes_with_the_connect_button() {
        let (_screen, shown) = watch::channel(screen::code("rmm.example.com", "123456789", None));
        let (act, mut actions) = mpsc::unbounded_channel();
        let mut view = SupportView {
            screen: shown,
            shown: Screen::default(),
            code: String::new(),
            act,
        };
        let context = egui::Context::default();
        // The buttons are drawn first, from the right.
        for pressed in [None, Some(egui::Key::Tab), Some(egui::Key::Enter)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(460.0, 500.0),
                )),
                events: pressed.map(key).into_iter().collect(),
                ..Default::default()
            };
            context
                .run_ui(input, |ui| assert!(view.ui(ui)))
                .textures_delta
                .clear();
        }
        assert_eq!(
            actions.try_recv().unwrap(),
            Action::Join("123 456 789".into())
        );
    }
}
