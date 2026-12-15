//! Devices' security posture: their antivirus, firewall and disk encryption,
//! local administrators and Secure Boot, as each Agent reports it on its
//! control connection (see docs/security-posture.md), and the recovery keys
//! of their encrypted volumes.
//!
//! Each device keeps its latest posture only, in `device_security`: what the
//! security page filters and counts by as columns, and the rest as JSON. An
//! Agent reports its posture first on every connection and whenever it
//! changes, so most reports change nothing: each one's hash is compared with
//! the stored one's before anything is written, and one that matches costs
//! a single read.
//!
//! Recovery keys are kept apart, in `device_recovery_keys`, each sealed with
//! the instance key and bound to its device and ID, and opened only to
//! reveal it to someone with `recovery_keys.reveal`. A key the device stops
//! reporting stays, marked with when it stopped: a backup of the volume may
//! still need it.
//!
//! Most keys arrive in the posture, read back from the volume each time
//! (BitLocker's recovery passwords). A key the Agent made itself and can't
//! read back (MeshRMM's LUKS recovery key) is escrowed apart, before the
//! Agent commits it ([`escrow`]); after that its posture lists only the
//! key's ID. When it lists the ID of a key the server doesn't hold, the
//! Agent is asked to replace it ([`AgentCommand::ReplaceRecoveryKeys`]).
use std::collections::HashMap;

use meshrmm_protocol_types::{AgentCommand, AntivirusProduct, RecoveryKeyEscrow, SecurityPosture};
use sea_query::{Alias, Expr, ExprTrait, Func, LockType, OnConflict, Order, Query};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    access::CompanySet,
    agents,
    db::{
        self, Database, Executor,
        tables::{Agents, DeviceRecoveryKeys, DeviceSecurity},
    },
    http::AppState,
    secrets::InstanceKey,
    system_info::search::{CompanyFilter, column_contains},
    targets::{TagMatch, tagged},
    time::now_ms,
};

/// Text as PostgreSQL can store it: it can't hold NUL. Postures are
/// sanitized, which removes control characters, so this is a safeguard.
fn storable(text: &str) -> String {
    text.replace('\0', "")
}

/// What a sanitized posture says, recovery keys included, whenever it was
/// checked: the SHA-256 of its JSON.
pub fn posture_hash(posture: &SecurityPosture) -> String {
    let unchecked = SecurityPosture {
        collected_at_unix_ms: 0,
        ..posture.clone()
    };
    let json = serde_json::to_vec(&unchecked).expect("postures serialize");
    Sha256::digest(json)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What a recovery key is sealed to: its device and its ID, so a sealed key
/// copied to another row no longer opens.
fn key_context(device_id: &str, key_id: &str) -> String {
    format!("recovery-key:{device_id}:{key_id}")
}

/// The oldest definitions of the products that protect the computer.
fn oldest_definitions(products: &[AntivirusProduct]) -> Option<i64> {
    products
        .iter()
        .filter(|product| product.protects())
        .filter_map(|product| product.definitions_updated_at_unix_ms)
        .min()
}

/// What became of a reported posture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// It differed from the stored one, and replaced it.
    Changed,
    /// It said what the stored one says.
    Unchanged,
    /// The device is no longer enrolled.
    Gone,
}

