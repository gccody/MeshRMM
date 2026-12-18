//! Which system prompts credential passthrough fills on macOS and Linux,
//! and which of their fields take the username and the password. See
//! docs/credential-passthrough.md.
//!
//! A credential is only ever set on a password field of a prompt the
//! operating system itself shows, never typed at whatever has focus: a
//! chat window or a document could otherwise receive it. The platform code
//! reads the prompt's process and fields through the accessibility API
//! (`macos/prompt.rs`, `linux/prompt.rs`); these rules decide.
#[cfg(any(target_os = "linux", all(unix, test)))]
use std::path::Path;

/// A system prompt that takes a password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptKind {
    /// The macOS login window and lock screen (`loginwindow`).
    #[cfg(any(target_os = "macos", test))]
    LoginWindow,
    /// A macOS authorization dialog, such as "System Settings wants to make
    /// changes" (`SecurityAgent`, `authorizationhost`).
    #[cfg(any(target_os = "macos", test))]
    Authorization,
    /// GNOME Shell: GDM's login screen and GNOME's lock screen.
    #[cfg(any(target_os = "linux", test))]
    GnomeShell,
    /// A polkit authentication agent in a window of its own.
    #[cfg(any(target_os = "linux", test))]
    Polkit,
    /// SDDM's, LightDM's or a greetd greeter's login screen.
    #[cfg(any(target_os = "linux", test))]
    Greeter,
}

impl PromptKind {
    /// Whether the prompt's password field may be in a dialog. GNOME Shell
    /// shows its login and lock screens' prompt outside any dialog, and in
    /// dialogs alike polkit's and those anything in the session may ask it
    /// for: the keyring's, which hands what is typed to the application
    /// that asked, Wi-Fi passwords and encrypted disks' passphrases. Those
    /// can't be told apart, so none of them counts.
    fn in_dialogs(self) -> bool {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::GnomeShell => false,
            _ => true,
        }
    }

    /// Whether the prompt may show on every screen at once, in a window of
    /// each: SDDM's greeter does, and the screen that has the keyboard has
    /// the active window. Its other windows' fields aren't filled.
    fn on_every_screen(self) -> bool {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Greeter => true,
            _ => false,
        }
    }

    /// Whether a text field beside the password takes the username. GNOME
    /// Shell's login screen asks for the name and then the password in the
    /// same place, and only the password is filled.
    fn takes_username(self) -> bool {
        self.in_dialogs()
    }
}

/// The prompt process an executable at `path` runs, if it is one. macOS
/// keeps these on its sealed, read-only system volume, where nothing else
/// can put a program.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_prompt(path: &str) -> Option<PromptKind> {
    const SECURITY: &str = "/System/Library/Frameworks/Security.framework/Versions/A/MachServices";
    match path {
        "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow" => {
            Some(PromptKind::LoginWindow)
        }
        _ => {
            let service = path.strip_prefix(SECURITY)?;
            matches!(
                service,
                "/SecurityAgent.bundle/Contents/MacOS/SecurityAgent"
                    | "/authorizationhost.bundle/Contents/MacOS/authorizationhost"
            )
            .then_some(PromptKind::Authorization)
        }
    }
}

/// The prompt a program named `name` shows, if it is one: a display
/// manager's greeter at the login screen, where the helper runs as the
/// greeter's user, and otherwise a polkit agent or GNOME Shell's lock
/// screen in the signed-in user's desktop.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_prompt(name: &str, login_window: bool) -> Option<PromptKind> {
    if login_window {
        // GDM's greeter is GNOME Shell. gtkgreet and ReGreet are greetd's
        // graphical greeters, which run in a Wayland kiosk such as cage.
        return matches!(
            name,
            "sddm-greeter"
                | "sddm-greeter-qt6"
                | "lightdm-gtk-greeter"
                | "slick-greeter"
                | "gtkgreet"
                | "regreet"
        )
        .then_some(PromptKind::Greeter)
        .or((name == "gnome-shell").then_some(PromptKind::GnomeShell));
    }
    match name {
        "gnome-shell" => Some(PromptKind::GnomeShell),
        "polkit-gnome-authentication-agent-1"
        | "polkit-kde-authentication-agent-1"
        | "polkit-mate-authentication-agent-1" => Some(PromptKind::Polkit),
        _ => None,
    }
}

