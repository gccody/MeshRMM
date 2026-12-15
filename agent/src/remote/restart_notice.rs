//! Tells the users signed in to a desktop on macOS and Linux that the Agent
//! set the computer to restart, as Windows' own countdown notification does.
//! `shutdown` warns terminals only (`wall`), so after it is set the root
//! coordinator asks the session helper of every signed-in user to show a
//! notice, and remembers it for helpers that connect before the restart, as
//! when somebody signs in. Each helper shows the notice at once and again as
//! the restart nears ([`REMINDERS`]), replacing the one before: a desktop
//! notification on Linux, a panel in the main display's corner on macOS. The
//! login window's helper shows none, since nobody there has work to save.
//!
//! A helper or desktop that can't show it (no notification service) only
//! logs; the terminal warning still goes out. A countdown the Agent set is
//! forgotten if the Agent itself restarts before the computer does: Linux
//! helpers stop with the coordinator, and a new coordinator doesn't know of
//! the restart.
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How long before the restart the notice shows again.
pub(crate) const REMINDERS: [Duration; 7] = [
    Duration::from_secs(60 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(10 * 60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(2 * 60),
    Duration::from_secs(60),
];
/// From this close to the restart the notice stays until the user closes it
/// (Linux), as an urgent notification.
pub(crate) const URGENT: Duration = Duration::from_secs(15 * 60);

/// A restart the Agent set, and what the users are told about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RestartNotice {
    pub message: String,
    pub restart_at_unix_ms: i64,
}

/// What one showing of the notice says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NoticeText {
    /// Such as "Restart in 5 minutes".
    pub summary: String,
    /// The message, then when the restart happens.
    pub body: String,
    /// Close enough to the restart to stay until it is closed.
    pub urgent: bool,
    /// No reminder follows, so it stays until the restart where it can.
    pub last: bool,
}

/// Tells every signed-in desktop user that the computer restarts in `delay`,
/// through their session helpers, or this process's own session in a
/// development Agent that runs without them. Returns at once.
pub(crate) fn announce(delay: Duration, message: &str) {
    let notice = RestartNotice {
        message: message.to_owned(),
        restart_at_unix_ms: now_unix_ms().saturating_add(millis(delay)),
    };
    match crate::remote::helper::coordinator::registry() {
        Ok(registry) => registry.announce_restart(notice),
        Err(_) => {
            if let Err(error) = show_here(notice) {
                tracing::warn!(error = %format!("{error:#}"), "could not show the restart notice");
            }
        }
    }
}

/// The countdown showing in this session, which stops when its sender is
/// dropped.
static COUNTDOWN: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

/// Shows `notice` in this process, which runs in the user's session, and
/// again at each reminder until the restart, replacing any countdown already
/// showing. Fails when the first showing does, as on a desktop without a
/// notification service.
pub(crate) fn show_here(notice: RestartNotice) -> anyhow::Result<()> {
    let now = now_unix_ms();
    if notice.restart_at_unix_ms <= now {
        return Ok(());
    }
    let shown = show_desktop(&text(&notice, now))?;
    let (stop, stopped) = mpsc::channel();
    // Dropping the previous sender ends its countdown, which closes its notice.
    let previous = COUNTDOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(stop);
    drop(previous);
    std::thread::Builder::new()
        .name("meshrmm-restart-notice".into())
        .spawn(move || count_down(&notice, shown, now, &stopped))?;
    Ok(())
}

/// Shows the notice again at each reminder, until the restart or until
/// another countdown replaces this one.
fn count_down(
    notice: &RestartNotice,
    mut shown: Shown,
    mut now: i64,
    stopped: &mpsc::Receiver<()>,
) {
    loop {
        let target =
            next_reminder(notice.restart_at_unix_ms, now).unwrap_or(notice.restart_at_unix_ms);
        let wait = u64::try_from(target.saturating_sub(now_unix_ms())).unwrap_or(0);
        match stopped.recv_timeout(Duration::from_millis(wait)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return,
        }
        // Never before the target, so a timer that wakes early doesn't show
        // the same reminder twice.
        now = now_unix_ms().max(target);
        if now >= notice.restart_at_unix_ms {
            return;
        }
        match show_desktop(&text(notice, now)) {
            // The new notice is up before the old one closes.
            Ok(next) => drop(std::mem::replace(&mut shown, next)),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "could not show the restart notice again");
            }
        }
    }
}

#[cfg(target_os = "linux")]
type Shown = crate::remote::linux::ui::Notice;
#[cfg(target_os = "macos")]
type Shown = crate::remote::macos::ui::Notice;

#[cfg(target_os = "linux")]
fn show_desktop(text: &NoticeText) -> anyhow::Result<Shown> {
    crate::remote::linux::ui::restart_notice(&text.summary, &text.body, text.urgent)
}

