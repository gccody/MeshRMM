//! What users of managed computers get from the Agent's tray: help requests
//! ([`help_requests`]), the self-service items they may run
//! ([`self_service`]), and what the tray shows ([`settings`]). See
//! docs/request-help.md.
//!
//! The engine keeps each connected Agent's [`Tray`] current: it sends it on
//! connecting ([`greeting`]) and again whenever it changes, because the
//! settings, an item, the device's name, company or tags, a help request or
//! an item owner's access changed. An Agent keeps the last one, so its tray
//! works offline.
//!
//! Everything an Agent passes on from a user is untrusted, as any program a
//! user runs can speak for them: the server takes an item's ID and decides
//! itself what it is and whether the device has it.
pub mod help_requests;
pub mod self_service;
pub mod settings;

use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use meshrmm_protocol_types::{AgentCommand, HelpRequestState, Tray};
use sea_query::{Expr, ExprTrait, Query};
use serde::Serialize;
use tokio::sync::{Notify, broadcast, broadcast::error::RecvError};

use self::{help_requests::HelpRequest, self_service::Offered, settings::TraySettings};
use crate::{
    auth::limits::RateLimiter,
    db::{self, Executor, tables::Agents},
    http::AppState,
    realtime::{Serializations, Shared, presence::PresenceEvent},
    targets,
};

/// Changes this close together are handled together.
const SETTLE: Duration = Duration::from_millis(200);
/// Trays an Agent was too far behind to take are sent again this often.
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Above this many devices named at once, every connected device is looked
/// at in one pass.
const MAX_DEVICE_SYNCS: usize = 200;
/// How long what every device's tray is made from is kept. Waking the
/// engine forgets it at once.
const CATALOG_FRESH: Duration = Duration::from_secs(15);
/// Changes a subscriber may fall behind by before it misses some.
const EVENT_BACKLOG: usize = 256;
/// The most new help requests a device may send an hour, whoever asks. Its
/// Agent allows each user fewer.
const REQUESTS_PER_HOUR: usize = 20;
/// The most self-service runs a device may ask for in ten minutes.
const RUNS_PER_TEN_MINUTES: usize = 30;

/// What the website's event socket sends about help requests, to users who
/// may see them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SupportEvent {
    /// A request came or changed.
    HelpRequest { request: Box<HelpRequest> },
}

#[derive(Debug, Clone)]
pub struct Engine {
    inner: Arc<Inner>,
    events: broadcast::Sender<Shared<SupportEvent>>,
    serializations: Serializations,
}

#[derive(Debug)]
struct Inner {
    wake: Notify,
    due: Mutex<Due>,
    /// A hash of the tray each connected device was last sent.
    sent: Mutex<HashMap<String, u64>>,
    catalog: Mutex<Kept>,
    requests: RateLimiter,
    runs: RateLimiter,
}

/// The catalog as last read.
#[derive(Debug, Default)]
struct Kept {
    read: Option<(Instant, Arc<Catalog>)>,
    /// Counts what woke the engine: a catalog read before a change isn't
    /// kept after it.
    changes: u64,
}

