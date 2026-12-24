//! Wake-on-LAN: waking offline devices through online devices on their
//! network. See docs/wake-on-lan.md.
//!
//! A wake request is recorded for each device woken, by a user or as its
//! part of a job, with the hardware addresses it is woken by and its relays
//! ([`relays`]), or, when it has none, why. Each relay is asked over its
//! control connection to broadcast the magic packets on the subnets it
//! shares with the device, and reports what it did; a relay that hasn't
//! reported after [`REPORT_WINDOW_MS`] failed. The request is `sent` once
//! any relay sent the packets and `failed` once none could. A device whose
//! Agent connects within [`ONLINE_WINDOW_MS`] of being sent the packets
//! counts as woken (`online_at`), which is how jobs tell that it worked.
//!
//! The relays are chosen from the devices the database finds on the
//! subnets that hold the devices' last addresses ([`neighbours`], by
//! `device_ip_addresses.network`), and of those, the ones online then, so
//! the work follows the devices woken and their neighbours rather than the
//! fleet. Planning reads everything before the request's transaction
//! begins, and the packets are sent once it commits.
pub mod relays;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::Ipv4Addr,
    sync::Arc,
    time::Duration,
};

use meshrmm_protocol_types::{
    AdapterKind, AgentCommand, MAX_WAKE_MAC_ADDRESSES, MAX_WAKE_PACKETS, MAX_WAKE_PREFIX_LENGTH,
    MIN_WAKE_PREFIX_LENGTH, SystemInfo, WakePacket, WakePacketResult, clean_text, parse_mac,
};
use sea_query::{Cond, Expr, ExprTrait, LockType, Order, Query};
use serde::Serialize;
use serde_json::json;
use tokio::sync::broadcast;

use self::relays::{Address, Candidate, Chosen};
use crate::{
    audit::{self, Actor, Target as AuditTarget},
    automation::jobs::{self, Changed, RunTable},
    db::{
        self, Executor,
        tables::{Agents, DeviceIpAddresses, DeviceSystemInfo, Users, WakeRelays, WakeRequests},
    },
    http::AppState,
    realtime::Unsent,
    time::{MINUTE_MS, SECOND_MS, now_ms},
    users::new_id,
};

/// The most relays a device is woken through.
pub const MAX_RELAYS: usize = 3;
/// How long relays get to report what they sent.
pub const REPORT_WINDOW_MS: i64 = 15 * SECOND_MS;
/// How often requests whose relays are overdue are looked for.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// How soon after its packets a device must come online to count as woken.
pub const ONLINE_WINDOW_MS: i64 = 10 * MINUTE_MS;
/// The most devices one request wakes.
pub const MAX_DEVICES: usize = 200;
/// Relays' errors are cut to this many characters.
const MAX_ERROR_CHARS: usize = 300;
/// Changes a waiter may fall behind by before it looks again anyway.
const CHANGE_BACKLOG: usize = 256;
/// Rows per query.
const CHUNK: usize = 400;
/// The most addresses one statement reads when looking up the devices on a
/// wake's subnets. A subnet with more is read in several pages, all of it:
/// this bounds each statement, not what is read.
pub const NEIGHBOURS_PAGE: usize = 400;

/// Announces wake requests whose relays reported, for requests that wait
/// for them.
#[derive(Debug, Clone)]
pub struct Engine {
    changes: broadcast::Sender<Arc<str>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            changes: broadcast::channel(CHANGE_BACKLOG).0,
        }
    }
}

impl Engine {
    /// The IDs of wake requests as their relays report.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.changes.subscribe()
    }

    fn changed(&self, wake_id: &str) {
        // Nobody waiting is fine.
        let _ = self.changes.send(wake_id.into());
    }
}

/// Where a wake request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Relays haven't all reported.
    Sending,
    /// At least one relay sent the packets.
    Sent,
    /// No relay could send them.
    Failed,
    /// There was no relay, or nothing to wake the device by.
    NoRelay,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::NoRelay => "no_relay",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "sending" => Some(Self::Sending),
            "sent" => Some(Self::Sent),
            "failed" => Some(Self::Failed),
            "no_relay" => Some(Self::NoRelay),
            _ => None,
        }
    }
}

/// What one relay did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayStatus {
    Pending,
    Sent,
    Failed,
}

impl RelayStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sent => "sent",
            Self::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "sent" => Some(Self::Sent),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// A wake request, as the API returns it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Wake {
    pub id: String,
    pub device_id: String,
    /// `None` once the device is gone.
    pub device_name: Option<String>,
    pub status: Status,
    /// Why there is no relay, or that every relay failed. Those who may see
    /// the relays are told why they failed too: [`Wake::explain_failure`].
    pub detail: Option<String>,
    pub mac_addresses: Vec<String>,
    /// The user who asked, or whose access the policy ran with.
    pub requested_by: String,
    pub job_id: Option<String>,
    pub created_at: i64,
    /// When the device came online afterwards, if it did in time.
    pub online_at: Option<i64>,
    /// Until when the device coming online counts as woken.
    pub watch_until: i64,
    pub relays: Vec<Relay>,
}

impl Wake {
    /// Adds why each of `relays` failed to a failed request's detail. Call it
    /// once the relays the caller may not see are gone: a relay can be
    /// another company's device, and its name isn't theirs to know.
    pub fn explain_failure(&mut self) {
        if self.status != Status::Failed || self.relays.is_empty() {
            return;
        }
        let reasons = self
            .relays
            .iter()
            .map(|relay| {
                let error = relay.error.as_deref().unwrap_or("failed");
                format!("{}: {error}", relay.name)
            })
            .collect::<Vec<_>>()
            .join("; ");
        self.detail = Some(format!("{ALL_FAILED} {reasons}"));
    }
}

