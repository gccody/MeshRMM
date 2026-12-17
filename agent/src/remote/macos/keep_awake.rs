//! Keeps the Mac awake and unlocked while a technician works, for the session
//! only. A power assertion keeps the display from sleeping, and declared user
//! activity keeps the screen saver, and the lock that follows it, away. A
//! session also turns displays that have gone to sleep back on.
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::bail;
use objc2_core_foundation::CFString;

/// How often activity is declared; well under the shortest screen saver delay.
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(30);
/// How long a session waits for the displays it woke to turn on.
const WAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// kIOPMAssertionLevelOn
const ASSERTION_ON: u32 = 255;
/// kIOPMUserActiveLocal
const USER_ACTIVE_LOCAL: u32 = 0;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: &CFString,
        level: u32,
        name: &CFString,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionDeclareUserActivity(name: &CFString, user_type: u32, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// Turns the displays back on, as a key press would, and waits for one to
/// come on. A Mac turns its displays off seconds after it locks, and a
/// display that is off can't be captured.
pub(crate) fn wake_displays() -> anyhow::Result<()> {
    let name = CFString::from_static_str("MeshRMM remote session");
    let mut activity = 0;
    // SAFETY: `name` is valid and `activity` is a valid out pointer.
    let status =
        unsafe { IOPMAssertionDeclareUserActivity(&name, USER_ACTIVE_LOCAL, &mut activity) };
    if status != 0 {
        bail!("macOS rejected the request to turn the display on ({status:#x})");
    }
    let deadline = Instant::now() + WAKE_TIMEOUT;
    let woke = loop {
        match super::display::active_ids() {
            Ok(ids) if !ids.is_empty() => break Ok(()),
            Err(error) => break Err(error),
            Ok(_) if Instant::now() >= deadline => {
                break Err(anyhow::anyhow!("the Mac's display didn't turn on"));
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    // SAFETY: the assertion was created above. The display then sleeps as
    // usual unless the session keeps it awake.
    unsafe { IOPMAssertionRelease(activity) };
    woke
}

pub(crate) struct KeepAwake {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

pub(crate) fn set_enabled(current: &mut Option<KeepAwake>, enabled: bool) -> anyhow::Result<()> {
    if enabled && current.is_none() {
        *current = Some(KeepAwake::new()?);
    } else if !enabled {
        *current = None;
    }
    Ok(())
}

impl KeepAwake {
    fn new() -> anyhow::Result<Self> {
        let name = CFString::from_static_str("MeshRMM remote session");
        let mut display = 0;
        // SAFETY: both strings are valid and `display` is a valid out pointer.
        let status = unsafe {
            IOPMAssertionCreateWithName(
                &CFString::from_static_str("PreventUserIdleDisplaySleep"),
                ASSERTION_ON,
                &name,
                &mut display,
            )
        };
        if status != 0 {
            bail!("macOS rejected the keep-awake request ({status:#x})");
        }
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("session-keep-awake".into())
            .spawn(move || {
                tracing::info!("session idle-lock prevention enabled");
                let name = CFString::from_static_str("MeshRMM remote session");
                let mut activity = 0;
                loop {
                    // SAFETY: `name` is valid and `activity` is a valid out
                    // pointer; repeated declarations reuse the assertion.
                    unsafe {
                        IOPMAssertionDeclareUserActivity(&name, USER_ACTIVE_LOCAL, &mut activity)
                    };
                    if stopped.recv_timeout(ACTIVITY_INTERVAL)
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
                // SAFETY: both assertions were created above.
                unsafe {
                    if activity != 0 {
                        IOPMAssertionRelease(activity);
                    }
                    IOPMAssertionRelease(display);
                }
                tracing::info!("session idle-lock prevention disabled");
            });
        match thread {
            Ok(thread) => Ok(Self {
                stop: Some(stop),
                thread: Some(thread),
            }),
            Err(error) => {
                // SAFETY: the assertion was created above.
                unsafe { IOPMAssertionRelease(display) };
                Err(error.into())
            }
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
