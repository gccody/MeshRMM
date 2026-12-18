//! Checks a username and password with PAM, as the system's own sign-in
//! does, for credential autofill on macOS and Linux
//! (docs/credential-autofill.md). The coordinator runs as root, so the
//! modules can read the password database and ask a directory service.
//!
//! Linux uses the `login` service, which every distribution has, and loads
//! `libpam.so.0` at run time, so building needs no PAM headers. macOS uses
//! `checkpw`, its service for checking a password, whose Open Directory
//! module takes the password from `PAM_AUTHTOK` rather than asking.
use std::ffi::{CStr, c_char, c_int, c_void};

#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::{bail, ensure};
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
const SERVICE: &CStr = c"login";
#[cfg(target_os = "macos")]
const SERVICE: &CStr = c"checkpw";

const PAM_SUCCESS: c_int = 0;
#[cfg(target_os = "linux")]
const PAM_CONV_ERR: c_int = 19;
#[cfg(target_os = "macos")]
const PAM_CONV_ERR: c_int = 6;
#[cfg(target_os = "macos")]
const PAM_AUTHTOK: c_int = 6;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
struct Message {
    style: c_int,
    text: *const c_char,
}

#[repr(C)]
struct Response {
    text: *mut c_char,
    code: c_int,
}

type Conversation = unsafe extern "C" fn(
    count: c_int,
    messages: *mut *const Message,
    responses: *mut *mut Response,
    data: *mut c_void,
) -> c_int;

#[repr(C)]
struct Conv {
    conversation: Conversation,
    data: *mut c_void,
}

type Handle = c_void;

#[cfg(target_os = "macos")]
#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conv: *const Conv,
        handle: *mut *mut Handle,
    ) -> c_int;
    fn pam_set_item(handle: *mut Handle, item: c_int, value: *const c_void) -> c_int;
    fn pam_authenticate(handle: *mut Handle, flags: c_int) -> c_int;
    fn pam_acct_mgmt(handle: *mut Handle, flags: c_int) -> c_int;
    fn pam_strerror(handle: *const Handle, code: c_int) -> *const c_char;
    fn pam_end(handle: *mut Handle, status: c_int) -> c_int;
}

/// libpam's functions, loaded from the system's library.
#[cfg(target_os = "linux")]
struct Library {
    _library: libloading::Library,
    pam_start:
        unsafe extern "C" fn(*const c_char, *const c_char, *const Conv, *mut *mut Handle) -> c_int,
    pam_authenticate: unsafe extern "C" fn(*mut Handle, c_int) -> c_int,
    pam_acct_mgmt: unsafe extern "C" fn(*mut Handle, c_int) -> c_int,
    pam_strerror: unsafe extern "C" fn(*const Handle, c_int) -> *const c_char,
    pam_end: unsafe extern "C" fn(*mut Handle, c_int) -> c_int,
}

#[cfg(target_os = "linux")]
impl Library {
    fn load() -> anyhow::Result<Self> {
        // SAFETY: libpam runs no code of its own when loaded.
        let library = unsafe { libloading::Library::new("libpam.so.0") }
            .context("PAM (libpam.so.0) is not installed")?;
        // SAFETY: the types are those of Linux-PAM's declarations.
        unsafe {
            Ok(Self {
                pam_start: *library.get(b"pam_start\0")?,
                pam_authenticate: *library.get(b"pam_authenticate\0")?,
                pam_acct_mgmt: *library.get(b"pam_acct_mgmt\0")?,
                pam_strerror: *library.get(b"pam_strerror\0")?,
                pam_end: *library.get(b"pam_end\0")?,
                _library: library,
            })
        }
    }
}

/// What the conversation answers PAM's questions with.
struct Answers {
    /// Each ends in a NUL.
    username: Zeroizing<Vec<u8>>,
    password: Zeroizing<Vec<u8>>,
}

/// `text` as a C string, refusing one with a NUL inside.
fn c_string(text: &str, what: &str) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    ensure!(!text.contains('\0'), "The {what} has a NUL");
    let mut bytes = Zeroizing::new(Vec::with_capacity(text.len() + 1));
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
    Ok(bytes)
}