/// One relay of a wake request, on one subnet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Relay {
    pub device_id: String,
    pub name: String,
    pub broadcast: String,
    pub prefix_length: i64,
    pub status: RelayStatus,
    /// The relay's address it sent from.
    pub source_address: Option<String>,
    pub error: Option<String>,
    pub reported_at: Option<i64>,
}

/// What waking a device takes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    device_name: String,
    mac_addresses: Vec<String>,
    relays: Vec<Chosen>,
    /// Why it can't be woken, when it can't.
    problem: Option<String>,
}

#[derive(sqlx::FromRow)]
struct TargetRow {
    id: String,
    name: String,
    company_id: Option<String>,
    public_ip: Option<String>,
    details: Option<String>,
}

/// The hardware addresses to wake a device by, wired adapters first:
/// every adapter's but virtual ones', which no packet wakes.
fn wake_addresses(info: &SystemInfo) -> Vec<String> {
    let rank = |kind: AdapterKind| match kind {
        AdapterKind::Ethernet => 0,
        AdapterKind::Other => 1,
        AdapterKind::Wireless => 2,
        AdapterKind::Virtual => 3,
    };
    let mut adapters = info
        .network
        .adapters
        .iter()
        .filter(|adapter| adapter.kind != AdapterKind::Virtual)
        .collect::<Vec<_>>();
    adapters.sort_by_key(|adapter| rank(adapter.kind));
    let mut seen = HashSet::new();
    adapters
        .into_iter()
        .filter_map(|adapter| {
            let mac = parse_mac(adapter.mac_address.as_deref()?)?;
            seen.insert(mac).then(|| {
                mac.iter()
                    .map(|byte| format!("{byte:02X}"))
                    .collect::<Vec<_>>()
                    .join(":")
            })
        })
        .take(MAX_WAKE_MAC_ADDRESSES)
        .collect()
}

/// The device's last known IPv4 addresses, with their adapters' kinds.
fn last_addresses(info: &SystemInfo) -> Vec<Address> {
    info.network
        .adapters
        .iter()
        .flat_map(|adapter| {
            adapter.addresses.iter().filter_map(|address| {
                Some(Address {
                    address: address.address.parse().ok()?,
                    prefix_length: address.prefix_length,
                    kind: adapter.kind,
                })
            })
        })
        .collect()
}

/// Where a page of [`neighbours_query`] ended: its last row's network,
/// prefix length, device, adapter and address, the order it pages in.
pub type PageEnd = (i64, i64, String, String, String);

/// One address on a subnet [`neighbours_query`] looks up, with its device.
#[derive(sqlx::FromRow)]
struct NeighbourRow {
    network: i64,
    prefix_length: i64,
    device_id: String,
    adapter: String,
    address: String,
    kind: String,
    name: String,
    company_id: Option<String>,
    public_ip: Option<String>,
}

/// A page of the addresses of devices that aren't deleted on the subnets
/// starting at `networks` that a relay may broadcast on, each with its
/// device's name, company and last public address, after `after`. Runs by
/// `idx_device_ip_addresses_network`, in its order.
pub fn neighbours_query(
    networks: impl IntoIterator<Item = i64>,
    after: Option<PageEnd>,
) -> sea_query::SelectStatement {
    let key = [
        DeviceIpAddresses::Network,
        DeviceIpAddresses::PrefixLength,
        DeviceIpAddresses::DeviceId,
        DeviceIpAddresses::Adapter,
        DeviceIpAddresses::Address,
    ];
    let mut query = Query::select();
    query
        .columns(key.map(|column| (DeviceIpAddresses::Table, column)))
        .column((DeviceIpAddresses::Table, DeviceIpAddresses::Kind))
        .columns([
            (Agents::Table, Agents::Name),
            (Agents::Table, Agents::CompanyId),
        ])
        .column((DeviceSystemInfo::Table, DeviceSystemInfo::PublicIp))
        .from(DeviceIpAddresses::Table)
        .inner_join(
            Agents::Table,
            Expr::col((Agents::Table, Agents::Id))
                .equals((DeviceIpAddresses::Table, DeviceIpAddresses::DeviceId)),
        )
        .left_join(
            DeviceSystemInfo::Table,
            Expr::col((DeviceSystemInfo::Table, DeviceSystemInfo::DeviceId))
                .equals((DeviceIpAddresses::Table, DeviceIpAddresses::DeviceId)),
        )
        .and_where(
            Expr::col((DeviceIpAddresses::Table, DeviceIpAddresses::Network)).is_in(networks),
        )
        .and_where(
            Expr::col((DeviceIpAddresses::Table, DeviceIpAddresses::PrefixLength)).between(
                i64::from(MIN_WAKE_PREFIX_LENGTH),
                i64::from(MAX_WAKE_PREFIX_LENGTH),
            ),
        )
        .and_where(Expr::col((Agents::Table, Agents::DeletionRequestedAt)).is_null())
        .limit(NEIGHBOURS_PAGE as u64);
    for column in key {
        query.order_by((DeviceIpAddresses::Table, column), Order::Asc);
    }
    if let Some((network, prefix_length, device_id, adapter, address)) = after {
        query.and_where(
            Expr::tuple(key.map(|column| Expr::col((DeviceIpAddresses::Table, column)))).gt(
                Expr::tuple([
                    Expr::val(network),
                    Expr::val(prefix_length),
                    Expr::val(device_id),
                    Expr::val(adapter),
                    Expr::val(address),
                ]),
            ),
        );
    }
    query
}