/// Stores the posture `device_id`'s Agent reported, if it says something
/// new, sealing its recovery keys with `key`.
pub async fn store(
    database: &Database,
    key: &InstanceKey,
    device_id: &str,
    posture: SecurityPosture,
) -> db::Result<Stored> {
    let mut posture = posture.sanitized();
    let hash = posture_hash(&posture);
    let stored_hash = |executor| async move {
        let row: Option<(String,)> = Executor::fetch_optional(
            executor,
            &Query::select()
                .column(DeviceSecurity::Hash)
                .from(DeviceSecurity::Table)
                .and_where(Expr::col(DeviceSecurity::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
        db::Result::Ok(row.map(|(hash,)| hash))
    };
    // Most reports repeat what is stored, and only read.
    if stored_hash(&mut &*database).await?.as_deref() == Some(hash.as_str()) {
        return Ok(Stored::Unchanged);
    }
    let now = now_ms();
    let mut transaction = database.begin().await?;
    if !agents::is_active(&mut transaction, device_id).await? {
        return Ok(Stored::Gone);
    }
    // Another report from the device waits for this one, then compares
    // with what it stored. SQLite's write transactions are serialized anyway.
    let locked: Option<(String,)> = transaction
        .fetch_optional(
            &Query::select()
                .column(DeviceSecurity::Hash)
                .from(DeviceSecurity::Table)
                .and_where(Expr::col(DeviceSecurity::DeviceId).eq(device_id))
                .lock(LockType::Update)
                .to_owned(),
        )
        .await?;
    if locked.is_some_and(|(stored,)| stored == hash) {
        transaction.commit().await?;
        return Ok(Stored::Unchanged);
    }
    let mut reported = Vec::new();
    let mut escrowed = Vec::new();
    for volume in posture.encryption.iter_mut().flatten() {
        for recovery in std::mem::take(&mut volume.recovery_keys) {
            reported.push((volume.volume.clone(), recovery));
        }
        escrowed.extend(volume.escrowed_key_ids.iter().cloned());
    }
    let state = |known: Option<bool>, yes: &'static str, no: &'static str| {
        known.map(|known| if known { yes } else { no })
    };
    let antivirus = state(posture.antivirus_protects(), "protected", "unprotected");
    let firewall = state(
        posture.firewall.as_ref().map(|firewall| firewall.is_on()),
        "on",
        "off",
    );
    let encryption = state(posture.encrypted(), "encrypted", "unencrypted");
    let definitions = posture.antivirus.as_deref().and_then(oldest_definitions);
    let details = storable(&serde_json::to_string(&posture).expect("postures serialize"));
    let columns = [
        DeviceSecurity::DeviceId,
        DeviceSecurity::CollectedAt,
        DeviceSecurity::ReceivedAt,
        DeviceSecurity::Hash,
        DeviceSecurity::Antivirus,
        DeviceSecurity::DefinitionsUpdatedAt,
        DeviceSecurity::Firewall,
        DeviceSecurity::Encryption,
        DeviceSecurity::SecureBoot,
        DeviceSecurity::Details,
    ];
    transaction
        .execute(
            &Query::insert()
                .into_table(DeviceSecurity::Table)
                .columns(columns)
                .values_panic([
                    device_id.into(),
                    posture.collected_at_unix_ms.into(),
                    now.into(),
                    hash.into(),
                    antivirus.into(),
                    definitions.into(),
                    firewall.into(),
                    encryption.into(),
                    posture.secure_boot.into(),
                    details.into(),
                ])
                .on_conflict(
                    OnConflict::column(DeviceSecurity::DeviceId)
                        .update_columns(columns.into_iter().skip(1))
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    let known: Vec<(String, Option<i64>)> = transaction
        .fetch_all(
            &Query::select()
                .columns([DeviceRecoveryKeys::KeyId, DeviceRecoveryKeys::RemovedAt])
                .from(DeviceRecoveryKeys::Table)
                .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
    let known = known.into_iter().collect::<HashMap<_, _>>();
    for (volume, recovery) in &reported {
        let sealed = key.encrypt(
            &key_context(device_id, &recovery.id),
            recovery.key.as_bytes(),
        );
        let volume = storable(volume);
        if known.contains_key(&recovery.id) {
            transaction
                .execute(
                    &Query::update()
                        .table(DeviceRecoveryKeys::Table)
                        .value(DeviceRecoveryKeys::Volume, volume)
                        .value(DeviceRecoveryKeys::KeyEncrypted, sealed)
                        .value(DeviceRecoveryKeys::RemovedAt, Option::<i64>::None)
                        .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                        .and_where(Expr::col(DeviceRecoveryKeys::KeyId).eq(recovery.id.as_str()))
                        .to_owned(),
                )
                .await?;
        } else {
            transaction
                .execute(
                    &Query::insert()
                        .into_table(DeviceRecoveryKeys::Table)
                        .columns([
                            DeviceRecoveryKeys::DeviceId,
                            DeviceRecoveryKeys::KeyId,
                            DeviceRecoveryKeys::Volume,
                            DeviceRecoveryKeys::KeyEncrypted,
                            DeviceRecoveryKeys::FirstReportedAt,
                        ])
                        .values_panic([
                            device_id.into(),
                            storable(&recovery.id).into(),
                            volume.into(),
                            sealed.into(),
                            now.into(),
                        ])
                        .to_owned(),
                )
                .await?;
        }
    }
    // An escrowed key listed again is in use again. One the server doesn't
    // hold can't be stored, as the posture carries only its ID; see
    // [`unknown_escrowed`].
    let back_in_use = escrowed
        .iter()
        .filter(|id| matches!(known.get(*id), Some(Some(_))))
        .cloned()
        .collect::<Vec<_>>();
    if !back_in_use.is_empty() {
        transaction
            .execute(
                &Query::update()
                    .table(DeviceRecoveryKeys::Table)
                    .value(DeviceRecoveryKeys::RemovedAt, Option::<i64>::None)
                    .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                    .and_where(Expr::col(DeviceRecoveryKeys::KeyId).is_in(back_in_use))
                    .to_owned(),
            )
            .await?;
    }
    let gone = known
        .iter()
        .filter(|(id, removed_at)| {
            removed_at.is_none()
                && !reported.iter().any(|(_, key)| &key.id == *id)
                && !escrowed.contains(id)
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    // An encryption part the Agent couldn't read says nothing of its keys.
    if !gone.is_empty() && posture.encryption.is_some() {
        transaction
            .execute(
                &Query::update()
                    .table(DeviceRecoveryKeys::Table)
                    .value(DeviceRecoveryKeys::RemovedAt, now)
                    .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                    .and_where(Expr::col(DeviceRecoveryKeys::KeyId).is_in(gone))
                    .to_owned(),
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(Stored::Changed)
}

/// The escrowed key IDs `posture` lists that the server holds no key for,
/// as after the device was deleted and enrolled again: the Agent kept no
/// copy, so it must make new ones.
pub async fn unknown_escrowed(
    database: &Database,
    device_id: &str,
    posture: &SecurityPosture,
) -> db::Result<Vec<String>> {
    let mut listed = posture
        .encryption
        .iter()
        .flatten()
        .flat_map(|volume| volume.escrowed_key_ids.iter().cloned())
        .collect::<Vec<_>>();
    listed.sort();
    listed.dedup();
    if listed.is_empty() {
        return Ok(listed);
    }
    let held: Vec<(String,)> = database
        .fetch_all(
            &Query::select()
                .column(DeviceRecoveryKeys::KeyId)
                .from(DeviceRecoveryKeys::Table)
                .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                .and_where(Expr::col(DeviceRecoveryKeys::KeyId).is_in(listed.clone()))
                .to_owned(),
        )
        .await?;
    listed.retain(|id| !held.iter().any(|(held,)| held == id));
    Ok(listed)
}

/// What became of an escrowed key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Escrowed {
    /// It is stored, sealed; or it was already.
    Stored,
    /// The device is no longer enrolled.
    Gone,
}

/// Stores a recovery key `device_id`'s Agent made and escrows before it
/// commits it, sealed with `key`. Sending the same key again changes
/// nothing, and a key stored earlier and since removed is in use again.
pub async fn escrow(
    database: &Database,
    key: &InstanceKey,
    device_id: &str,
    escrowed: &RecoveryKeyEscrow,
) -> db::Result<Escrowed> {
    let now = now_ms();
    let sealed = key.encrypt(
        &key_context(device_id, &escrowed.key_id),
        escrowed.key.as_bytes(),
    );
    let volume = storable(escrowed.volume.trim());
    let mut transaction = database.begin().await?;
    if !agents::is_active(&mut transaction, device_id).await? {
        return Ok(Escrowed::Gone);
    }
    transaction
        .execute(
            &Query::insert()
                .into_table(DeviceRecoveryKeys::Table)
                .columns([
                    DeviceRecoveryKeys::DeviceId,
                    DeviceRecoveryKeys::KeyId,
                    DeviceRecoveryKeys::Volume,
                    DeviceRecoveryKeys::KeyEncrypted,
                    DeviceRecoveryKeys::FirstReportedAt,
                ])
                .values_panic([
                    device_id.into(),
                    storable(&escrowed.key_id).into(),
                    volume.into(),
                    sealed.into(),
                    now.into(),
                ])
                .on_conflict(
                    OnConflict::columns([DeviceRecoveryKeys::DeviceId, DeviceRecoveryKeys::KeyId])
                        .update_columns([
                            DeviceRecoveryKeys::Volume,
                            DeviceRecoveryKeys::KeyEncrypted,
                        ])
                        .value(DeviceRecoveryKeys::RemovedAt, Option::<i64>::None)
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    transaction.commit().await?;
    Ok(Escrowed::Stored)
}

/// Takes in the posture `device_id`'s Agent reported: stores it, and when it
/// changed has the alert engine judge it soon.
pub async fn reported(state: &AppState, device_id: &str, posture: SecurityPosture) {
    let posture = posture.sanitized();
    let stored = store(
        &state.database,
        &state.instance_key,
        device_id,
        posture.clone(),
    )
    .await;
    match stored {
        Ok(Stored::Changed) => {
            tracing::info!(device_id, "the device's security posture changed");
            state.alerts.device_reported(device_id);
        }
        Ok(Stored::Unchanged | Stored::Gone) => {}
        Err(error) => {
            tracing::warn!(
                device_id,
                error = format!("{error:#}"),
                "could not store the device's security posture"
            );
            return;
        }
    }
    // Checked on every report, changed or not, so an Agent that restarted
    // before it replaced a key is asked again on its next connection.
    if matches!(stored, Ok(Stored::Gone)) {
        return;
    }
    match unknown_escrowed(&state.database, device_id, &posture).await {
        Ok(unknown) if !unknown.is_empty() => {
            tracing::warn!(
                device_id,
                keys = unknown.len(),
                "the device reports escrowed recovery keys the server doesn't hold; asking it to replace them"
            );
            let _ = state.agents.send(
                device_id,
                AgentCommand::ReplaceRecoveryKeys { key_ids: unknown },
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(
            device_id,
            error = format!("{error:#}"),
            "could not look for escrowed recovery keys the server doesn't hold"
        ),
    }
}

/// A recovery key, as the API lists it: never its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct RecoveryKeyInfo {
    pub key_id: String,
    pub volume: String,
    pub first_reported_at: i64,
    /// When the device stopped reporting it; `None` while it does.
    pub removed_at: Option<i64>,
}

/// A device's latest posture, as the API returns it: the parts the Agent
/// reported, without the recovery keys' values.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DevicePosture {
    pub device_id: String,
    /// When the Agent checked, by the device's clock: the posture has been
    /// this since then.
    pub collected_at: i64,
    /// When the server received it.
    pub received_at: i64,
    pub antivirus: Option<Vec<AntivirusProduct>>,
    pub firewall: Option<meshrmm_protocol_types::Firewall>,
    pub encryption: Option<Vec<meshrmm_protocol_types::VolumeEncryption>>,
    pub local_administrators: Option<Vec<String>>,
    pub secure_boot: Option<bool>,
    pub problems: Vec<String>,
    /// Every recovery key the device reported, by volume.
    pub recovery_keys: Vec<RecoveryKeyInfo>,
}

fn parse_details(device_id: &str, details: &str) -> SecurityPosture {
    serde_json::from_str(details).unwrap_or_else(|error| {
        tracing::warn!(device_id, %error, "a stored security posture doesn't parse");
        SecurityPosture::default()
    })
}

/// The device's latest posture; `None` until its Agent reported one.
pub async fn load(database: &Database, device_id: &str) -> db::Result<Option<DevicePosture>> {
    let executor = database;
    let row: Option<(i64, i64, String)> = executor
        .fetch_optional(
            &Query::select()
                .columns([
                    DeviceSecurity::CollectedAt,
                    DeviceSecurity::ReceivedAt,
                    DeviceSecurity::Details,
                ])
                .from(DeviceSecurity::Table)
                .and_where(Expr::col(DeviceSecurity::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
    let Some((collected_at, received_at, details)) = row else {
        return Ok(None);
    };
    let recovery_keys: Vec<RecoveryKeyInfo> = executor
        .fetch_all(
            &Query::select()
                .columns([
                    DeviceRecoveryKeys::KeyId,
                    DeviceRecoveryKeys::Volume,
                    DeviceRecoveryKeys::FirstReportedAt,
                    DeviceRecoveryKeys::RemovedAt,
                ])
                .from(DeviceRecoveryKeys::Table)
                .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                // The keys in use first, then the newest.
                .order_by_expr(
                    Expr::col(DeviceRecoveryKeys::RemovedAt).is_null(),
                    Order::Desc,
                )
                .order_by(DeviceRecoveryKeys::Volume, Order::Asc)
                .order_by(DeviceRecoveryKeys::FirstReportedAt, Order::Desc)
                .order_by(DeviceRecoveryKeys::KeyId, Order::Asc)
                .to_owned(),
        )
        .await?;
    let posture = parse_details(device_id, &details);
    Ok(Some(DevicePosture {
        device_id: device_id.to_owned(),
        collected_at,
        received_at,
        antivirus: posture.antivirus,
        firewall: posture.firewall,
        encryption: posture.encryption,
        local_administrators: posture.local_administrators,
        secure_boot: posture.secure_boot,
        problems: posture.problems,
        recovery_keys,
    }))
}

/// A recovery key revealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevealedKey {
    pub key_id: String,
    pub volume: String,
    pub key: String,
}

/// The recovery key `key_id` of `device_id`, opened; `None` if the device
/// never reported it.
pub async fn reveal(
    executor: &mut impl Executor,
    key: &InstanceKey,
    device_id: &str,
    key_id: &str,
) -> anyhow::Result<Option<RevealedKey>> {
    let row: Option<(String, Vec<u8>)> = executor
        .fetch_optional(
            &Query::select()
                .columns([DeviceRecoveryKeys::Volume, DeviceRecoveryKeys::KeyEncrypted])
                .from(DeviceRecoveryKeys::Table)
                .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                .and_where(Expr::col(DeviceRecoveryKeys::KeyId).eq(key_id))
                .to_owned(),
        )
        .await?;
    let Some((volume, sealed)) = row else {
        return Ok(None);
    };
    let opened = key.decrypt(&key_context(device_id, key_id), &sealed)?;
    Ok(Some(RevealedKey {
        key_id: key_id.to_owned(),
        volume,
        key: String::from_utf8(opened)?,
    }))
}

/// Removes a deleted device's posture and recovery keys.
pub async fn forget(database: &Database, device_id: &str) -> db::Result<()> {
    let mut transaction = database.begin().await?;
    transaction
        .execute(
            &Query::delete()
                .from_table(DeviceSecurity::Table)
                .and_where(Expr::col(DeviceSecurity::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
    transaction
        .execute(
            &Query::delete()
                .from_table(DeviceRecoveryKeys::Table)
                .and_where(Expr::col(DeviceRecoveryKeys::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
    transaction.commit().await
}

/// The postures of the `only` devices, or of every device that reported
/// one, without their local administrators, which no rule judges.
pub async fn postures(
    executor: &mut impl Executor,
    only: Option<&[String]>,
) -> db::Result<HashMap<String, SecurityPosture>> {
    let mut select = Query::select();
    select
        .columns([DeviceSecurity::DeviceId, DeviceSecurity::Details])
        .from(DeviceSecurity::Table);
    if let Some(only) = only {
        select.and_where(Expr::col(DeviceSecurity::DeviceId).is_in(only.iter().cloned()));
    }
    let rows: Vec<(String, String)> = executor.fetch_all(&select).await?;
    Ok(rows
        .into_iter()
        .map(|(device_id, details)| {
            let mut posture = parse_details(&device_id, &details);
            posture.local_administrators = None;
            (device_id, posture)
        })
        .collect())
}

/// One of the three states the security page filters by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateFilter {
    /// The column holds this value.
    Is(&'static str),
    /// The Agent couldn't tell, or never reported.
    Unknown,
}

impl StateFilter {
    /// `value` or `unknown`, of the values the column may hold.
    pub fn parse(text: &str, values: [&'static str; 2]) -> Option<Self> {
        if text == "unknown" {
            return Some(Self::Unknown);
        }
        values
            .into_iter()
            .find(|value| *value == text)
            .map(Self::Is)
    }
}

/// Which devices the security page lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Matches the device's name.
    pub query: Option<String>,
    pub company: Option<CompanyFilter>,
    pub tag: Option<String>,
    /// The companies whose devices the reader may see.
    pub within: CompanySet,
    pub antivirus: Option<StateFilter>,
    pub firewall: Option<StateFilter>,
    pub encryption: Option<StateFilter>,
    /// Devices whose protecting antivirus has definitions older than this.
    pub definitions_before: Option<i64>,
}

fn security_column(column: DeviceSecurity) -> (DeviceSecurity, DeviceSecurity) {
    (DeviceSecurity::Table, column)
}

impl Filter {
    /// The enrolled devices in the filter's scope, whatever their
    /// posture, joined to it where they have one.
    fn scoped(&self) -> sea_query::SelectStatement {
        let mut select = Query::select();
        select
            .from(Agents::Table)
            .left_join(
                DeviceSecurity::Table,
                Expr::col(security_column(DeviceSecurity::DeviceId))
                    .equals((Agents::Table, Agents::Id)),
            )
            .and_where(Expr::col((Agents::Table, Agents::DeletionRequestedAt)).is_null())
            .and_where_option(
                self.within
                    .company_condition((Agents::Table, Agents::CompanyId)),
            );
        if let Some(text) = &self.query {
            select.and_where(column_contains((Agents::Table, Agents::Name), text));
        }
        match &self.company {
            Some(CompanyFilter::Company(id)) => {
                select.and_where(Expr::col((Agents::Table, Agents::CompanyId)).eq(id.as_str()));
            }
            Some(CompanyFilter::None) => {
                select.and_where(Expr::col((Agents::Table, Agents::CompanyId)).is_null());
            }
            None => {}
        }
        if let Some(tag) = &self.tag {
            select.and_where(
                Expr::col((Agents::Table, Agents::Id))
                    .in_subquery(tagged(std::slice::from_ref(tag), TagMatch::Any)),
            );
        }
        select
    }

    /// [`Self::scoped`], narrowed to the states asked for.
    fn matching(&self) -> sea_query::SelectStatement {
        let mut select = self.scoped();
        for (filter, column) in [
            (self.antivirus, DeviceSecurity::Antivirus),
            (self.firewall, DeviceSecurity::Firewall),
            (self.encryption, DeviceSecurity::Encryption),
        ] {
            match filter {
                Some(StateFilter::Is(value)) => {
                    select.and_where(Expr::col(security_column(column)).eq(value));
                }
                Some(StateFilter::Unknown) => {
                    select.and_where(Expr::col(security_column(column)).is_null());
                }
                None => {}
            }
        }
        if let Some(before) = self.definitions_before {
            select.and_where(
                Expr::col(security_column(DeviceSecurity::DefinitionsUpdatedAt)).lt(before),
            );
        }
        select
    }
}

/// A device on the security page.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceRow {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub company_id: Option<String>,
    /// `None` until the device reported a posture.
    pub received_at: Option<i64>,
    pub collected_at: Option<i64>,
    /// `protected` or `unprotected`; `None` when unknown.
    pub antivirus: Option<String>,
    pub definitions_updated_at: Option<i64>,
    /// `on` or `off`.
    pub firewall: Option<String>,
    /// `encrypted` or `unencrypted`.
    pub encryption: Option<String>,
    pub secure_boot: Option<bool>,
    /// The antivirus products' names, and which protect.
    pub antivirus_products: Vec<ProductSummary>,
    /// The volumes that don't count as encrypted, with their status.
    pub unencrypted_volumes: Vec<VolumeSummary>,
    /// The firewall profiles that are off.
    pub firewall_off: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductSummary {
    pub name: String,
    pub protects: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeSummary {
    pub volume: String,
    pub status: meshrmm_protocol_types::EncryptionStatus,
}

/// How many of the devices in a filter's scope are in each state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub devices: i64,
    /// Devices that reported a posture.
    pub reported: i64,
    pub antivirus_unprotected: i64,
    pub firewall_off: i64,
    pub unencrypted: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DevicePage {
    pub devices: Vec<DeviceRow>,
    /// Devices the filter matches, on this page or not.
    pub matching: i64,
    /// Every device in the filter's company, tag and name scope, whatever
    /// its states.
    pub counts: Counts,
}

type PageRow = (
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<bool>,
    Option<String>,
);

/// A page of the devices `filter` matches, by name, how many match, and
/// the counts of its scope.
pub async fn devices(
    database: &Database,
    filter: &Filter,
    limit: u64,
    offset: u64,
) -> db::Result<DevicePage> {
    let executor = database;
    // How many devices have `value` in `column`, never NULL.
    let count_where = |column: DeviceSecurity, value: &'static str| -> Expr {
        Func::cast_as(
            Func::coalesce([
                Func::sum(
                    Expr::case(
                        Expr::col(security_column(column)).eq(value),
                        Expr::cust("1"),
                    )
                    .finally(Expr::cust("0")),
                )
                .into(),
                Expr::cust("0"),
            ]),
            Alias::new("BIGINT"),
        )
        .into()
    };
    let (devices, reported, antivirus_unprotected, firewall_off, unencrypted): (
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = executor
        .fetch_one(
            &filter
                .scoped()
                .expr(Func::count(Expr::col((Agents::Table, Agents::Id))))
                .expr(Func::count(Expr::col(security_column(
                    DeviceSecurity::DeviceId,
                ))))
                .expr(count_where(DeviceSecurity::Antivirus, "unprotected"))
                .expr(count_where(DeviceSecurity::Firewall, "off"))
                .expr(count_where(DeviceSecurity::Encryption, "unencrypted"))
                .to_owned(),
        )
        .await?;
    let counts = Counts {
        devices,
        reported,
        antivirus_unprotected,
        firewall_off,
        unencrypted,
    };
    let (matching,): (i64,) = executor
        .fetch_one(
            &filter
                .matching()
                .expr(Func::count(Expr::col((Agents::Table, Agents::Id))))
                .to_owned(),
        )
        .await?;
    if limit == 0 || offset >= u64::try_from(matching).unwrap_or(0) {
        return Ok(DevicePage {
            devices: Vec::new(),
            matching,
            counts,
        });
    }
    let by_name = Func::lower(Expr::col((Agents::Table, Agents::Name)));
    let rows: Vec<PageRow> = executor
        .fetch_all(
            &filter
                .matching()
                .column((Agents::Table, Agents::Id))
                .column((Agents::Table, Agents::Name))
                .column((Agents::Table, Agents::Platform))
                .column((Agents::Table, Agents::CompanyId))
                .columns(
                    [
                        DeviceSecurity::ReceivedAt,
                        DeviceSecurity::CollectedAt,
                        DeviceSecurity::Antivirus,
                        DeviceSecurity::DefinitionsUpdatedAt,
                        DeviceSecurity::Firewall,
                        DeviceSecurity::Encryption,
                        DeviceSecurity::SecureBoot,
                        DeviceSecurity::Details,
                    ]
                    .map(security_column),
                )
                .order_by_expr(by_name.into(), Order::Asc)
                .order_by((Agents::Table, Agents::Id), Order::Asc)
                .limit(limit)
                .offset(offset)
                .to_owned(),
        )
        .await?;
    let devices = rows
        .into_iter()
        .map(
            |(
                device_id,
                device_name,
                platform,
                company_id,
                received_at,
                collected_at,
                antivirus,
                definitions_updated_at,
                firewall,
                encryption,
                secure_boot,
                details,
            )| {
                let posture = details
                    .map(|details| parse_details(&device_id, &details))
                    .unwrap_or_default();
                DeviceRow {
                    antivirus_products: posture
                        .antivirus
                        .iter()
                        .flatten()
                        .map(|product| ProductSummary {
                            name: product.name.clone(),
                            protects: product.protects(),
                        })
                        .collect(),
                    unencrypted_volumes: posture
                        .encryption
                        .iter()
                        .flatten()
                        .filter(|volume| !volume.status.counts_as_encrypted())
                        .map(|volume| VolumeSummary {
                            volume: volume.volume.clone(),
                            status: volume.status,
                        })
                        .collect(),
                    firewall_off: posture
                        .firewall
                        .iter()
                        .flat_map(|firewall| &firewall.profiles)
                        .filter(|profile| !profile.enabled)
                        .map(|profile| profile.name.clone())
                        .collect(),
                    device_id,
                    device_name,
                    platform,
                    company_id,
                    received_at,
                    collected_at,
                    antivirus,
                    definitions_updated_at,
                    firewall,
                    encryption,
                    secure_boot,
                }
            },
        )
        .collect();
    Ok(DevicePage {
        devices,
        matching,
        counts,
    })
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol_types::{EncryptionStatus, RecoveryKey, VolumeEncryption};

    use super::*;

    #[test]
    fn hashes_ignore_when_the_posture_was_checked_and_see_its_keys() {
        let posture = SecurityPosture {
            collected_at_unix_ms: 5,
            encryption: Some(vec![VolumeEncryption {
                volume: "C:".into(),
                system: true,
                status: EncryptionStatus::Encrypted,
                method: None,
                recovery_keys: vec![RecoveryKey {
                    id: "{1}".into(),
                    key: "111".into(),
                }],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let hash = posture_hash(&posture);
        assert_eq!(hash.len(), 64);
        let later = SecurityPosture {
            collected_at_unix_ms: 9,
            ..posture.clone()
        };
        assert_eq!(posture_hash(&later), hash);
        let mut rekeyed = posture;
        rekeyed.encryption.as_mut().unwrap()[0].recovery_keys[0].key = "222".into();
        assert_ne!(posture_hash(&rekeyed), hash, "a new key is a change");
    }

    #[test]
    fn the_oldest_definitions_are_of_products_that_protect() {
        let product = |name: &str, enabled: bool, at: Option<i64>| AntivirusProduct {
            name: name.into(),
            enabled,
            definitions_updated_at_unix_ms: at,
            ..Default::default()
        };
        assert_eq!(
            oldest_definitions(&[
                product("a", true, Some(30)),
                product("b", false, Some(10)),
                product("c", true, Some(20)),
                product("d", true, None),
            ]),
            Some(20)
        );
        assert_eq!(oldest_definitions(&[product("b", false, Some(10))]), None);
    }

    #[test]
    fn state_filters_take_their_values_or_unknown() {
        let values = ["on", "off"];
        assert_eq!(
            StateFilter::parse("on", values),
            Some(StateFilter::Is("on"))
        );
        assert_eq!(
            StateFilter::parse("unknown", values),
            Some(StateFilter::Unknown)
        );
        assert_eq!(StateFilter::parse("maybe", values), None);
    }
}