/// Answers PAM's prompts: a hidden one with the password, a shown one with
/// the username, and messages with nothing. Anything else ends the check.
unsafe extern "C" fn converse(
    count: c_int,
    messages: *mut *const Message,
    responses: *mut *mut Response,
    data: *mut c_void,
) -> c_int {
    let Ok(count) = usize::try_from(count) else {
        return PAM_CONV_ERR;
    };
    if count == 0 || messages.is_null() || responses.is_null() || data.is_null() {
        return PAM_CONV_ERR;
    }
    // SAFETY: `data` is the `Answers` `check` passed, alive for the check.
    let answers = unsafe { &*(data as *const Answers) };
    // PAM frees the responses and their text with free().
    // SAFETY: calloc has no preconditions.
    let replies = unsafe { libc::calloc(count, std::mem::size_of::<Response>()) } as *mut Response;
    if replies.is_null() {
        return PAM_CONV_ERR;
    }
    for index in 0..count {
        // Linux-PAM and OpenPAM both pass an array of pointers.
        // SAFETY: PAM passes `count` valid message pointers.
        let message = unsafe { &**messages.add(index) };
        let answer = match message.style {
            PAM_PROMPT_ECHO_OFF => Some(&answers.password),
            PAM_PROMPT_ECHO_ON => Some(&answers.username),
            PAM_ERROR_MSG | PAM_TEXT_INFO => None,
            _ => {
                // SAFETY: the replies so far were made here.
                unsafe { discard(replies, index) };
                return PAM_CONV_ERR;
            }
        };
        if let Some(answer) = answer {
            // SAFETY: the answer is a valid C string.
            let text = unsafe { libc::strdup(answer.as_ptr().cast()) };
            if text.is_null() {
                // SAFETY: as above.
                unsafe { discard(replies, index) };
                return PAM_CONV_ERR;
            }
            // SAFETY: `index` is within the `count` replies allocated.
            unsafe { (*replies.add(index)).text = text };
        }
    }
    // SAFETY: PAM passed a valid place for the replies.
    unsafe { *responses = replies };
    PAM_SUCCESS
}

/// Wipes and frees the first `filled` of `replies`, then `replies`.
unsafe fn discard(replies: *mut Response, filled: usize) {
    for index in 0..filled {
        // SAFETY: the caller made these replies.
        let text = unsafe { (*replies.add(index)).text };
        if !text.is_null() {
            // SAFETY: the text is a C string strdup made.
            unsafe {
                let length = libc::strlen(text);
                std::ptr::write_bytes(text, 0, length);
                libc::free(text.cast());
            }
        }
    }
    // SAFETY: calloc made `replies`.
    unsafe { libc::free(replies.cast()) };
}