/// The devices that may relay packets to `addresses`: each one `online`
/// says is, with its addresses on a subnet that holds one of them. Only the
/// subnets that hold the addresses are read, by index, in pages of
/// [`NEIGHBOURS_PAGE`] rows; the devices on them are read whole, however
/// many, since any cut would change which of them rank first (ties go by
/// name in Rust's lowercase, which neither database sorts by).
pub async fn neighbours(
    executor: &mut impl Executor,
    addresses: &[Address],
    online: impl Fn(&str) -> bool + Send,
) -> db::Result<Vec<Candidate>> {
    let networks = addresses
        .iter()
        .filter(|address| address.usable())
        .flat_map(|address| relays::subnets_holding(address.address))
        .map(|(network, _)| network)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut candidates: BTreeMap<String, Option<Candidate>> = BTreeMap::new();
    for chunk in networks.chunks(CHUNK) {
        let mut after = None;
        loop {
            let rows: Vec<NeighbourRow> = executor
                .fetch_all(&neighbours_query(chunk.iter().copied(), after.take()))
                .await?;
            if rows.len() >= NEIGHBOURS_PAGE {
                after = rows.last().map(|row| {
                    (
                        row.network,
                        row.prefix_length,
                        row.device_id.clone(),
                        row.adapter.clone(),
                        row.address.clone(),
                    )
                });
            }
            let full = after.is_some();
            for row in rows {
                let candidate = candidates.entry(row.device_id.clone()).or_insert_with(|| {
                    online(&row.device_id).then(|| Candidate {
                        device_id: row.device_id.clone(),
                        name: row.name.clone(),
                        public_ip: row.public_ip.clone(),
                        company_id: row.company_id.clone(),
                        addresses: Vec::new(),
                    })
                });
                let (Some(candidate), Ok(address), Ok(prefix_length)) = (
                    candidate,
                    row.address.parse::<Ipv4Addr>(),
                    u8::try_from(row.prefix_length),
                ) else {
                    continue;
                };
                candidate.addresses.push(Address {
                    address,
                    prefix_length,
                    kind: AdapterKind::parse(&row.kind),
                });
            }
            if !full {
                break;
            }
        }
    }
    Ok(candidates.into_values().flatten().collect())
}

/// How to wake each of `targets` that is enrolled, through the devices
/// `online` says are.
async fn plans(
    executor: &mut impl Executor,
    targets: &[String],
    online: impl Fn(&str) -> bool + Send,
) -> db::Result<HashMap<String, Plan>> {
    let mut rows: Vec<TargetRow> = Vec::new();
    for chunk in targets.chunks(CHUNK) {
        rows.extend(
            executor
                .fetch_all::<TargetRow, _>(
                    &Query::select()
                        .columns([
                            (Agents::Table, Agents::Id),
                            (Agents::Table, Agents::Name),
                            (Agents::Table, Agents::CompanyId),
                        ])
                        .columns([
                            (DeviceSystemInfo::Table, DeviceSystemInfo::PublicIp),
                            (DeviceSystemInfo::Table, DeviceSystemInfo::Details),
                        ])
                        .from(Agents::Table)
                        .left_join(
                            DeviceSystemInfo::Table,
                            Expr::col((DeviceSystemInfo::Table, DeviceSystemInfo::DeviceId))
                                .equals((Agents::Table, Agents::Id)),
                        )
                        .and_where(
                            Expr::col((Agents::Table, Agents::Id)).is_in(chunk.iter().cloned()),
                        )
                        .and_where(
                            Expr::col((Agents::Table, Agents::DeletionRequestedAt)).is_null(),
                        )
                        .to_owned(),
                )
                .await?,
        );
    }
    let targets = rows
        .into_iter()
        .map(|row| {
            let info = row
                .details
                .as_deref()
                .and_then(|details| serde_json::from_str::<SystemInfo>(details).ok());
            (row, info)
        })
        .collect::<Vec<_>>();
    // Only the subnets of devices that get as far as choosing relays.
    let wanted = targets
        .iter()
        .filter_map(|(_, info)| info.as_ref())
        .filter(|info| !wake_addresses(info).is_empty())
        .flat_map(last_addresses)
        .collect::<Vec<_>>();
    let candidates = if wanted.is_empty() {
        Vec::new()
    } else {
        neighbours(executor, &wanted, online).await?
    };
    Ok(targets
        .into_iter()
        .map(|(row, info)| {
            let plan = plan(&row, info.as_ref(), &candidates);
            (row.id, plan)
        })
        .collect())
}

