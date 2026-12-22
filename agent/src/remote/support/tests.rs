use std::time::{Duration, Instant};

use meshrmm_protocol::{HelpRequestState, SelfServiceItem};
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;

const NOW: i64 = 1_800_000_000_000;
const WAIT: Duration = Duration::from_millis(0);

struct Hub {
    support: Arc<Support>,
    outbox: Arc<Outbox>,
    asked: UnboundedReceiver<SelfServiceRequest>,
}

fn hub(file: Option<PathBuf>) -> Hub {
    let outbox = Arc::new(Outbox::in_memory());
    let (asks, asked) = tokio::sync::mpsc::unbounded_channel();
    let support = Arc::new(Support::open(Arc::clone(&outbox), asks, file));
    support.set_online(true);
    Hub {
        support,
        outbox,
        asked,
    }
}

fn tray(requests: Vec<HelpRequestState>) -> Tray {
    Tray {
        help_requests: true,
        screenshots: true,
        show_device: true,
        device_name: "PC-1".into(),
        links: Vec::new(),
        items: vec![SelfServiceItem {
            id: "fix".into(),
            name: "Fix it".into(),
            description: String::new(),
        }],
        requests,
    }
}

fn state(id: &str, status: HelpRequestStatus, claimed_by: Option<&str>) -> HelpRequestState {
    HelpRequestState {
        id: id.into(),
        status,
        claimed_by: claimed_by.map(Into::into),
    }
}

/// A user's connected tray.
struct Seat {
    handle: TrayHandle,
    messages: mpsc::Receiver<ToTray>,
}

impl Hub {
    fn seat(&self, id: &str, sign_in: Option<&str>) -> Seat {
        let (sender, messages) = mpsc::sync_channel(100);
        let user = DeviceUser {
            id: id.into(),
            name: format!("user {id}"),
        };
        let handle = self
            .support
            .connect(user, sign_in.map(Into::into), sender)
            .unwrap();
        Seat { handle, messages }
    }

    fn receive(&self, seat: &Seat, message: FromTray, now: i64) {
        self.support
            .receive(seat.handle.id, message, now, Instant::now());
    }

    /// Asks for help. Returns the service's answer.
    fn ask(&self, seat: &Seat, now: i64) -> Result<(), String> {
        seat.drain();
        self.receive(
            seat,
            FromTray::Ask {
                message: "Help".into(),
                screenshot: None,
            },
            now,
        );
        seat.drain()
            .into_iter()
            .find_map(|message| match message {
                ToTray::Answer(answer) => Some(answer),
                _ => None,
            })
            .expect("every request is answered")
    }

    /// The report waiting to be delivered.
    fn report(&self) -> Option<(String, HelpRequestReport)> {
        match self.outbox.take(WAIT)? {
            Final::HelpRequest { request_id, report } => Some((request_id, report)),
            other => panic!("something else was sent: {other:?}"),
        }
    }
}

impl Seat {
    fn drain(&self) -> Vec<ToTray> {
        self.messages.try_iter().collect()
    }