#[cfg(target_os = "macos")]
fn show_desktop(text: &NoticeText) -> anyhow::Result<Shown> {
    crate::remote::macos::ui::restart_notice(&text.summary, &text.body, text.last)
}

/// The notice for `now`, with the restart's time on this computer's clock.
fn text(notice: &RestartNotice, now: i64) -> NoticeText {
    let when = match (local_time(now), local_time(notice.restart_at_unix_ms)) {
        (Some(today), Some(at)) => clock(today, at),
        _ => String::new(),
    };
    notice_text(notice, now, &when)
}

/// The notice for `now`, `when` being the restart's time such as "at 14:35",
/// or empty when it isn't known.
pub(crate) fn notice_text(notice: &RestartNotice, now: i64, when: &str) -> NoticeText {
    let remaining = notice.restart_at_unix_ms.saturating_sub(now);
    let mut body = notice.message.trim().to_owned();
    if !when.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("It restarts {when}."));
    }
    NoticeText {
        summary: format!("Restart {}", countdown(remaining)),
        body,
        urgent: remaining <= millis(URGENT),
        last: next_reminder(notice.restart_at_unix_ms, now).is_none(),
    }
}

/// When the notice shows next after `now`: the soonest of the
/// [`REMINDERS`] still ahead, or `None` once none is.
pub(crate) fn next_reminder(restart_at: i64, now: i64) -> Option<i64> {
    REMINDERS
        .iter()
        .map(|before| restart_at.saturating_sub(millis(*before)))
        .filter(|at| *at > now)
        .min()
}

/// "in 5 minutes", "in 1 hour 30 minutes": the time left, in whole minutes
/// rounded up, so a reminder that fires on time says what it was set for.
pub(crate) fn countdown(remaining_ms: i64) -> String {
    if remaining_ms <= 0 {
        return "now".to_owned();
    }
    let minutes = remaining_ms.saturating_add(59_999) / 60_000;
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let unit = |count: i64, one: &str| {
        if count == 1 {
            format!("1 {one}")
        } else {
            format!("{count} {one}s")
        }
    };
    match (hours, minutes) {
        (0, minutes) => format!("in {}", unit(minutes, "minute")),
        (hours, 0) => format!("in {}", unit(hours, "hour")),
        (hours, minutes) => format!("in {} {}", unit(hours, "hour"), unit(minutes, "minute")),
    }
}

/// A moment on this computer's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalTime {
    pub year: i32,
    /// 0 for January 1st.
    pub day_of_year: i32,
    /// 1 to 12.
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
}

fn local_time(unix_ms: i64) -> Option<LocalTime> {
    let seconds = libc::time_t::try_from(unix_ms.div_euclid(1000)).ok()?;
    // SAFETY: `tm` is plain data that localtime_r fills.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&seconds, &mut tm) }.is_null() {
        return None;
    }
    Some(LocalTime {
        year: tm.tm_year + 1900,
        day_of_year: tm.tm_yday,
        month: tm.tm_mon + 1,
        day: tm.tm_mday,
        hour: tm.tm_hour,
        minute: tm.tm_min,
    })
}

/// "at 14:35", "tomorrow at 09:00", or "on 2026-12-31 at 23:00": when `at`
/// is, seen from `today`, on a 24-hour clock.
pub(crate) fn clock(today: LocalTime, at: LocalTime) -> String {
    let time = format!("at {:02}:{:02}", at.hour, at.minute);
    let same_day = at.year == today.year && at.day_of_year == today.day_of_year;
    let tomorrow = (at.year == today.year && at.day_of_year == today.day_of_year + 1)
        || (at.year == today.year + 1
            && at.day_of_year == 0
            && today.month == 12
            && today.day == 31);
    if same_day {
        time
    } else if tomorrow {
        format!("tomorrow {time}")
    } else {
        format!("on {:04}-{:02}-{:02} {time}", at.year, at.month, at.day)
    }
}