fn plan(row: &TargetRow, info: Option<&SystemInfo>, candidates: &[Candidate]) -> Plan {
    let name = &row.name;
    let mut plan = Plan {
        device_name: name.clone(),
        mac_addresses: Vec::new(),
        relays: Vec::new(),
        problem: None,
    };
    let Some(info) = info else {
        plan.problem = Some(format!(
            "MeshRMM doesn't know {name}'s network adapters: its Agent hasn't sent its hardware and network details yet."
        ));
        return plan;
    };
    plan.mac_addresses = wake_addresses(info);
    if plan.mac_addresses.is_empty() {
        plan.problem = Some(format!(
            "{name} last reported no wired or wireless network adapter with a hardware (MAC) address to wake it by."
        ));
        return plan;
    }
    let addresses = last_addresses(info)
        .into_iter()
        .filter(Address::usable)
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        plan.problem = Some(format!(
            "{name} last reported no IPv4 address on a local network, so MeshRMM can't tell which devices share its network."
        ));
        return plan;
    }
    plan.relays = relays::choose(
        &relays::Target {
            device_id: &row.id,
            public_ip: row.public_ip.as_deref(),
            company_id: row.company_id.as_deref(),
            addresses: &addresses,
        },
        candidates,
        MAX_RELAYS,
    );
    if plan.relays.is_empty() {
        let networks = addresses
            .iter()
            .map(|address| {
                let network = Ipv4Addr::from(
                    u32::from(address.address)
                        & meshrmm_protocol_types::subnet_mask(address.prefix_length),
                );
                format!("{network}/{}", address.prefix_length)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        plan.problem = Some(format!(
            "No online device is on {name}'s network ({networks}). Wake-on-LAN packets don't cross routers, so another device with a MeshRMM Agent must be online on that network to send them."
        ));
    }
    plan
}

/// Who asks for wake requests.
#[derive(Debug, Clone, Copy)]
pub struct Requester<'a> {
    /// The user, or the user whose access a policy runs with.
    pub user_id: &'a str,
    /// The job whose part they are.
    pub job_id: Option<&'a str>,
    /// Recorded in the audit log for each device, when a user asks.
    pub actor: Option<&'a Actor>,
}

/// Wakes each of `targets` that is enrolled: records a request with its
/// relays, or why it has none, and asks the relays to send the packets.
/// Returns the requests' IDs by device.
pub async fn start(
    state: &AppState,
    targets: &[String],
    requester: Requester<'_>,
) -> db::Result<HashMap<String, String>> {
    // Everything is read before the transaction: on SQLite it holds the one
    // writer connection.
    let planned = plan_wakes(state, targets).await?;
    let mut transaction = state.database.begin().await?;
    let recorded = record(&mut transaction, &planned, targets, requester, now_ms()).await?;
    transaction.commit().await?;
    let ids = recorded.ids.clone();
    send(state, recorded).await;
    Ok(ids)
}

/// How to wake each of a set of devices, read before anything is written.
#[derive(Debug)]
pub struct Planned(HashMap<String, Plan>);

impl Planned {
    /// Whether the device is enrolled, so [`record`] records a request for
    /// it: with its relays, or why it has none.
    pub fn covers(&self, device_id: &str) -> bool {
        self.0.contains_key(device_id)
    }
}

/// Works out how to wake each of `targets` that is enrolled, through the
/// devices online now. Only reads.
pub async fn plan_wakes(state: &AppState, targets: &[String]) -> db::Result<Planned> {
    Ok(Planned(
        plans(&mut &state.database, targets, |device_id| {
            state.agents.is_connected(device_id)
        })
        .await?,
    ))
}

/// Requests recorded by [`record`], whose relays [`send`] asks for the
/// packets once their transaction commits.
#[derive(Debug)]
pub struct Recorded {
    /// The requests' IDs by device.
    pub ids: HashMap<String, String>,
    /// Each relay's name and packets.
    packets: BTreeMap<String, (String, Vec<WakePacket>)>,
}

/// Records, in the caller's transaction, a request for each of `targets`
/// that `planned` covers, with its relays or why it has none, and for a
/// job's request writes its device's outcome. A job's devices must be
/// started already in the same transaction. Reads nothing else: on SQLite
/// the transaction holds the one writer.
pub async fn record(
    transaction: &mut db::Transaction,
    planned: &Planned,
    targets: &[String],
    requester: Requester<'_>,
    now: i64,
) -> db::Result<Recorded> {
    let plans = &planned.0;
    let mut ids = HashMap::new();
    let mut packets: BTreeMap<String, (String, Vec<WakePacket>)> = BTreeMap::new();
    for target in targets {
        let Some(plan) = plans.get(target) else {
            continue;
        };
        if ids.contains_key(target) {
            continue;
        }
        let id = new_id();
        let status = if plan.problem.is_some() {
            Status::NoRelay
        } else {
            Status::Sending
        };
        transaction
            .execute(
                &Query::insert()
                    .into_table(WakeRequests::Table)
                    .columns([
                        WakeRequests::Id,
                        WakeRequests::DeviceId,
                        WakeRequests::RequestedByUserId,
                        WakeRequests::JobId,
                        WakeRequests::Status,
                        WakeRequests::Detail,
                        WakeRequests::MacAddresses,
                        WakeRequests::CreatedAt,
                    ])
                    .values_panic([
                        id.as_str().into(),
                        target.as_str().into(),
                        requester.user_id.into(),
                        requester.job_id.into(),
                        status.as_str().into(),
                        plan.problem.clone().into(),
                        plan.mac_addresses.join(",").into(),
                        now.into(),
                    ])
                    .to_owned(),
            )
            .await?;
        if requester.job_id.is_some() {
            // The job's device runs until the device comes online, or fails
            // with no relay.
            jobs::runs_changed(transaction, RunTable::Wake, Changed::Id(&id), now).await?;
        }
        for relay in &plan.relays {
            for (broadcast, prefix_length) in &relay.subnets {
                transaction
                    .execute(
                        &Query::insert()
                            .into_table(WakeRelays::Table)
                            .columns([
                                WakeRelays::WakeId,
                                WakeRelays::RelayDeviceId,
                                WakeRelays::RelayName,
                                WakeRelays::Broadcast,
                                WakeRelays::PrefixLength,
                                WakeRelays::Status,
                            ])
                            .values_panic([
                                id.as_str().into(),
                                relay.device_id.as_str().into(),
                                relay.name.as_str().into(),
                                broadcast.to_string().into(),
                                i64::from(*prefix_length).into(),
                                RelayStatus::Pending.as_str().into(),
                            ])
                            .to_owned(),
                    )
                    .await?;
                packets
                    .entry(relay.device_id.clone())
                    .or_insert_with(|| (relay.name.clone(), Vec::new()))
                    .1
                    .push(WakePacket {
                        wake_id: id.clone(),
                        mac_addresses: plan.mac_addresses.clone(),
                        broadcast: broadcast.to_string(),
                        prefix_length: *prefix_length,
                    });
            }
        }
        if let Some(actor) = requester.actor {
            audit::record(
                transaction,
                actor,
                "agent.wake",
                AuditTarget::device(target),
                json!({
                    "wake_id": id,
                    "name": plan.device_name,
                    "status": status.as_str(),
                    "detail": plan.problem,
                    "mac_addresses": plan.mac_addresses,
                    "relays": plan.relays.iter().map(|relay| relay.name.as_str()).collect::<Vec<_>>(),
                }),
            )
            .await?;
        }
        ids.insert(target.clone(), id);
    }
    Ok(Recorded { ids, packets })
}