/// Whether `path` is a program the system installed: an absolute path
/// whose file and every directory above it root owns and nobody else may
/// change, so no user could have put it there or replaced it. `owner`
/// gives a path's owner and mode, without following a last symbolic link.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(crate) fn installed_by_system(
    path: &Path,
    owner: impl Fn(&Path) -> Option<(u32, u32)>,
) -> bool {
    use std::path::Component;
    // Plain: no `.`, `..` or doubled separators.
    if !path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
        || path
            .to_str()
            .is_none_or(|text| text.contains("//") || text.contains("/./"))
    {
        return false;
    }
    path.ancestors().all(|part| {
        // Root-owned, and not writable by the group or others.
        owner(part).is_some_and(|(uid, mode)| uid == 0 && mode & 0o022 == 0)
    })
}

/// A text field of a prompt, as the accessibility API shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Field {
    /// It hides what is typed: a password field.
    pub secure: bool,
    /// It shows, is enabled and takes text.
    pub usable: bool,
    /// The window it is in, as an index the caller chose.
    pub container: usize,
    /// It is in a dialog of the prompt's process.
    pub in_dialog: bool,
    /// Its window is the active one, which has the keyboard.
    pub active: bool,
}

/// The fields a credential goes into, as indexes into the prompt's fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub username: Option<usize>,
    pub password: usize,
}

/// The fields of a `kind` prompt process that take a credential: its only
/// usable password field, and the only usable text field beside it in the
/// same window, if there is one and the prompt takes it. More than one of
/// either is ambiguous, as in a dialog that changes a password, and nothing
/// is filled. A prompt shown on every screen counts only in the active
/// window, when it shows on more than one.
pub(crate) fn choose(kind: PromptKind, fields: &[Field]) -> Result<Chosen, &'static str> {
    let counts = |field: &Field| field.usable && (kind.in_dialogs() || !field.in_dialog);
    let secure: Vec<_> = fields
        .iter()
        .filter(|field| field.secure && counts(field))
        .collect();
    let active_only =
        kind.on_every_screen() && secure.len() > 1 && secure.iter().any(|field| field.active);
    let mut passwords = fields
        .iter()
        .enumerate()
        .filter(|(_, field)| field.secure && counts(field) && (!active_only || field.active));
    let Some((password, field)) = passwords.next() else {
        if fields.iter().any(|field| field.secure && field.usable) {
            return Err(
                "GNOME Shell's password dialogs, polkit's among them, can't be told apart from \
                 those other programs open, so stored credentials fill only its login and lock \
                 screens",
            );
        }
        return Err("No password field shows");
    };
    if passwords.next().is_some() {
        return Err("More than one password field shows");
    }
    if !kind.takes_username() {
        return Ok(Chosen {
            username: None,
            password,
        });
    }
    let mut usernames = fields
        .iter()
        .enumerate()
        .filter(|(_, other)| !other.secure && counts(other) && other.container == field.container);
    let username = usernames.next().map(|(index, _)| index);
    if usernames.next().is_some() {
        return Err("More than one username field shows");
    }
    Ok(Chosen { username, password })
}

