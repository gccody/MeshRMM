//! Names one sign-in of one account on this computer: a text that no other
//! account's sign-in has, nor a later one of the same account, also after
//! the computer restarts. A technician may connect without asking only to
//! the very sign-in that asked for help, or whose user accepted it.

/// The sign-in on the console now, for an Agent without session helpers, or
/// `None` while nobody is signed in there, such as at the sign-in screen
/// after a user switched away.
#[cfg(unix)]
pub(crate) fn console() -> Option<String> {
    #[cfg(target_os = "macos")]
    let console = crate::remote::macos::session_close::console_user().and_then(of_mac_user);
    #[cfg(target_os = "linux")]
    let console = crate::remote::linux::sessions::console_user_session()
        .filter(|session| session.logind)
        .and_then(|session| of_logind_session(session.uid, &session.id));
    console
}

/// A Windows session, by its number, its token's logon ID and when its user
/// signed in: numbers and IDs start over when Windows does.
#[cfg(windows)]
pub(crate) fn of_windows_session(session: u32, logon: u64) -> Option<String> {
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSINFOW, WTSQuerySessionInformationW, WTSSessionInfo,
    };
    let mut info = windows::core::PWSTR::null();
    let mut bytes = 0;
    // SAFETY: both out pointers are valid; the buffer is freed below.
    unsafe { WTSQuerySessionInformationW(None, session, WTSSessionInfo, &mut info, &mut bytes) }
        .ok()?;
    if info.is_null() {
        return None;
    }
    let signed_in = (bytes as usize >= std::mem::size_of::<WTSINFOW>())
        // SAFETY: WTS returned a WTSINFOW of `bytes` bytes.
        .then(|| unsafe { std::ptr::read_unaligned(info.0.cast::<WTSINFOW>()) }.LogonTime);
    // SAFETY: WTS allocated the buffer.
    unsafe { WTSFreeMemory(info.0.cast()) };
    signed_in
        .filter(|at| *at != 0)
        .map(|at| format!("{session}:{logon:x}:{at}"))
}

/// A Mac user's sign-in, by when their loginwindow started, which lives as
/// long as it.
#[cfg(target_os = "macos")]
pub(crate) fn of_mac_user(uid: u32) -> Option<String> {
    crate::remote::macos::session_close::loginwindow_start(uid)
        .map(|started| format!("{uid}:{started}"))
}

/// A logind session, whose ID is not used again until Linux restarts.
#[cfg(target_os = "linux")]
pub(crate) fn of_logind_session(uid: u32, id: &str) -> Option<String> {
    this_boot().map(|boot| format!("{boot}:{uid}:{id}"))
}

/// An X server a user runs outside logind, by its process, whose number may
/// be used again but not with the same start.
#[cfg(target_os = "linux")]
pub(crate) fn of_x_server(uid: u32, pid: u32, started: u64) -> Option<String> {
    this_boot().map(|boot| format!("{boot}:{uid}:x{pid}.{started}"))
}

#[cfg(target_os = "linux")]
fn this_boot() -> Option<&'static str> {
    static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
    })
    .as_deref()
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn a_logind_session_is_told_apart_by_user_session_and_boot() {
        let of = super::of_logind_session;
        assert_eq!(of(1000, "2"), of(1000, "2"));
        assert!(of(1000, "2").is_some());
        assert_ne!(of(1000, "2"), of(1000, "3"));
        assert_ne!(of(1000, "2"), of(1001, "2"));
        let server = super::of_x_server;
        assert!(server(1000, 20, 5).is_some());
        assert_ne!(server(1000, 20, 5), server(1000, 20, 6));
        assert_ne!(server(1000, 20, 5), server(1000, 2, 5));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_session_is_told_apart_by_its_sign_in() {
        let mut session = 0;
        // SAFETY: the out pointer is valid.
        unsafe {
            windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                std::process::id(),
                &mut session,
            )
        }
        .unwrap();
        // Session 0, where a service or an SSH session runs, has no user.
        if session != 0 {
            let of = super::of_windows_session;
            assert_eq!(of(session, 7), of(session, 7));
            assert_ne!(of(session, 7), of(session, 8));
        }
        assert_eq!(super::of_windows_session(u32::MAX - 1, 7), None);
    }
}