/// Asks the relays of requests that [`record`] recorded, and committed, to
/// send the packets. A relay that can't be asked fails its part.
pub async fn send(state: &AppState, recorded: Recorded) {
    let mut waiting = Vec::new();
    for (relay_id, (name, packets)) in recorded.packets {
        for chunk in packets.chunks(MAX_WAKE_PACKETS) {
            waiting.extend(chunk.iter().map(|packet| packet.wake_id.clone()));
            let command = AgentCommand::SendWakePackets {
                packets: chunk.to_vec(),
            };
            let sent = state
                .agents
                .reserve(&relay_id)
                .map(|place| place.send(command));
            let error = match sent {
                Ok(true) => None,
                Err(Unsent::Full) => Some(format!("{name} was too far behind to take the request")),
                Ok(false) | Err(Unsent::Offline) => {
                    Some(format!("{name} went offline before it got the request"))
                }
            };
            if let Some(error) = error {
                let results = chunk
                    .iter()
                    .map(|packet| WakePacketResult {
                        wake_id: packet.wake_id.clone(),
                        broadcast: packet.broadcast.clone(),
                        source_address: None,
                        error: Some(error.clone()),
                    })
                    .collect();
                reported(state, &relay_id, results).await;
            }
        }
    }
    if !waiting.is_empty() {
        let state = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(REPORT_WINDOW_MS as u64)).await;
            if let Err(error) = give_up(&state, &waiting).await {
                tracing::warn!(%error, "could not finish wake requests whose relays didn't report");
            }
        });
    }
}

/// Records what a relay reported for its packets.
pub async fn reported(state: &AppState, relay_id: &str, results: Vec<WakePacketResult>) {
    let mut by_wake: BTreeMap<String, Vec<WakePacketResult>> = BTreeMap::new();
    for result in results.into_iter().take(MAX_WAKE_PACKETS) {
        by_wake
            .entry(result.wake_id.clone())
            .or_default()
            .push(result);
    }
    for (wake_id, results) in by_wake {
        match record_results(state, relay_id, &wake_id, &results).await {
            Ok(true) => state.wake.changed(&wake_id),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(wake_id, %error, "could not record a relay's wake packets")
            }
        }
    }
}

/// Records one relay's results for one request. Returns whether they were
/// news.
async fn record_results(
    state: &AppState,
    relay_id: &str,
    wake_id: &str,
    results: &[WakePacketResult],
) -> db::Result<bool> {
    let now = now_ms();
    let mut transaction = state.database.begin().await?;
    // Relays reporting at once take turns, so each sees the others'
    // results when it works out the request's status.
    let exists: Option<(String,)> = transaction
        .fetch_optional(
            &Query::select()
                .column(WakeRequests::Status)
                .from(WakeRequests::Table)
                .and_where(Expr::col(WakeRequests::Id).eq(wake_id))
                .lock(LockType::Update)
                .to_owned(),
        )
        .await?;
    if exists.is_none() {
        return Ok(false);
    }
    let mut changed = 0;
    for result in results {
        let status = if result.error.is_none() {
            RelayStatus::Sent
        } else {
            RelayStatus::Failed
        };
        let error = result.error.as_deref().map(|error| {
            clean_text(error)
                .chars()
                .take(MAX_ERROR_CHARS)
                .collect::<String>()
        });
        let source = result
            .source_address
            .as_deref()
            .and_then(|address| address.parse::<Ipv4Addr>().ok())
            .map(|address| address.to_string());
        changed += transaction
            .execute(
                &Query::update()
                    .table(WakeRelays::Table)
                    .value(WakeRelays::Status, status.as_str())
                    .value(WakeRelays::SourceAddress, source)
                    .value(WakeRelays::Error, error)
                    .value(WakeRelays::ReportedAt, now)
                    .and_where(Expr::col(WakeRelays::WakeId).eq(wake_id))
                    .and_where(Expr::col(WakeRelays::RelayDeviceId).eq(relay_id))
                    .and_where(Expr::col(WakeRelays::Broadcast).eq(result.broadcast.as_str()))
                    .and_where(Expr::col(WakeRelays::Status).eq(RelayStatus::Pending.as_str()))
                    .to_owned(),
            )
            .await?;
    }
    if changed == 0 {
        return Ok(false);
    }
    settle_status(&mut transaction, wake_id).await?;
    transaction.commit().await?;
    Ok(true)
}

/// Why a request failed, as it is stored: anyone who may see the woken
/// device reads it, so it names no relay.
const ALL_FAILED: &str = "No relay could send the packets.";