/// `username` as a Mac or Linux computer takes it: `.\name`, Windows's
/// way of naming a local account, is `name`, since every account these
/// prompts take is local or named the directory's way.
pub(crate) fn local_username(username: &str) -> &str {
    username.strip_prefix(".\\").unwrap_or(username)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_macos_login_window_and_authorization_dialogs_are_prompts() {
        assert_eq!(
            macos_prompt("/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow"),
            Some(PromptKind::LoginWindow)
        );
        for path in [
            "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent",
            "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/authorizationhost.bundle/Contents/MacOS/authorizationhost",
        ] {
            assert_eq!(
                macos_prompt(path),
                Some(PromptKind::Authorization),
                "{path}"
            );
        }
        for path in [
            "",
            "loginwindow",
            "/Applications/loginwindow.app/Contents/MacOS/loginwindow",
            "/Users/me/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow",
            "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow2",
            "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent.fake",
            "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/authd.xpc/Contents/MacOS/authd",
            "/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal",
        ] {
            assert_eq!(macos_prompt(path), None, "{path}");
        }
    }

    #[test]
    fn linux_prompts_depend_on_the_session() {
        assert_eq!(
            linux_prompt("gnome-shell", true),
            Some(PromptKind::GnomeShell)
        );
        for name in [
            "sddm-greeter",
            "sddm-greeter-qt6",
            "lightdm-gtk-greeter",
            "slick-greeter",
            "gtkgreet",
            "regreet",
        ] {
            assert_eq!(
                linux_prompt(name, true),
                Some(PromptKind::Greeter),
                "{name}"
            );
            assert_eq!(linux_prompt(name, false), None, "{name}");
        }
        assert_eq!(
            linux_prompt("gnome-shell", false),
            Some(PromptKind::GnomeShell)
        );
        for name in [
            "polkit-gnome-authentication-agent-1",
            "polkit-kde-authentication-agent-1",
            "polkit-mate-authentication-agent-1",
        ] {
            assert_eq!(
                linux_prompt(name, false),
                Some(PromptKind::Polkit),
                "{name}"
            );
            // No polkit agent runs at the login screen.
            assert_eq!(linux_prompt(name, true), None, "{name}");
        }
        // Plasma's lock screen is typed into (`screen_locker.rs`).
        assert_eq!(linux_prompt("kscreenlocker_greet", false), None);
        // A greeter isn't in a user's session.
        assert_eq!(linux_prompt("sddm-greeter", false), None);
        for name in [
            "",
            "gedit",
            "gnome-terminal-server",
            "firefox",
            "gjs",
            "gnome-shell-calendar-server",
            "polkitd",
            "pkexec",
        ] {
            assert_eq!(linux_prompt(name, false), None, "{name}");
            assert_eq!(linux_prompt(name, true), None, "{name}");
        }
    }

    // Linux paths: on Windows `/usr/bin/…` isn't absolute, so none would
    // count as installed by the system.
    #[cfg(unix)]
    #[test]
    fn a_prompt_program_must_be_installed_by_the_system() {
        let system = |path: &Path| match path.to_str()? {
            "/" | "/usr" | "/usr/bin" | "/usr/bin/gnome-shell" => Some((0, 0o755)),
            "/usr/local" | "/usr/local/bin" => Some((0, 0o775)),
            "/usr/local/bin/gnome-shell" => Some((0, 0o755)),
            "/home" => Some((0, 0o755)),
            "/home/me" | "/home/me/bin" | "/home/me/bin/gnome-shell" => Some((1000, 0o755)),
            "/tmp" => Some((0, 0o1777)),
            "/tmp/gnome-shell" => Some((0, 0o755)),
            "/usr/bin/writable" => Some((0, 0o757)),
            _ => None,
        };
        assert!(installed_by_system(
            Path::new("/usr/bin/gnome-shell"),
            system
        ));
        for path in [
            // A user's own copy.
            "/home/me/bin/gnome-shell",
            // In a directory others may change.
            "/usr/local/bin/gnome-shell",
            "/tmp/gnome-shell",
            // Others may change the file.
            "/usr/bin/writable",
            // Not there, relative, or not plain.
            "/usr/bin/missing",
            "usr/bin/gnome-shell",
            "/usr/bin/../bin/gnome-shell",
            "/usr/bin/./gnome-shell",
        ] {
            assert!(!installed_by_system(Path::new(path), system), "{path}");
        }
    }

    fn field(secure: bool, usable: bool, container: usize) -> Field {
        Field {
            secure,
            usable,
            container,
            in_dialog: false,
            active: false,
        }
    }

    fn active(field: Field) -> Field {
        Field {
            active: true,
            ..field
        }
    }

    #[test]
    fn a_greeter_on_every_screen_is_filled_in_the_active_window() {
        let greeter = PromptKind::Greeter;
        // SDDM's prompt on two screens: the active window's is filled.
        assert_eq!(
            choose(
                greeter,
                &[
                    field(false, false, 1),
                    field(true, true, 1),
                    field(false, false, 2),
                    active(field(true, true, 2)),
                ]
            ),
            Ok(Chosen {
                username: None,
                password: 3
            })
        );
        // The active window's username field goes with it.
        assert_eq!(
            choose(
                greeter,
                &[
                    field(false, true, 1),
                    field(true, true, 1),
                    active(field(false, true, 2)),
                    active(field(true, true, 2)),
                ]
            ),
            Ok(Chosen {
                username: Some(2),
                password: 3
            })
        );
        // With no window active, or two password fields in the active one,
        // which is meant can't be told.
        assert!(choose(greeter, &[field(true, true, 1), field(true, true, 2)]).is_err());
        assert!(
            choose(
                greeter,
                &[active(field(true, true, 1)), active(field(true, true, 1))]
            )
            .is_err()
        );
        // Other prompts are never on every screen.
        assert!(
            choose(
                PromptKind::Polkit,
                &[field(true, true, 1), active(field(true, true, 2))]
            )
            .is_err()
        );
    }

    fn in_dialog(field: Field) -> Field {
        Field {
            in_dialog: true,
            ..field
        }
    }

    #[test]
    fn gnome_shell_fills_only_its_login_and_lock_screens() {
        let shell = PromptKind::GnomeShell;
        // The lock screen's or login screen's password, outside any dialog;
        // the login screen's name field is never filled.
        assert_eq!(
            choose(shell, &[field(true, true, 0)]),
            Ok(Chosen {
                username: None,
                password: 0
            })
        );
        assert_eq!(
            choose(shell, &[field(false, true, 0), field(true, true, 0)]),
            Ok(Chosen {
                username: None,
                password: 1
            })
        );
        // A dialog's: polkit's, or the keyring's an application opened.
        let refused = choose(shell, &[in_dialog(field(true, true, 0))]).unwrap_err();
        assert!(refused.contains("can't be told apart"), "{refused}");
        // A dialog's beside the lock screen's leaves the lock screen's.
        assert_eq!(
            choose(
                shell,
                &[in_dialog(field(true, true, 0)), field(true, true, 0)]
            ),
            Ok(Chosen {
                username: None,
                password: 1
            })
        );
        // Every other prompt's dialogs count: a polkit agent's, a macOS
        // authorization dialog.
        for kind in [PromptKind::Polkit, PromptKind::Authorization] {
            assert_eq!(
                choose(
                    kind,
                    &[
                        in_dialog(field(false, true, 1)),
                        in_dialog(field(true, true, 1))
                    ]
                ),
                Ok(Chosen {
                    username: Some(0),
                    password: 1
                }),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_prompt_needs_exactly_one_password_field_and_at_most_one_username_beside_it() {
        // Password only, as on a lock screen.
        assert_eq!(
            choose(PromptKind::Polkit, &[field(true, true, 0)]),
            Ok(Chosen {
                username: None,
                password: 0
            })
        );
        // Name and password, as in an authorization dialog.
        assert_eq!(
            choose(
                PromptKind::Polkit,
                &[field(false, true, 1), field(true, true, 1)]
            ),
            Ok(Chosen {
                username: Some(0),
                password: 1
            })
        );
        // Hidden or disabled fields don't count, nor text fields in
        // another window of the same process.
        assert_eq!(
            choose(
                PromptKind::Polkit,
                &[
                    field(true, false, 0),
                    field(false, false, 1),
                    field(false, true, 2),
                    field(true, true, 1),
                ]
            ),
            Ok(Chosen {
                username: None,
                password: 3
            })
        );
        assert_eq!(
            choose(PromptKind::Polkit, &[]),
            Err("No password field shows")
        );
        assert_eq!(
            choose(
                PromptKind::Polkit,
                &[field(false, true, 0), field(true, false, 0)]
            ),
            Err("No password field shows")
        );
        // Changing a password shows several.
        assert_eq!(
            choose(
                PromptKind::Polkit,
                &[field(true, true, 0), field(true, true, 0)]
            ),
            Err("More than one password field shows")
        );
        assert_eq!(
            choose(
                PromptKind::Polkit,
                &[field(true, true, 0), field(true, true, 1)]
            ),
            Err("More than one password field shows")
        );
        assert_eq!(
            choose(
                PromptKind::Polkit,
                &[
                    field(false, true, 0),
                    field(false, true, 0),
                    field(true, true, 0)
                ]
            ),
            Err("More than one username field shows")
        );
        // gtkgreet asks for the name first, beside the session's command,
        // and then shows only the password field.
        assert_eq!(
            choose(
                PromptKind::Greeter,
                &[field(false, true, 0), field(false, true, 0)]
            ),
            Err("No password field shows")
        );
        assert_eq!(
            choose(PromptKind::Greeter, &[field(true, true, 0)]),
            Ok(Chosen {
                username: None,
                password: 0
            })
        );
    }

    #[test]
    fn local_accounts_lose_windows_prefix() {
        assert_eq!(local_username(".\\admin"), "admin");
        assert_eq!(local_username("admin"), "admin");
        assert_eq!(local_username("CONTOSO\\admin"), "CONTOSO\\admin");
        assert_eq!(local_username("admin@contoso.com"), "admin@contoso.com");
    }
}