    fn notices(&self) -> Vec<String> {
        self.drain()
            .into_iter()
            .filter_map(|message| match message {
                ToTray::Notice { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    fn menu(&self) -> Option<Menu> {
        self.drain()
            .into_iter()
            .rev()
            .find_map(|message| match message {
                ToTray::Menu(menu) => Some(menu),
                _ => None,
            })
    }
}

#[test]
fn only_the_users_own_open_request_and_sign_in_let_a_technician_in() {
    let hub = hub(None);
    hub.support.set_tray(tray(vec![]), NOW);
    let ada = hub.seat("1", Some("first"));
    hub.ask(&ada, NOW).unwrap();
    let (id, _) = hub.report().unwrap();
    let approves = |console: Option<&str>, now| hub.support.approves_for(&id, console, now);

    assert!(approves(Some("first"), NOW));
    // Another user, a later sign-in or nobody on the console.
    assert!(!approves(Some("second"), NOW));
    assert!(!approves(None, NOW));
    // Another request, such as one made up.
    assert!(!hub.support.approves_for("other", Some("first"), NOW));
    // For a limited time, and not with a clock set back.
    let longest = i64::try_from(HELP_APPROVAL_SECONDS).unwrap() * 1000;
    assert!(approves(Some("first"), NOW + longest));
    assert!(!approves(Some("first"), NOW + longest + 1));
    assert!(!approves(Some("first"), NOW - 1));
    // While a technician has it, and not once it is closed.
    let claimed = state(&id, HelpRequestStatus::Claimed, Some("Grace"));
    hub.support.set_tray(tray(vec![claimed]), NOW);
    assert!(approves(Some("first"), NOW));
    let closed = state(&id, HelpRequestStatus::Closed, Some("Grace"));
    hub.support.set_tray(tray(vec![closed]), NOW);
    assert!(!approves(Some("first"), NOW));
    // The server can't open it again.
    let open = state(&id, HelpRequestStatus::Open, None);
    hub.support.set_tray(tray(vec![open]), NOW);
    assert!(!approves(Some("first"), NOW));
}

#[test]
fn a_request_from_an_unknown_sign_in_never_lets_a_technician_in() {
    let hub = hub(None);
    hub.support.set_tray(tray(vec![]), NOW);
    let ada = hub.seat("1", None);
    hub.ask(&ada, NOW).unwrap();
    let (id, _) = hub.report().unwrap();
    assert!(!hub.support.approves_for(&id, None, NOW));
    assert!(!hub.support.approves_for(&id, Some("first"), NOW));
}

#[test]
fn users_neither_see_nor_cancel_each_others_requests() {
    let hub = hub(None);
    hub.support.set_tray(tray(vec![]), NOW);
    let (ada, eve) = (hub.seat("1", Some("a")), hub.seat("2", Some("e")));
    eve.drain();
    hub.ask(&ada, NOW).unwrap();
    let (id, _) = hub.report().unwrap();
    hub.receive(&eve, FromTray::Cancel, NOW);
    assert!(hub.report().is_none(), "nothing was cancelled");
    assert!(hub.support.approves_for(&id, Some("a"), NOW));
    let claimed = state(&id, HelpRequestStatus::Claimed, Some("Grace"));
    hub.support.set_tray(tray(vec![claimed]), NOW);
    assert_eq!(eve.drain(), [], "the other user hears nothing");
    assert_eq!(
        ada.menu().unwrap().help,
        Help::Asked("Grace is helping you".into())
    );
}

#[test]
fn the_user_hears_how_their_request_goes_and_can_cancel_it() {
    let hub = hub(None);
    hub.support.set_tray(tray(vec![]), NOW);
    let ada = hub.seat("1", Some("a"));
    assert_eq!(ada.menu().unwrap().help, Help::Ready);
    hub.ask(&ada, NOW).unwrap();
    let (id, report) = hub.report().unwrap();
    assert_eq!((report.message.as_str(), report.cancelled), ("Help", false));
    hub.support.delivered(&id, true, NOW);
    assert!(ada.notices()[0].contains("received"));
    let claimed = state(&id, HelpRequestStatus::Claimed, Some("Grace"));
    hub.support.set_tray(tray(vec![claimed.clone()]), NOW);
    assert!(ada.notices()[0].starts_with("Grace took your request"));
    // The same again isn't news.
    hub.support.set_tray(tray(vec![claimed]), NOW);
    assert_eq!(ada.drain(), []);

    hub.receive(&ada, FromTray::Cancel, NOW);
    let (cancelled, report) = hub.report().unwrap();
    assert_eq!((cancelled, report.cancelled), (id.clone(), true));
    assert!(!hub.support.approves_for(&id, Some("a"), NOW));
    assert_eq!(ada.menu().unwrap().help, Help::Ready);

    // One the server forgot is over; one it never listed may be on its way.
    hub.ask(&ada, NOW).unwrap();
    let (id, _) = hub.report().unwrap();
    hub.support.set_tray(tray(vec![]), NOW);
    assert!(hub.support.approves_for(&id, Some("a"), NOW));
    let open = state(&id, HelpRequestStatus::Open, None);
    hub.support.set_tray(tray(vec![open]), NOW);
    ada.drain();
    hub.support.set_tray(tray(vec![]), NOW);
    assert_eq!(ada.notices(), ["Your request for help was closed."]);
    assert!(!hub.support.approves_for(&id, Some("a"), NOW));
}

#[test]
fn asking_is_limited_and_checked() {
    let hub = hub(None);
    hub.support.set_tray(tray(vec![]), NOW);
    let ada = hub.seat("1", Some("a"));
    for _ in 0..REQUESTS_PER_HOUR {
        hub.ask(&ada, NOW).unwrap();
        assert!(hub.ask(&ada, NOW).is_err(), "one at a time");
        hub.receive(&ada, FromTray::Cancel, NOW);
    }
    assert!(hub.ask(&ada, NOW).is_err(), "too many in an hour");
    // Another tray of theirs changes nothing; another user can still ask.
    assert!(hub.ask(&hub.seat("1", Some("b")), NOW).is_err());
    assert!(hub.ask(&hub.seat("2", Some("c")), NOW).is_ok());
    assert!(hub.ask(&ada, NOW + HOUR_MS).is_ok());

    let eve = hub.seat("3", Some("e"));
    for (message, screenshot) in [
        (String::new(), None),
        ("a".repeat(100_000), None),
        ("Help".to_owned(), Some(b"MZ not a picture".to_vec())),
    ] {
        eve.drain();
        hub.receive(
            &eve,
            FromTray::Ask {
                message,
                screenshot,
            },
            NOW,
        );
        assert!(matches!(eve.drain()[..], [ToTray::Answer(Err(_))]));
    }
    // Turned off by an administrator.
    hub.support.set_tray(
        Tray {
            help_requests: false,
            ..tray(vec![])
        },
        NOW,
    );
    assert!(hub.ask(&eve, NOW).is_err());
}

#[test]
fn a_picture_is_dropped_when_pictures_are_off() {
    let hub = hub(None);
    let jpeg = vec![0xff, 0xd8, 0xff, 0xe0];
    for (screenshots, id) in [(true, "1"), (false, "2")] {
        hub.support.set_tray(
            Tray {
                screenshots,
                ..tray(vec![])
            },
            NOW,
        );
        let seat = hub.seat(id, None);
        let ask = FromTray::Ask {
            message: "Help".into(),
            screenshot: Some(jpeg.clone()),
        };
        hub.receive(&seat, ask, NOW);
        assert_eq!(hub.report().unwrap().1.screenshot.is_some(), screenshots);
    }
}

#[test]
fn a_user_has_only_so_many_trays() {
    let hub = hub(None);
    let mut seats: Vec<_> = (0..TRAYS_PER_USER).map(|_| hub.seat("1", None)).collect();
    let connect = || {
        let (sender, _) = mpsc::sync_channel(1);
        let user = DeviceUser {
            id: "1".into(),
            name: "ada".into(),
        };
        hub.support.connect(user, None, sender)
    };
    assert!(connect().is_err());
    seats.pop();
    assert!(connect().is_ok());
}

#[test]
fn users_run_only_offered_items_one_at_a_time_and_not_too_many() {
    let mut hub = hub(None);
    hub.support.set_tray(tray(vec![]), NOW);
    let ada = hub.seat("1", None);
    ada.drain();
    hub.receive(&ada, FromTray::Run("other".into()), NOW);
    assert!(hub.asked.try_recv().is_err(), "an item nobody approved");
    assert!(ada.notices()[0].contains("isn't available"));
    for _ in 0..RUNS_PER_TEN_MINUTES {
        hub.receive(&ada, FromTray::Run("fix".into()), NOW);
        let request = hub.asked.try_recv().unwrap();
        assert_eq!((request.item_id.as_str(), &*request.user.id), ("fix", "1"));
        hub.receive(&ada, FromTray::Run("fix".into()), NOW);
        assert!(hub.asked.try_recv().is_err(), "one at a time");
        ada.drain();
        let run = SelfServiceRun {
            request_id: request.request_id,
            user: request.user,
            name: "Fix it".into(),
        };
        hub.support.started(&run);
        hub.support.finished(&run, true);
        assert_eq!(
            ada.notices(),
            ["“Fix it” is running…", "“Fix it” finished."]
        );
    }
    hub.receive(&ada, FromTray::Run("fix".into()), NOW);
    assert!(hub.asked.try_recv().is_err(), "too many");

    // Offline, nothing waits to run later.
    let eve = hub.seat("2", None);
    hub.support.set_online(false);
    hub.receive(&eve, FromTray::Run("fix".into()), NOW);
    hub.support.set_online(true);
    assert!(hub.asked.try_recv().is_err());
    // One the server never answers is given up on.
    hub.receive(&eve, FromTray::Run("fix".into()), NOW);
    eve.drain();
    let later = Instant::now() + RUN_ANSWER + Duration::from_secs(1);
    hub.support.check(NOW, later, None);
    assert!(eve.notices()[0].contains("has not started"));
    hub.receive(&eve, FromTray::Run("fix".into()), NOW);
    let request = hub.asked.try_recv().and_then(|_| hub.asked.try_recv());
    let request = request.unwrap();
    eve.drain();
    hub.support.refused(&request.request_id, "Not now.");
    assert_eq!(eve.notices(), ["Not now."]);
}

#[test]
fn requests_and_the_menu_outlive_the_agent() {
    let directory = std::env::temp_dir().join(format!("meshrmm-tray-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join(FILE);
    let id = {
        let hub = hub(Some(file.clone()));
        hub.support.set_tray(tray(vec![]), NOW);
        hub.support.set_online(false);
        let ada = hub.seat("1", Some("a"));
        hub.ask(&ada, NOW).unwrap();
        hub.report().unwrap().0
    };
    let kept = std::fs::read_to_string(&file).unwrap();
    assert!(!kept.contains("Help\""), "what the user wrote is not in it");
    let again = hub(Some(file));
    assert!(again.support.approves_for(&id, Some("a"), NOW));
    let menu = again.seat("1", Some("b")).menu().unwrap();
    assert!(matches!(menu.help, Help::Asked(_)));
    assert_eq!(menu.items.len(), 1);
    // Never delivered: the outbox gave up on it.
    let much_later = NOW + super::super::outbox::MAX_AGE_MS + 1;
    let ada = again.seat("1", Some("b"));
    ada.drain();
    again.support.check(much_later, Instant::now(), None);
    assert_eq!(ada.notices(), [NOT_SENT]);
    std::fs::remove_dir_all(directory).unwrap();
}
