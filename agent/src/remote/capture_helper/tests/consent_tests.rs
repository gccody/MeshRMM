//! Desktops whose users have not accepted the session, against fake helpers:
//! nothing is launched there, and what runs on one that changes hands stops.
use super::restart_tests::{DISPLAY, Helpers, Kind, config, sink};
use super::*;
use crate::remote::connection_approval::{ANSWER_LOCK, Answer};

type Owners = Arc<Mutex<Vec<(DesktopSession, Option<Owner>)>>>;

fn sign_in(name: &str) -> Option<Owner> {
    Some(Owner::SignIn(name.into()))
}

fn bob() -> DesktopSession {
    session_label(&rdp_session(3, "bob", 1))
}

fn bobs_display() -> DisplayId {
    rdp_display_id(3, DisplayId(0))
}

/// A session that Ada accepted at the console, with Bob in a Remote Desktop
/// session.
fn asking(session_id: &str) -> (DesktopCaptureStreamer, Arc<Helpers>, Arc<Consent>, Owners) {
    let helpers = Arc::new(Helpers::default());
    let consent = Consent::for_test(session_id, None);
    consent.record(&DesktopSession::Console, sign_in("ada"), Answer::Accepted);
    let owners: Owners = Arc::new(Mutex::new(vec![
        (DesktopSession::Console, sign_in("ada")),
        (bob(), sign_in("bob")),
    ]));
    let mut streamer = DesktopCaptureStreamer::default().with_consent(Some(Arc::clone(&consent)));
    streamer.launcher = helpers.launcher();
    streamer
        .rdp
        .set_source(FakeSessions::with(vec![rdp_session(3, "bob", 1)]));
    let whose = Arc::clone(&owners);
    streamer.owner_of = Arc::new(move |session| {
        let owners = whose.lock().unwrap();
        let (_, owner) = owners.iter().find(|(known, _)| known == session)?;
        owner.clone()
    });
    (streamer, helpers, consent, owners)
}

fn start(
    streamer: &mut DesktopCaptureStreamer,
    display: Option<DisplayId>,
) -> anyhow::Result<StartedDesktop> {
    streamer.start(config(8_000_000), display, sink().0)
}

fn not_accepted(error: anyhow::Error) -> Desktop {
    let NotAccepted(desktop) = error.downcast().expect("another failure");
    desktop
}

/// Lets the check of whose desktop is shown run now.
fn poll(streamer: &mut DesktopCaptureStreamer) -> Option<anyhow::Result<()>> {
    streamer.consent_checked = Instant::now() - Duration::from_secs(1);
    streamer.poll_ended()
}

#[test]
fn nothing_is_launched_in_a_remote_desktop_session_before_its_user_accepts() {
    let _answers = ANSWER_LOCK.blocking_lock();
    let (mut streamer, helpers, consent, _owners) = asking("rdp-gate");
    start(&mut streamer, None).unwrap();
    assert_eq!(streamer.access(DISPLAY), Access::Allowed);
    let desktop = Desktop {
        session: bob(),
        owner: sign_in("bob"),
    };
    assert_eq!(
        streamer.access(bobs_display()),
        Access::Ask(desktop.clone())
    );
    let launched = helpers.launched().len();
    let error = start(&mut streamer, Some(bobs_display())).err().unwrap();
    assert_eq!(not_accepted(error), desktop);
    assert_eq!(helpers.launched().len(), launched);

    // The console is still there to go back to, and Bob's once he accepts.
    start(&mut streamer, Some(DISPLAY)).unwrap();
    consent.record(&bob(), sign_in("bob"), Answer::Accepted);
    start(&mut streamer, Some(bobs_display())).unwrap();
    assert_eq!(streamer.selected_session, Some(3));
    assert!(poll(&mut streamer).is_none());
    assert_eq!(
        streamer.access(rdp_display_id(9, DisplayId(1))),
        Access::Gone
    );
}

#[test]
fn a_console_that_changes_hands_is_left_until_its_new_user_accepts() {
    let _answers = ANSWER_LOCK.blocking_lock();
    let (mut streamer, helpers, consent, owners) = asking("console-gate");
    start(&mut streamer, Some(DISPLAY)).unwrap();
    let input = streamer.input_controller();
    assert!(input.is_console_session());
    assert!(poll(&mut streamer).is_none());

    // Carol signs in at the console.
    owners.lock().unwrap()[0].1 = sign_in("carol");
    let error = poll(&mut streamer).expect("noticed").err().unwrap();
    assert_eq!(not_accepted(error).owner, sign_in("carol"));
    assert!(streamer.running.is_none());
    assert_eq!(input.switching().as_deref(), Some(HELD));
    assert!(!input.is_console_session());
    let launched = helpers.launched().len();
    assert!(start(&mut streamer, Some(DISPLAY)).is_err());
    assert_eq!(helpers.launched().len(), launched);

    // Nor while Windows doesn't say whose it is.
    owners.lock().unwrap()[0].1 = None;
    assert_eq!(
        not_accepted(start(&mut streamer, Some(DISPLAY)).err().unwrap()).owner,
        None
    );
    assert_eq!(helpers.launched().len(), launched);

    owners.lock().unwrap()[0].1 = sign_in("carol");
    consent.record(&DesktopSession::Console, sign_in("carol"), Answer::Accepted);
    start(&mut streamer, Some(DISPLAY)).unwrap();
    assert_eq!(input.switching(), None);
    assert!(input.is_console_session());
}

#[test]
fn the_sign_in_screen_is_shown_on_its_own_desktop_alone() {
    let _answers = ANSWER_LOCK.blocking_lock();
    let (mut streamer, helpers, _consent, owners) = asking("sign-in-gate");
    owners.lock().unwrap()[0].1 = Some(Owner::Nobody);
    start(&mut streamer, Some(DISPLAY)).unwrap();
    let running = streamer.running.as_ref().map(|running| running.target);
    assert_eq!(running, Some(DesktopTarget::Winlogon));
    assert_eq!(helpers.of_kind(Kind::Capture).len(), 1);
}

#[test]
fn a_session_shows_an_accepted_remote_desktop_when_the_console_is_not_one() {
    let _answers = ANSWER_LOCK.blocking_lock();
    let (mut streamer, _helpers, consent, owners) = asking("first-gate");
    owners.lock().unwrap()[0].1 = sign_in("carol");
    // The console's user is the one to ask.
    let error = start(&mut streamer, None).err().unwrap();
    assert_eq!(not_accepted(error).session, DesktopSession::Console);
    consent.record(&bob(), sign_in("bob"), Answer::Accepted);
    start(&mut streamer, None).unwrap();
    assert_eq!(streamer.selected_session, Some(3));
}
