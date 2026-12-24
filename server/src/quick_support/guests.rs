//! The guests connected to this server, and what is sent to them.
//!
//! They are kept apart from the Agents of enrolled devices
//! ([`crate::realtime::AgentHub`]): a guest's connection takes only
//! [`QuickSupportCommand`]s, and no route for devices can name one.
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use meshrmm_protocol_types::QuickSupportCommand;
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::realtime::Unsent;

/// Messages waiting for a slow guest before it counts as gone.
const BACKLOG: usize = 16;

#[derive(Debug, Clone, Default)]
pub struct Guests {
    inner: Arc<Mutex<HashMap<String, Guest>>>,
    next_connection: Arc<AtomicU64>,
}

#[derive(Debug)]
struct Guest {
    connection: Option<Registered>,
    /// When it was last connected, or first missed after a restart.
    seen: Instant,
    /// When a technician was last connected to it.
    used: Instant,
    /// The remote session its user last answered for.
    answered: Option<String>,
}

#[derive(Debug)]
struct Registered {
    number: u64,
    sender: mpsc::Sender<QuickSupportCommand>,
    /// Ends the connection once this registration is gone, though a
    /// [`Place`] may still hold a sender.
    _registered: DropGuard,
}

impl Guest {
    /// Its connection, if that is still the one numbered `number`.
    fn connection(&self, number: u64) -> Option<&Registered> {
        self.connection
            .as_ref()
            .filter(|connection| connection.number == number)
    }

    fn new(now: Instant) -> Self {
        Self {
            connection: None,
            seen: now,
            used: now,
            answered: None,
        }
    }

    /// Tells the guest its support session is over.
    fn end(self, reason: &str) {
        if let Some(connection) = self.connection {
            let _ = connection.sender.try_send(QuickSupportCommand::End {
                reason: reason.to_owned(),
            });
        }
    }
}

/// How long a guest has been away, and without a technician.
#[derive(Debug, Clone, Copy)]
pub struct Idle {
    pub offline: std::time::Duration,
    pub unused: std::time::Duration,
}

/// A guest's connection. Dropping it marks the guest offline, unless a newer
/// one replaced it.
#[derive(Debug)]
pub struct Connection {
    id: String,
    number: u64,
    guests: Guests,
    commands: mpsc::Receiver<QuickSupportCommand>,
    ended: CancellationToken,
}

impl Connection {
    /// What to send the guest next. `None` once a newer connection replaced
    /// this one or the support session is over, after what was queued by
    /// then: the last of it says why it is over. Cancel safe.
    pub async fn next_command(&mut self) -> Option<QuickSupportCommand> {
        tokio::select! {
            biased;
            command = self.commands.recv() => command,
            () = self.ended.cancelled() => None,
        }
    }

    pub fn is_current(&self) -> bool {
        self.guests
            .lock()
            .get(&self.id)
            .is_some_and(|guest| guest.connection(self.number).is_some())
    }

    /// Ends the support session for this connection, unless a newer one
    /// replaced it: that finds out for itself.
    pub fn end(&self, reason: &str) {
        let mut guests = self.guests.lock();
        if guests
            .get(&self.id)
            .is_some_and(|guest| guest.connection(self.number).is_some())
            && let Some(guest) = guests.remove(&self.id)
        {
            guest.end(reason);
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(guest) = self.guests.lock().get_mut(&self.id)
            && guest.connection(self.number).is_some()
        {
            guest.connection = None;
            guest.seen = Instant::now();
        }
    }
}

/// A place held in the backlog of one of a guest's connections.
#[derive(Debug)]
pub struct Place {
    permit: mpsc::OwnedPermit<QuickSupportCommand>,
    id: String,
    number: u64,
    guests: Guests,
}

impl Place {
    /// Queues `command`. Returns false if the connection closed or a newer
    /// one replaced it since the place was held.
    pub fn send(self, command: QuickSupportCommand) -> bool {
        // Held while it is queued, so the connection can't be replaced
        // between the two.
        let guests = self.guests.lock();
        let current = guests
            .get(&self.id)
            .and_then(|guest| guest.connection(self.number))
            .is_some_and(|connection| !connection.sender.is_closed());
        if current {
            self.permit.send(command);
        }
        current
    }
}

impl Guests {
    /// Registers a connection of the support session `id`, replacing any
    /// earlier one.
    pub fn connect(&self, id: &str) -> Connection {
        let number = self.next_connection.fetch_add(1, Ordering::Relaxed);
        let (sender, commands) = mpsc::channel(BACKLOG);
        let ended = CancellationToken::new();
        self.lock()
            .entry(id.to_owned())
            .or_insert_with(|| Guest::new(Instant::now()))
            .connection = Some(Registered {
            number,
            sender,
            _registered: ended.clone().drop_guard(),
        });
        Connection {
            id: id.to_owned(),
            number,
            guests: self.clone(),
            commands,
            ended,
        }
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.sender(id).is_some()
    }