/// Sets a request's status from its relays'.
async fn settle_status(executor: &mut impl Executor, wake_id: &str) -> db::Result<()> {
    let relays: Vec<(String,)> = executor
        .fetch_all(
            &Query::select()
                .column(WakeRelays::Status)
                .from(WakeRelays::Table)
                .and_where(Expr::col(WakeRelays::WakeId).eq(wake_id))
                .to_owned(),
        )
        .await?;
    let (status, detail) = if relays.iter().any(|(status,)| status == "sent") {
        (Status::Sent, None)
    } else if relays.iter().any(|(status,)| status == "pending") {
        (Status::Sending, None)
    } else {
        (Status::Failed, Some(ALL_FAILED))
    };
    executor
        .execute(
            &Query::update()
                .table(WakeRequests::Table)
                .value(WakeRequests::Status, status.as_str())
                .value(WakeRequests::Detail, detail)
                .and_where(Expr::col(WakeRequests::Id).eq(wake_id))
                .and_where(Expr::col(WakeRequests::Status).ne(Status::NoRelay.as_str()))
                .to_owned(),
        )
        .await?;
    jobs::runs_changed(executor, RunTable::Wake, Changed::Id(wake_id), now_ms()).await?;
    Ok(())
}

const NO_REPORT: &str = "The relay didn't report back";

/// Fails the relays of `wake_ids` that haven't reported.
async fn give_up(state: &AppState, wake_ids: &[String]) -> db::Result<()> {
    let mut unique = wake_ids.to_vec();
    unique.sort();
    unique.dedup();
    let now = now_ms();
    for wake_id in unique {
        let mut transaction = state.database.begin().await?;
        let failed = transaction
            .execute(
                &Query::update()
                    .table(WakeRelays::Table)
                    .value(WakeRelays::Status, RelayStatus::Failed.as_str())
                    .value(WakeRelays::Error, NO_REPORT)
                    .value(WakeRelays::ReportedAt, now)
                    .and_where(Expr::col(WakeRelays::WakeId).eq(wake_id.as_str()))
                    .and_where(Expr::col(WakeRelays::Status).eq(RelayStatus::Pending.as_str()))
                    .to_owned(),
            )
            .await?;
        if failed > 0 {
            settle_status(&mut transaction, &wake_id).await?;
        }
        transaction.commit().await?;
        if failed > 0 {
            state.wake.changed(&wake_id);
        }
    }
    Ok(())
}

/// Gives up on overdue relays now and then until aborted. [`send`] does so
/// for its own requests in time; this finishes those it couldn't, as the
/// server stopped or the database was down just then.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(error) = give_up_overdue(&state, now_ms()).await {
                tracing::warn!(%error, "could not finish overdue wake requests; trying again soon");
            }
        }
    })
}

/// The wake requests with relays that should have reported by `now` and
/// didn't.
pub fn overdue(now: i64) -> sea_query::SelectStatement {
    Query::select()
        .distinct()
        .column(WakeRelays::WakeId)
        .from(WakeRelays::Table)
        .and_where(Expr::col(WakeRelays::Status).eq(RelayStatus::Pending.as_str()))
        .and_where(
            Expr::col(WakeRelays::WakeId).in_subquery(
                Query::select()
                    .column(WakeRequests::Id)
                    .from(WakeRequests::Table)
                    .and_where(Expr::col(WakeRequests::CreatedAt).lte(now - REPORT_WINDOW_MS))
                    .to_owned(),
            ),
        )
        .to_owned()
}

/// Fails the relays that should have reported by `now` and didn't.
pub async fn give_up_overdue(state: &AppState, now: i64) -> db::Result<()> {
    let overdue: Vec<(String,)> = state.database.fetch_all(&overdue(now)).await?;
    let ids = overdue.into_iter().map(|(id,)| id).collect::<Vec<_>>();
    give_up(state, &ids).await
}

/// A device's Agent connected: it woke, if it was sent packets lately.
pub async fn device_connected(state: &AppState, device_id: &str) {
    let now = now_ms();
    let woken = Cond::all()
        .add(Expr::col(WakeRequests::DeviceId).eq(device_id))
        .add(Expr::col(WakeRequests::OnlineAt).is_null())
        .add(
            Expr::col(WakeRequests::Status)
                .is_in([Status::Sending.as_str(), Status::Sent.as_str()]),
        )
        .add(Expr::col(WakeRequests::CreatedAt).gte(now - ONLINE_WINDOW_MS));
    // Most devices that connect weren't woken: looking first keeps their
    // connect from taking SQLite's write lock. A request recorded after the
    // look is one recorded after the device was online already, which the
    // update alone would have missed as well.
    let pending: db::Result<Option<(String,)>> = state
        .database
        .fetch_optional(
            &Query::select()
                .column(WakeRequests::Id)
                .from(WakeRequests::Table)
                .cond_where(woken.clone())
                .limit(1)
                .to_owned(),
        )
        .await;
    let woken = match pending {
        Ok(None) => return,
        Ok(Some(_)) => {
            // The requests and their job devices' outcomes change together.
            let online = async {
                let mut transaction = state.database.begin().await?;
                let woken = transaction
                    .execute(
                        &Query::update()
                            .table(WakeRequests::Table)
                            .value(WakeRequests::OnlineAt, now)
                            .cond_where(woken)
                            .to_owned(),
                    )
                    .await?;
                if woken > 0 {
                    jobs::runs_changed(
                        &mut transaction,
                        RunTable::Wake,
                        Changed::Device(device_id),
                        now,
                    )
                    .await?;
                }
                transaction.commit().await?;
                db::Result::Ok(woken)
            };
            online.await
        }
        Err(error) => Err(error),
    };
    match woken {
        Ok(0) => {}
        Ok(_) => {
            tracing::info!(device_id, "a device came online after it was woken");
            // Its jobs' outcomes changed.
            state.automation.device_changed(device_id);
        }
        Err(error) => {
            tracing::warn!(device_id, %error, "could not record that a woken device came online")
        }
    }
}