/// The devices whose tray may have changed.
#[derive(Debug, Default)]
struct Due {
    everyone: bool,
    devices: HashSet<String>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                wake: Notify::new(),
                due: Mutex::default(),
                sent: Mutex::default(),
                catalog: Mutex::default(),
                requests: RateLimiter::new(REQUESTS_PER_HOUR, Duration::from_secs(60 * 60)),
                runs: RateLimiter::new(RUNS_PER_TEN_MINUTES, Duration::from_secs(10 * 60)),
            }),
            events: broadcast::channel(EVENT_BACKLOG).0,
            serializations: Serializations::default(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Nothing panics while holding these locks, so a poisoned one is whole.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Engine {
    /// Help request events from now on, each serialised once for every
    /// event socket that sends it.
    pub fn subscribe(&self) -> broadcast::Receiver<Shared<SupportEvent>> {
        self.events.subscribe()
    }

    /// Looks at every connected device's tray again, soon.
    pub fn wake(&self) {
        {
            let mut kept = lock(&self.inner.catalog);
            kept.read = None;
            kept.changes += 1;
        }
        lock(&self.inner.due).everyone = true;
        self.inner.wake.notify_one();
    }

    /// Looks at the device's tray again, soon.
    pub fn device_changed(&self, device_id: &str) {
        lock(&self.inner.due).devices.insert(device_id.to_owned());
        self.inner.wake.notify_one();
    }

    fn publish(&self, request: HelpRequest) {
        // Nobody listening is fine.
        let _ = self.events.send(Shared::new(
            SupportEvent::HelpRequest {
                request: Box::new(request),
            },
            &self.serializations,
        ));
    }

    async fn catalog(&self, executor: &mut impl Executor) -> db::Result<Arc<Catalog>> {
        let changes = {
            let kept = lock(&self.inner.catalog);
            if let Some((read, catalog)) = &kept.read
                && read.elapsed() < CATALOG_FRESH
            {
                return Ok(Arc::clone(catalog));
            }
            kept.changes
        };
        let catalog = Arc::new(Catalog {
            settings: settings::load(executor).await?,
            items: self_service::offered(executor).await?,
        });
        let mut kept = lock(&self.inner.catalog);
        if kept.changes == changes {
            kept.read = Some((Instant::now(), Arc::clone(&catalog)));
        }
        drop(kept);
        Ok(catalog)
    }
}

/// What every device's tray is made from.
#[derive(Debug)]
struct Catalog {
    settings: Vec<TraySettings>,
    items: Vec<Offered>,
}

impl Catalog {
    fn tray(&self, device: &Device, requests: Vec<HelpRequestState>) -> Tray {
        let settings = settings::for_company(&self.settings, device.target.company_id.as_deref());
        Tray {
            help_requests: settings.help_requests,
            screenshots: settings.screenshots,
            show_device: settings.show_device,
            device_name: device.name.clone(),
            links: settings.links.clone(),
            items: self_service::for_device(&self.items, device)
                .map(Offered::listed)
                .collect(),
            requests,
        }
    }
}

/// A device, as its tray depends on it.
#[derive(Debug, Clone)]
pub(crate) struct Device {
    pub target: targets::Device,
    pub name: String,
    pub platform: Option<meshrmm_protocol_types::DevicePlatform>,
}

/// Every enrolled device, or only `only`.
async fn devices(executor: &mut impl Executor, only: Option<&str>) -> db::Result<Vec<Device>> {
    let mut select = Query::select();
    select
        .columns([Agents::Id, Agents::Name, Agents::Platform])
        .from(Agents::Table)
        .and_where(Expr::col(Agents::DeletionRequestedAt).is_null());
    if let Some(id) = only {
        select.and_where(Expr::col(Agents::Id).eq(id));
    }
    let mut named: HashMap<String, (String, String)> = executor
        .fetch_all::<(String, String, String), _>(&select)
        .await?
        .into_iter()
        .map(|(id, name, platform)| (id, (name, platform)))
        .collect();
    Ok(targets::devices(executor, only)
        .await?
        .into_iter()
        .filter_map(|target| {
            let (name, platform) = named.remove(&target.id)?;
            Some(Device {
                target,
                name,
                platform: meshrmm_protocol_types::DevicePlatform::parse(&platform),
            })
        })
        .collect())
}

/// The enrolled device `id`.
pub(crate) async fn device(executor: &mut impl Executor, id: &str) -> db::Result<Option<Device>> {
    Ok(devices(executor, Some(id)).await?.into_iter().next())
}

fn fingerprint(tray: &Tray) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tray.hash(&mut hasher);
    hasher.finish()
}

/// Runs the engine until the returned task is aborted.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut presence = state.presence.subscribe();
        let mut access = state.presence.access_changes();
        let mut retry = tokio::time::interval(RETRY_INTERVAL);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // What of each device its tray depends on, as presence last told: it
        // tells of much more, such as a device going offline.
        let mut known: HashMap<String, u64> = HashMap::new();
        loop {
            tokio::select! {
                () = state.support.inner.wake.notified() => {}
                _ = retry.tick() => {}
                // An item's owner may have lost or regained the access it
                // runs with.
                Ok(()) = access.changed() => state.support.wake(),
                event = presence.recv() => match event {
                    Ok(event) => {
                        note(&state.support, &mut known, &event);
                        if lock(&state.support.inner.due).is_empty() {
                            continue;
                        }
                    }
                    Err(RecvError::Lagged(_)) => state.support.wake(),
                    Err(RecvError::Closed) => return,
                },
            }
            if lock(&state.support.inner.due).is_empty() {
                continue;
            }
            tokio::time::sleep(SETTLE).await;
            let due = std::mem::take(&mut *lock(&state.support.inner.due));
            if let Err(error) = sync(&state, &due).await {
                tracing::warn!(%error, "could not update the devices' trays");
                // Kept for the next pass, at the latest the next retry.
                let mut kept = lock(&state.support.inner.due);
                kept.everyone |= due.everyone;
                kept.devices.extend(due.devices);
            }
        }
    })
}