fn now_unix_ms() -> i64 {
    crate::remote::updates::now_unix_ms()
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const NOW: i64 = 1_800_000_000_000;

    fn notice(in_ms: i64) -> RestartNotice {
        RestartNotice {
            message: "Your IT administrator installed updates. Save your work.".into(),
            restart_at_unix_ms: NOW + in_ms,
        }
    }

    /// Every time the notice shows for a restart `in_ms` away, after the
    /// first, by following [`next_reminder`] as the countdown does.
    fn reminders(in_ms: i64) -> Vec<i64> {
        let restart = NOW + in_ms;
        let mut now = NOW;
        let mut shown = Vec::new();
        while let Some(next) = next_reminder(restart, now) {
            assert!(next > now, "a reminder is always ahead");
            shown.push((restart - next) / MINUTE);
            now = next;
        }
        shown
    }

    #[test]
    fn the_notice_shows_again_as_the_restart_nears() {
        // The default five minutes: at once, then at 2 and 1 minutes.
        assert_eq!(reminders(5 * MINUTE), [2, 1]);
        // A day: at an hour, then closer and closer.
        assert_eq!(reminders(24 * HOUR), [60, 30, 15, 10, 5, 2, 1]);
        assert_eq!(reminders(20 * MINUTE), [15, 10, 5, 2, 1]);
        // The shortest delay: once only.
        assert_eq!(reminders(MINUTE), Vec::<i64>::new());
        assert_eq!(reminders(90 * 1000), [1]);
        // Signing in with a minute and a half left shows it, then at 1.
        assert_eq!(next_reminder(NOW + 90_000, NOW), Some(NOW + 30_000));
        // None once the restart is due.
        assert_eq!(next_reminder(NOW, NOW), None);
        assert_eq!(next_reminder(NOW - HOUR, NOW), None);
    }

    #[test]
    fn the_countdown_rounds_up_to_whole_minutes() {
        assert_eq!(countdown(5 * MINUTE), "in 5 minutes");
        // A reminder that fires a little late still says what it was set for.
        assert_eq!(countdown(5 * MINUTE - 40), "in 5 minutes");
        assert_eq!(countdown(MINUTE), "in 1 minute");
        assert_eq!(countdown(12_000), "in 1 minute");
        assert_eq!(countdown(HOUR), "in 1 hour");
        assert_eq!(countdown(90 * MINUTE), "in 1 hour 30 minutes");
        assert_eq!(countdown(24 * HOUR), "in 24 hours");
        assert_eq!(countdown(2 * HOUR + MINUTE), "in 2 hours 1 minute");
        assert_eq!(countdown(0), "now");
        assert_eq!(countdown(-5), "now");
    }

    fn at(year: i32, day_of_year: i32, month: i32, day: i32, hour: i32, minute: i32) -> LocalTime {
        LocalTime {
            year,
            day_of_year,
            month,
            day,
            hour,
            minute,
        }
    }

    #[test]
    fn the_restart_time_says_which_day() {
        let today = at(2026, 347, 12, 14, 14, 30);
        assert_eq!(clock(today, at(2026, 347, 12, 14, 14, 35)), "at 14:35");
        assert_eq!(
            clock(today, at(2026, 348, 12, 15, 9, 5)),
            "tomorrow at 09:05"
        );
        // Across the new year.
        let new_years_eve = at(2026, 364, 12, 31, 23, 50);
        assert_eq!(
            clock(new_years_eve, at(2027, 0, 1, 1, 0, 5)),
            "tomorrow at 00:05"
        );
        assert_eq!(
            clock(today, at(2026, 350, 12, 17, 8, 0)),
            "on 2026-12-17 at 08:00"
        );
    }

    #[test]
    fn the_notice_says_when_and_grows_urgent() {
        let first = notice_text(&notice(5 * MINUTE), NOW, "at 14:35");
        assert_eq!(first.summary, "Restart in 5 minutes");
        assert_eq!(
            first.body,
            "Your IT administrator installed updates. Save your work.\nIt restarts at 14:35."
        );
        assert!(first.urgent);
        assert!(!first.last);
        let early = notice_text(&notice(24 * HOUR), NOW, "tomorrow at 14:30");
        assert_eq!(early.summary, "Restart in 24 hours");
        assert!(!early.urgent);
        assert!(!early.last);
        // The last reminder stays.
        let last = notice_text(&notice(MINUTE), NOW, "");
        assert!(last.urgent && last.last);
        assert_eq!(
            last.body,
            "Your IT administrator installed updates. Save your work."
        );
        // Without a message, only when.
        let bare = RestartNotice {
            message: String::new(),
            restart_at_unix_ms: NOW + 16 * MINUTE,
        };
        let bare = notice_text(&bare, NOW, "at 14:46");
        assert_eq!(bare.body, "It restarts at 14:46.");
        assert!(!bare.urgent);
    }

    #[test]
    fn this_computers_clock_is_read() {
        let now = now_unix_ms();
        let today = local_time(now).unwrap();
        assert!((0..24).contains(&today.hour));
        assert!((0..60).contains(&today.minute));
        assert!((1..=12).contains(&today.month));
        assert!(clock(today, local_time(now + 60 * MINUTE).unwrap()).contains("at "));
    }

    #[test]
    fn a_restart_already_due_shows_nothing() {
        assert!(
            show_here(RestartNotice {
                message: "late".into(),
                restart_at_unix_ms: now_unix_ms() - 1,
            })
            .is_ok()
        );
    }
}