/// Checks that `password` is `username`'s and that the account may sign in
/// now, once: PAM's own rules apply, such as a delay after a wrong password
/// and locking the account after too many.
pub(crate) fn check(username: &str, password: &str) -> anyhow::Result<()> {
    ensure!(!username.is_empty(), "Enter a username");
    ensure!(!password.is_empty(), "Enter a password");
    let answers = Answers {
        username: c_string(username, "username")?,
        password: c_string(password, "password")?,
    };
    let conv = Conv {
        conversation: converse,
        data: &answers as *const Answers as *mut c_void,
    };
    #[cfg(target_os = "linux")]
    let library = Library::load()?;
    #[cfg(target_os = "linux")]
    let (pam_start, pam_authenticate, pam_acct_mgmt, pam_strerror, pam_end) = (
        library.pam_start,
        library.pam_authenticate,
        library.pam_acct_mgmt,
        library.pam_strerror,
        library.pam_end,
    );
    let mut handle = std::ptr::null_mut();
    // SAFETY: the strings and the conversation outlive the handle, which
    // pam_end releases below.
    let started = unsafe {
        pam_start(
            SERVICE.as_ptr(),
            answers.username.as_ptr().cast(),
            &conv,
            &mut handle,
        )
    };
    if started != PAM_SUCCESS || handle.is_null() {
        bail!("PAM could not start ({started})");
    }
    let describe = |code: c_int| {
        // SAFETY: the handle is open; pam_strerror returns a static string.
        let text = unsafe { pam_strerror(handle, code) };
        if text.is_null() {
            format!("PAM error {code}")
        } else {
            // SAFETY: as above.
            unsafe { CStr::from_ptr(text) }
                .to_string_lossy()
                .into_owned()
        }
    };
    let result = (|| {
        // Open Directory's module takes the password set beforehand.
        #[cfg(target_os = "macos")]
        {
            // SAFETY: PAM copies the item.
            let set =
                unsafe { pam_set_item(handle, PAM_AUTHTOK, answers.password.as_ptr().cast()) };
            if set != PAM_SUCCESS {
                return Err((set, describe(set)));
            }
        }
        // SAFETY: the handle is open.
        let code = unsafe { pam_authenticate(handle, 0) };
        if code != PAM_SUCCESS {
            return Err((code, describe(code)));
        }
        // SAFETY: as above.
        let code = unsafe { pam_acct_mgmt(handle, 0) };
        if code != PAM_SUCCESS {
            return Err((code, describe(code)));
        }
        Ok(())
    })();
    let status = match &result {
        Ok(()) => PAM_SUCCESS,
        Err((code, _)) => *code,
    };
    // SAFETY: the handle is open, and isn't used afterwards.
    unsafe { pam_end(handle, status) };
    result.map_err(|(_, message)| anyhow::anyhow!("{message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn converse_with(styles: &[c_int]) -> (c_int, Vec<Option<String>>) {
        let answers = Answers {
            username: c_string("ada", "username").unwrap(),
            password: c_string("secret", "password").unwrap(),
        };
        let texts: Vec<std::ffi::CString> = styles
            .iter()
            .map(|style| std::ffi::CString::new(format!("prompt {style}")).unwrap())
            .collect();
        let messages: Vec<Message> = styles
            .iter()
            .zip(&texts)
            .map(|(style, text)| Message {
                style: *style,
                text: text.as_ptr(),
            })
            .collect();
        let mut pointers: Vec<*const Message> = messages.iter().map(|m| m as *const _).collect();
        let mut replies: *mut Response = std::ptr::null_mut();
        // SAFETY: the messages and answers are valid for the call.
        let code = unsafe {
            converse(
                styles.len() as c_int,
                pointers.as_mut_ptr(),
                &mut replies,
                &answers as *const Answers as *mut c_void,
            )
        };
        let mut texts = Vec::new();
        if code == PAM_SUCCESS {
            for index in 0..styles.len() {
                // SAFETY: converse made `styles.len()` replies.
                let text = unsafe { (*replies.add(index)).text };
                texts.push((!text.is_null()).then(|| {
                    // SAFETY: a reply's text is a C string.
                    unsafe { CStr::from_ptr(text) }
                        .to_string_lossy()
                        .into_owned()
                }));
            }
            // SAFETY: as PAM would.
            unsafe { discard(replies, styles.len()) };
        }
        (code, texts)
    }

    #[test]
    fn the_conversation_answers_with_the_password_and_the_username() {
        assert_eq!(
            converse_with(&[PAM_TEXT_INFO, PAM_PROMPT_ECHO_ON, PAM_PROMPT_ECHO_OFF]),
            (
                PAM_SUCCESS,
                vec![None, Some("ada".into()), Some("secret".into())]
            )
        );
        // A prompt it doesn't know, such as a binary one, ends the check.
        assert_eq!(converse_with(&[PAM_PROMPT_ECHO_OFF, 99]).0, PAM_CONV_ERR);
        assert_eq!(converse_with(&[]).0, PAM_CONV_ERR);
    }

    /// Checks a real account: `MESHRMM_PAM_USER`, whose password is in the
    /// file `MESHRMM_PAM_PASSWORD_FILE`. Needs root, as the Agent has.
    #[test]
    #[ignore = "needs root and a real account's password"]
    fn checks_a_real_accounts_password() {
        let user = std::env::var("MESHRMM_PAM_USER").unwrap();
        let password =
            std::fs::read_to_string(std::env::var("MESHRMM_PAM_PASSWORD_FILE").unwrap()).unwrap();
        let password = password.trim_end_matches('\n');
        check(&user, password).unwrap();
        let error = check(&user, &format!("{password}x")).unwrap_err();
        eprintln!("a wrong password: {error:#}");
    }

    #[test]
    fn a_wrong_password_is_refused() {
        // Without root PAM can't read the password database either way;
        // a user nobody has never signs in.
        assert!(check("meshrmm-nobody-at-all", "not the password").is_err());
        assert!(check("", "secret").is_err());
        assert!(check("root", "").is_err());
        assert!(check("root", "nul\0inside").is_err());
    }
}
