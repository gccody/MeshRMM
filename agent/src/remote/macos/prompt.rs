//! Finds the password prompt the session shows and fills it, through the
//! Accessibility API the helper already has permission to use. See
//! docs/credential-passthrough.md.
//!
//! A prompt is a process with a window on screen whose executable is the
//! login window (`loginwindow`, which also shows the lock screen) or an
//! authorization dialog's (`SecurityAgent`, `authorizationhost`), all on
//! macOS's sealed system volume. Its password field is the one secure text
//! field that is enabled and whose value may be set; the credential is set
//! as those fields' value, never typed, so nothing else can receive it.
use std::collections::BTreeSet;
use std::ptr::NonNull;

use anyhow::{Context, bail, ensure};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID};

use crate::remote::credential_prompts::{self, Field, PromptKind};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: libc::pid_t) -> Option<NonNull<CFType>>;
    fn AXUIElementCopyAttributeValue(
        element: &CFType,
        attribute: &CFString,
        value: *mut *const CFType,
    ) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: &CFType,
        attribute: &CFString,
        settable: *mut u8,
    ) -> i32;
    fn AXUIElementSetAttributeValue(element: &CFType, attribute: &CFString, value: &CFType) -> i32;
    fn AXUIElementGetPid(element: &CFType, pid: *mut libc::pid_t) -> i32;
    fn AXUIElementSetMessagingTimeout(element: &CFType, seconds: f32) -> i32;
}

/// How much of a prompt's tree is read.
const MAX_ELEMENTS: usize = 2000;
const MAX_DEPTH: usize = 32;
/// A hung prompt mustn't hold up the helper.
const MESSAGING_TIMEOUT_SECONDS: f32 = 2.0;

/// A text field of a prompt, with what it was when found.
struct Element {
    element: CFRetained<CFType>,
    secure: bool,
}

/// A prompt's fields that take the credential.
struct Prompt {
    pid: libc::pid_t,
    executable: String,
    kind: PromptKind,
    username: Option<Element>,
    password: Element,
}

/// The session's prompts.
pub(crate) struct Prompts;

impl Prompts {
    pub(crate) fn new(_login_window: bool) -> Self {
        Self
    }

    /// Whether a prompt the credential could fill shows.
    pub(crate) fn showing(&mut self) -> bool {
        find().is_ok()
    }

    /// Sets `username`, when the prompt has a username field, and
    /// `password` on the prompt that shows. Nothing is submitted.
    pub(crate) fn fill(&mut self, username: &str, password: &str) -> anyhow::Result<()> {
        let prompt = find()?;
        tracing::info!(
            kind = ?prompt.kind,
            executable = prompt.executable,
            username_field = prompt.username.is_some(),
            "filling a credential into a password prompt"
        );
        if let Some(field) = &prompt.username {
            set_value(&prompt, field, username)?;
        }
        set_value(&prompt, &prompt.password, password)
            .context("macOS didn't let the Agent fill the password")
    }
}

/// The one prompt that shows, with the fields that take the credential.
fn find() -> anyhow::Result<Prompt> {
    ensure!(
        super::control_allowed(),
        "Allow the MeshRMM Agent under {} in System Settings > Privacy & Security",
        super::ACCESSIBILITY_SETTING
    );
    let mut found = Vec::new();
    let mut refusal = None;
    for pid in on_screen_processes() {
        let Some(executable) = process_path(pid) else {
            continue;
        };
        let Some(kind) = credential_prompts::macos_prompt(&executable) else {
            continue;
        };
        let (elements, fields) = match fields(pid) {
            Ok(read) => read,
            Err(error) => {
                tracing::debug!(error = ?error, executable, "could not read a prompt's fields");
                continue;
            }
        };
        match credential_prompts::choose(kind, &fields) {
            Ok(chosen) => {
                let mut elements: Vec<Option<Element>> = elements.into_iter().map(Some).collect();
                found.push(Prompt {
                    pid,
                    executable,
                    kind,
                    username: chosen.username.and_then(|index| elements[index].take()),
                    password: elements[chosen.password]
                        .take()
                        .context("The prompt's fields changed")?,
                });
            }
            Err(reason) if !fields.is_empty() => {
                refusal.get_or_insert(reason);
            }
            Err(_) => {}
        }
    }
    ensure!(found.len() <= 1, "More than one password prompt shows");
    found.pop().ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            refusal.unwrap_or(
                "No login window, lock screen or authorization dialog password prompt shows"
            )
        )
    })
}

/// The processes with a window on screen.
fn on_screen_processes() -> BTreeSet<libc::pid_t> {
    let Some(windows) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return BTreeSet::new();
    };
    let owner = CFString::from_static_str("kCGWindowOwnerPID");
    // SAFETY: the window list holds dictionaries.
    let windows: &CFArray<CFDictionary> = unsafe { windows.cast_unchecked() };
    windows
        .iter()
        .filter_map(|window| {
            // SAFETY: a window's description has string keys.
            let window: &CFDictionary<CFString, CFType> = unsafe { window.cast_unchecked() };
            window.get(&owner)?.downcast_ref::<CFNumber>()?.as_i32()
        })
        .collect()
}

fn process_path(pid: libc::pid_t) -> Option<String> {
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is as large as the size passed.
    let length =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    String::from_utf8(buffer).ok()
}