    /// The guest's connection: its number and how to reach it.
    fn sender(&self, id: &str) -> Option<(u64, mpsc::Sender<QuickSupportCommand>)> {
        self.lock()
            .get(id)?
            .connection
            .as_ref()
            .filter(|connection| !connection.sender.is_closed())
            .map(|connection| (connection.number, connection.sender.clone()))
    }

    pub fn reserve(&self, id: &str) -> Result<Place, Unsent> {
        let (number, sender) = self.sender(id).ok_or(Unsent::Offline)?;
        match sender.try_reserve_owned() {
            Ok(permit) => Ok(Place {
                permit,
                id: id.to_owned(),
                number,
                guests: self.clone(),
            }),
            Err(mpsc::error::TrySendError::Full(_)) => Err(Unsent::Full),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(Unsent::Offline),
        }
    }

    /// Queues `command` if the guest is connected and keeping up. Returns
    /// whether it was queued.
    pub fn send(&self, id: &str, command: QuickSupportCommand) -> bool {
        self.lock()
            .get(id)
            .and_then(|guest| guest.connection.as_ref())
            .is_some_and(|connection| connection.sender.try_send(command).is_ok())
    }

    /// Records that the guest's user answered for `session_id`. Returns
    /// whether it is the first answer.
    pub fn answered(&self, id: &str, session_id: &str) -> bool {
        let mut guests = self.lock();
        let Some(guest) = guests.get_mut(id) else {
            return false;
        };
        if guest.answered.as_deref() == Some(session_id) {
            return false;
        }
        guest.answered = Some(session_id.to_owned());
        true
    }

    /// How long the guest has been idle, given whether a technician has a
    /// remote session with it at `now`.
    pub fn idle(&self, id: &str, in_session: bool, now: Instant) -> Idle {
        let mut guests = self.lock();
        let guest = guests
            .entry(id.to_owned())
            .or_insert_with(|| Guest::new(now));
        if guest
            .connection
            .as_ref()
            .is_some_and(|connection| !connection.sender.is_closed())
        {
            guest.seen = now;
        }
        if in_session {
            guest.used = now;
        }
        Idle {
            offline: now.saturating_duration_since(guest.seen),
            unused: now.saturating_duration_since(guest.used),
        }
    }

    /// Tells the guest its support session is over, and forgets it.
    pub fn end(&self, id: &str, reason: &str) {
        if let Some(guest) = self.lock().remove(id) {
            guest.end(reason);
        }
    }

    /// Every support session a guest was seen for.
    pub fn ids(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Guest>> {
        // The map stays consistent even if a holder panicked.
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn a_new_connection_replaces_the_old_one() {
        let guests = Guests::default();
        assert!(!guests.is_connected("a"));
        let mut old = guests.connect("a");
        let mut new = guests.connect("a");
        assert!(!old.is_current() && new.is_current());
        assert!(guests.send("a", QuickSupportCommand::OfferEnrollment));
        assert_eq!(old.next_command().await, None);
        assert_eq!(
            new.next_command().await,
            Some(QuickSupportCommand::OfferEnrollment)
        );
        // The old one going away leaves the new one connected.
        drop(old);
        assert!(guests.is_connected("a"));
        drop(new);
        assert!(!guests.is_connected("a"));
        assert!(!guests.send("a", QuickSupportCommand::OfferEnrollment));
    }

    #[tokio::test]
    async fn a_place_held_on_a_replaced_connection_reaches_no_one() {
        let guests = Guests::default();
        let mut old = guests.connect("a");
        let place = guests.reserve("a").unwrap();
        let mut new = guests.connect("a");
        // Even while the place is held, the old connection ends.
        assert_eq!(old.next_command().await, None);
        assert!(!place.send(QuickSupportCommand::OfferEnrollment));

        // One whose support session is over hears why, and then ends, too.
        let place = guests.reserve("a").unwrap();
        old.end("Replaced.");
        assert!(new.is_current(), "only a connection's own end counts");
        new.end("Over.");
        assert!(!place.send(QuickSupportCommand::OfferEnrollment));
        assert_eq!(
            new.next_command().await,
            Some(QuickSupportCommand::End {
                reason: "Over.".to_owned()
            })
        );
        assert_eq!(new.next_command().await, None);
        assert!(!guests.is_connected("a"));
    }

    #[test]
    fn idle_time_counts_from_the_last_connection_and_session() {
        let guests = Guests::default();
        let connection = guests.connect("a");
        let start = Instant::now();
        let later = start + Duration::from_secs(600);
        let idle = guests.idle("a", false, later);
        assert_eq!(idle.offline, Duration::ZERO);
        assert!(idle.unused >= Duration::from_secs(599));
        assert_eq!(guests.idle("a", true, later).unused, Duration::ZERO);
        drop(connection);
        let gone = guests.idle("a", true, Instant::now() + Duration::from_secs(120));
        assert!(gone.offline >= Duration::from_secs(119));
    }

    #[test]
    fn an_answer_counts_once_per_session() {
        let guests = Guests::default();
        assert!(!guests.answered("a", "1"));
        let _connection = guests.connect("a");
        assert!(guests.answered("a", "1"));
        assert!(!guests.answered("a", "1"));
        assert!(guests.answered("a", "2"));
    }
}