impl Due {
    fn is_empty(&self) -> bool {
        !self.everyone && self.devices.is_empty()
    }
}

fn note(engine: &Engine, known: &mut HashMap<String, u64>, event: &PresenceEvent) {
    match event {
        PresenceEvent::AgentUpsert { agent, .. } => {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            (&agent.name, &agent.company_id, &agent.tag_ids).hash(&mut hasher);
            let facts = hasher.finish();
            if known.insert(agent.id.clone(), facts) != Some(facts) {
                lock(&engine.inner.due).devices.insert(agent.id.clone());
            }
        }
        PresenceEvent::AgentDeleted { agent_id, .. } => {
            known.remove(agent_id);
        }
        // Items lose a deleted tag or company from their targets.
        PresenceEvent::TagDeleted { .. } | PresenceEvent::CompanyDeleted { .. } => engine.wake(),
        PresenceEvent::Snapshot { .. }
        | PresenceEvent::TagUpsert { .. }
        | PresenceEvent::CompanyUpsert { .. } => {}
    }
}

/// Sends the due connected devices whose tray changed their new one.
async fn sync(state: &AppState, due: &Due) -> db::Result<()> {
    let connected = state.agents.connected();
    lock(&state.support.inner.sent).retain(|device_id, _| connected.contains(device_id));
    let database = &mut &state.database;
    if due.everyone || due.devices.len() > MAX_DEVICE_SYNCS {
        let catalog = state.support.catalog(database).await?;
        let mut requests = help_requests::states(database, None).await?;
        for device in devices(database, None).await? {
            if connected.contains(&device.target.id) {
                let requests = requests.remove(&device.target.id).unwrap_or_default();
                offer(state, &device.target.id, catalog.tray(&device, requests));
            }
        }
        return Ok(());
    }
    for device_id in due.devices.intersection(&connected) {
        if let Some(tray) = tray(state, device_id).await? {
            offer(state, device_id, tray);
        }
    }
    Ok(())
}

async fn tray(state: &AppState, device_id: &str) -> db::Result<Option<Tray>> {
    let database = &mut &state.database;
    let catalog = state.support.catalog(database).await?;
    let Some(device) = device(database, device_id).await? else {
        return Ok(None);
    };
    let requests = help_requests::states(database, Some(device_id))
        .await?
        .remove(device_id)
        .unwrap_or_default();
    Ok(Some(catalog.tray(&device, requests)))
}

/// Sends the connected device its tray unless it has that one.
fn offer(state: &AppState, device_id: &str, tray: Tray) {
    let made = fingerprint(&tray);
    if lock(&state.support.inner.sent).get(device_id) == Some(&made) {
        return;
    }
    let command = AgentCommand::SetTray {
        tray: Box::new(tray),
    };
    match state.agents.send(device_id, command) {
        Ok(()) => {
            lock(&state.support.inner.sent).insert(device_id.to_owned(), made);
        }
        // Too far behind to take it now: the next pass tries again.
        Err(crate::realtime::Unsent::Full) => {
            lock(&state.support.inner.due)
                .devices
                .insert(device_id.to_owned());
        }
        // It gets its tray when it connects.
        Err(crate::realtime::Unsent::Offline) => {}
    }
}

/// The tray to send an Agent that just connected.
pub async fn greeting(state: &AppState, device_id: &str) -> db::Result<Option<AgentCommand>> {
    // A new connection has none; a pass while this reads may queue it one,
    // which it gets after this.
    lock(&state.support.inner.sent).remove(device_id);
    let Some(tray) = tray(state, device_id).await? else {
        return Ok(None);
    };
    lock(&state.support.inner.sent)
        .entry(device_id.to_owned())
        .or_insert_with(|| fingerprint(&tray));
    Ok(Some(AgentCommand::SetTray {
        tray: Box::new(tray),
    }))
}