/// Waits until the relays of `ids` have all reported, or `timeout` passes.
/// Subscribe before the requests start, so no report is missed.
pub async fn wait_for_relays(
    state: &AppState,
    changes: &mut broadcast::Receiver<Arc<str>>,
    ids: &[String],
    timeout: Duration,
) -> db::Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut pending = 0;
        for chunk in ids.chunks(CHUNK) {
            let rows: Vec<(String,)> = state
                .database
                .fetch_all(
                    &Query::select()
                        .column(WakeRelays::WakeId)
                        .from(WakeRelays::Table)
                        .and_where(Expr::col(WakeRelays::WakeId).is_in(chunk.iter().cloned()))
                        .and_where(Expr::col(WakeRelays::Status).eq(RelayStatus::Pending.as_str()))
                        .limit(1)
                        .to_owned(),
                )
                .await?;
            pending += rows.len();
        }
        if pending == 0 {
            return Ok(());
        }
        tokio::select! {
            change = changes.recv() => {
                if matches!(change, Err(broadcast::error::RecvError::Closed)) {
                    return Ok(());
                }
            }
            () = tokio::time::sleep_until(deadline) => return Ok(()),
        }
    }
}

#[derive(sqlx::FromRow)]
struct WakeRow {
    id: String,
    device_id: String,
    device_name: Option<String>,
    status: String,
    detail: Option<String>,
    mac_addresses: String,
    requested_by: Option<String>,
    job_id: Option<String>,
    created_at: i64,
    online_at: Option<i64>,
}

fn select() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            (WakeRequests::Table, WakeRequests::Id),
            (WakeRequests::Table, WakeRequests::DeviceId),
        ])
        .expr_as(Expr::col((Agents::Table, Agents::Name)), "device_name")
        .columns([
            (WakeRequests::Table, WakeRequests::Status),
            (WakeRequests::Table, WakeRequests::Detail),
            (WakeRequests::Table, WakeRequests::MacAddresses),
        ])
        .expr_as(
            Expr::cust("COALESCE(NULLIF(users.display_name, ''), users.email)"),
            "requested_by",
        )
        .columns([
            (WakeRequests::Table, WakeRequests::JobId),
            (WakeRequests::Table, WakeRequests::CreatedAt),
            (WakeRequests::Table, WakeRequests::OnlineAt),
        ])
        .from(WakeRequests::Table)
        .left_join(
            Agents::Table,
            Expr::col((Agents::Table, Agents::Id))
                .equals((WakeRequests::Table, WakeRequests::DeviceId)),
        )
        .left_join(
            Users::Table,
            Expr::col((Users::Table, Users::Id))
                .equals((WakeRequests::Table, WakeRequests::RequestedByUserId)),
        )
        .to_owned()
}

#[derive(sqlx::FromRow)]
struct RelayRow {
    wake_id: String,
    relay_device_id: String,
    relay_name: String,
    broadcast: String,
    prefix_length: i64,
    status: String,
    source_address: Option<String>,
    error: Option<String>,
    reported_at: Option<i64>,
}

async fn with_relays(executor: &mut impl Executor, rows: Vec<WakeRow>) -> db::Result<Vec<Wake>> {
    let ids = rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
    let mut relays: HashMap<String, Vec<Relay>> = HashMap::new();
    for chunk in ids.chunks(CHUNK) {
        let rows: Vec<RelayRow> = executor
            .fetch_all(
                &Query::select()
                    .columns([
                        WakeRelays::WakeId,
                        WakeRelays::RelayDeviceId,
                        WakeRelays::RelayName,
                        WakeRelays::Broadcast,
                        WakeRelays::PrefixLength,
                        WakeRelays::Status,
                        WakeRelays::SourceAddress,
                        WakeRelays::Error,
                        WakeRelays::ReportedAt,
                    ])
                    .from(WakeRelays::Table)
                    .and_where(Expr::col(WakeRelays::WakeId).is_in(chunk.iter().cloned()))
                    .order_by(WakeRelays::RelayName, Order::Asc)
                    .order_by(WakeRelays::Broadcast, Order::Asc)
                    .to_owned(),
            )
            .await?;
        for row in rows {
            let Some(status) = RelayStatus::parse(&row.status) else {
                continue;
            };
            relays.entry(row.wake_id).or_default().push(Relay {
                device_id: row.relay_device_id,
                name: row.relay_name,
                broadcast: row.broadcast,
                prefix_length: row.prefix_length,
                status,
                source_address: row.source_address,
                error: row.error,
                reported_at: row.reported_at,
            });
        }
    }
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let status = Status::parse(&row.status)?;
            Some(Wake {
                relays: relays.remove(&row.id).unwrap_or_default(),
                status,
                detail: row.detail,
                mac_addresses: row
                    .mac_addresses
                    .split(',')
                    .filter(|mac| !mac.is_empty())
                    .map(str::to_owned)
                    .collect(),
                requested_by: row
                    .requested_by
                    .unwrap_or_else(|| "A removed user".to_owned()),
                job_id: row.job_id,
                watch_until: row.created_at + ONLINE_WINDOW_MS,
                created_at: row.created_at,
                online_at: row.online_at,
                device_name: row.device_name,
                device_id: row.device_id,
                id: row.id,
            })
        })
        .collect())
}