fn attribute(element: &CFType, name: &'static str) -> Option<CFRetained<CFType>> {
    let mut value: *const CFType = std::ptr::null();
    // SAFETY: the element is an AXUIElement and `value` a valid out pointer.
    let error = unsafe {
        AXUIElementCopyAttributeValue(element, &CFString::from_static_str(name), &mut value)
    };
    if error != 0 {
        return None;
    }
    // SAFETY: a copied value is returned at +1.
    NonNull::new(value.cast_mut()).map(|value| unsafe { CFRetained::from_raw(value) })
}

fn string_attribute(element: &CFType, name: &'static str) -> Option<String> {
    Some(
        attribute(element, name)?
            .downcast_ref::<CFString>()?
            .to_string(),
    )
}

fn flag(element: &CFType, name: &'static str) -> Option<bool> {
    Some(
        attribute(element, name)?
            .downcast_ref::<CFBoolean>()?
            .as_bool(),
    )
}

fn children(element: &CFType) -> Vec<CFRetained<CFType>> {
    let Some(children) = attribute(element, "AXChildren") else {
        return Vec::new();
    };
    let Some(children) = children.downcast_ref::<CFArray>() else {
        return Vec::new();
    };
    // SAFETY: AXChildren is an array of elements.
    let children: &CFArray<CFType> = unsafe { children.cast_unchecked() };
    children.iter().collect()
}

/// Whether the element is a text field, and whether it is a secure one.
fn text_field(element: &CFType) -> Option<bool> {
    let role = string_attribute(element, "AXRole")?;
    let subrole = string_attribute(element, "AXSubrole");
    match (role.as_str(), subrole.as_deref()) {
        ("AXSecureTextField", _) | ("AXTextField", Some("AXSecureTextField")) => Some(true),
        ("AXTextField", _) => Some(false),
        _ => None,
    }
}

/// It is enabled and its value may be set.
fn usable(element: &CFType) -> bool {
    let mut settable = 0;
    // SAFETY: the element is an AXUIElement and `settable` a valid out pointer.
    let error = unsafe {
        AXUIElementIsAttributeSettable(
            element,
            &CFString::from_static_str("AXValue"),
            &mut settable,
        )
    };
    flag(element, "AXEnabled") == Some(true) && error == 0 && settable != 0
}

/// The text fields of process `pid`, each with the window it is in.
fn fields(pid: libc::pid_t) -> anyhow::Result<(Vec<Element>, Vec<Field>)> {
    // SAFETY: AXUIElementCreateApplication returns a +1 element or null.
    let application = unsafe { AXUIElementCreateApplication(pid) }
        .map(|element| unsafe { CFRetained::from_raw(element) })
        .context("Could not reach the prompt")?;
    // SAFETY: the element is an AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&application, MESSAGING_TIMEOUT_SECONDS) };
    let mut elements = Vec::new();
    let mut fields = Vec::new();
    let mut windows = 0;
    let mut read = 0;
    let mut stack = vec![(application, 0, 0)];
    while let Some((element, depth, window)) = stack.pop() {
        read += 1;
        if read > MAX_ELEMENTS {
            bail!("The prompt's accessibility tree is too large to check");
        }
        let mut window = window;
        if depth > 0 {
            if let Some(secure) = text_field(&element) {
                fields.push(Field {
                    secure,
                    usable: usable(&element),
                    container: window,
                    // Its authorization dialogs are the prompts.
                    in_dialog: false,
                    // Only a Linux greeter shows on every screen.
                    active: false,
                });
                elements.push(Element { element, secure });
                continue;
            }
            if string_attribute(&element, "AXRole").as_deref() == Some("AXWindow") {
                if flag(&element, "AXMinimized") == Some(true) {
                    continue;
                }
                windows += 1;
                window = windows;
            }
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        stack.extend(
            children(&element)
                .into_iter()
                .rev()
                .map(|child| (child, depth + 1, window)),
        );
    }
    Ok((elements, fields))
}

/// Sets `text` as `field`'s value, after checking that the field still
/// belongs to the prompt's process, which still runs the same program, and
/// is still a usable field of the kind it was.
fn set_value(prompt: &Prompt, field: &Element, text: &str) -> anyhow::Result<()> {
    let mut pid = 0;
    // SAFETY: the element is an AXUIElement and `pid` a valid out pointer.
    let error = unsafe { AXUIElementGetPid(&field.element, &mut pid) };
    ensure!(
        error == 0
            && pid == prompt.pid
            && process_path(pid).as_deref() == Some(prompt.executable.as_str())
            && text_field(&field.element) == Some(field.secure)
            && usable(&field.element),
        "The prompt changed; try again"
    );
    // A field shows a value set while it isn't focused, but macOS 27's
    // authorization dialog then submits what the field held before, and
    // the password is refused. Focused first, the field takes the value as
    // if typed.
    // SAFETY: the element is an AXUIElement and the value a boolean.
    let error = unsafe {
        AXUIElementSetAttributeValue(
            &field.element,
            &CFString::from_static_str("AXFocused"),
            CFBoolean::new(true),
        )
    };
    if error != 0 {
        tracing::debug!(error, "could not focus a prompt's field before filling it");
    }
    let value = CFString::from_str(text);
    // SAFETY: the element is an AXUIElement and the value a string.
    let error = unsafe {
        AXUIElementSetAttributeValue(
            &field.element,
            &CFString::from_static_str("AXValue"),
            &value,
        )
    };
    ensure!(
        error == 0,
        "The prompt's field refused the text (error {error})"
    );
    Ok(())
}