/// Wake requests by ID, in the order asked for.
pub async fn by_ids(executor: &mut impl Executor, ids: &[String]) -> db::Result<Vec<Wake>> {
    let mut rows: Vec<WakeRow> = Vec::new();
    for chunk in ids.chunks(CHUNK) {
        rows.extend(
            executor
                .fetch_all::<WakeRow, _>(
                    &select()
                        .and_where(
                            Expr::col((WakeRequests::Table, WakeRequests::Id))
                                .is_in(chunk.iter().cloned()),
                        )
                        .to_owned(),
                )
                .await?,
        );
    }
    let order = ids
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect::<HashMap<_, _>>();
    rows.sort_by_key(|row| order.get(row.id.as_str()).copied().unwrap_or(usize::MAX));
    with_relays(executor, rows).await
}

/// The device's latest wake requests, newest first.
pub async fn recent(
    executor: &mut impl Executor,
    device_id: &str,
    limit: u64,
) -> db::Result<Vec<Wake>> {
    let rows: Vec<WakeRow> = executor
        .fetch_all(
            &select()
                .and_where(Expr::col((WakeRequests::Table, WakeRequests::DeviceId)).eq(device_id))
                .order_by((WakeRequests::Table, WakeRequests::CreatedAt), Order::Desc)
                .order_by((WakeRequests::Table, WakeRequests::Id), Order::Desc)
                .limit(limit)
                .to_owned(),
        )
        .await?;
    with_relays(executor, rows).await
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol_types::{AdapterAddress, NetworkAdapter};

    use super::*;

    fn adapter(
        name: &str,
        kind: AdapterKind,
        mac: Option<&str>,
        addresses: &[(&str, u8)],
    ) -> NetworkAdapter {
        NetworkAdapter {
            name: name.into(),
            mac_address: mac.map(str::to_owned),
            kind,
            addresses: addresses
                .iter()
                .map(|(address, prefix_length)| AdapterAddress {
                    address: (*address).into(),
                    prefix_length: *prefix_length,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn info(adapters: Vec<NetworkAdapter>) -> SystemInfo {
        let mut info = SystemInfo::default();
        info.network.adapters = adapters;
        info
    }

    fn row() -> TargetRow {
        TargetRow {
            id: "pc".into(),
            name: "Front desk".into(),
            company_id: None,
            public_ip: Some("203.0.113.5".into()),
            details: None,
        }
    }

    #[test]
    fn devices_are_woken_by_their_hardware_adapters_wired_first() {
        let info = info(vec![
            adapter(
                "Wi-Fi",
                AdapterKind::Wireless,
                Some("AA:00:00:00:00:02"),
                &[],
            ),
            adapter(
                "vEthernet",
                AdapterKind::Virtual,
                Some("AA:00:00:00:00:03"),
                &[],
            ),
            adapter(
                "Ethernet",
                AdapterKind::Ethernet,
                Some("AA:00:00:00:00:01"),
                &[],
            ),
            adapter(
                "Ethernet 2",
                AdapterKind::Ethernet,
                Some("AA:00:00:00:00:01"),
                &[],
            ),
            adapter("Bluetooth", AdapterKind::Other, None, &[]),
        ]);
        assert_eq!(
            wake_addresses(&info),
            ["AA:00:00:00:00:01", "AA:00:00:00:00:02"]
        );
    }

    #[test]
    fn plans_say_why_a_device_cant_be_woken() {
        let problem = |info: Option<&SystemInfo>, candidates: &[Candidate]| {
            plan(&row(), info, candidates).problem.unwrap_or_default()
        };
        assert!(problem(None, &[]).contains("hasn't sent its hardware and network details"));
        let no_mac = info(vec![adapter(
            "Ethernet",
            AdapterKind::Ethernet,
            None,
            &[("192.168.1.9", 24)],
        )]);
        assert!(problem(Some(&no_mac), &[]).contains("no wired or wireless network adapter"));
        let no_ipv4 = info(vec![adapter(
            "Ethernet",
            AdapterKind::Ethernet,
            Some("AA:00:00:00:00:01"),
            &[("fe80::1", 64), ("169.254.2.2", 16)],
        )]);
        assert!(problem(Some(&no_ipv4), &[]).contains("no IPv4 address"));
        let lan = info(vec![adapter(
            "Ethernet",
            AdapterKind::Ethernet,
            Some("AA:00:00:00:00:01"),
            &[("192.168.1.9", 24), ("10.4.0.9", 16)],
        )]);
        assert_eq!(
            problem(Some(&lan), &[]),
            "No online device is on Front desk's network (10.4.0.0/16, 192.168.1.0/24). Wake-on-LAN packets don't cross routers, so another device with a MeshRMM Agent must be online on that network to send them."
        );
        let relay = Candidate {
            device_id: "mac".into(),
            name: "Mac".into(),
            public_ip: Some("203.0.113.5".into()),
            company_id: None,
            addresses: vec![Address {
                address: "192.168.1.140".parse().unwrap(),
                prefix_length: 24,
                kind: AdapterKind::Wireless,
            }],
        };
        let plan = plan(&row(), Some(&lan), &[relay]);
        assert_eq!(plan.problem, None);
        assert_eq!(plan.mac_addresses, ["AA:00:00:00:00:01"]);
        assert_eq!(plan.relays[0].name, "Mac");
        assert_eq!(
            plan.relays[0].subnets,
            [("192.168.1.255".parse().unwrap(), 24)]
        );
    }
}
