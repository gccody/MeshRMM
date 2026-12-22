//! The toolbox: scripts and library files, each private to the user who
//! added it or shared with everyone, and their runs and deliveries on
//! devices. See docs/toolbox.md.
//!
//! Users act from the website, or from a remote session's viewer as the
//! session's technician. Either way the server hands the run or delivery to
//! the Agent over its control connection, and the Agent reports back over
//! HTTPS with its own credential.
//!
//! Who may do what:
//! - Private items belong to their owner, who needs `scripts.run` (or
//!   `files.deliver`) to keep, use and change them. Nobody else sees them.
//! - Shared items are visible to every user who may run scripts (or deliver
//!   files). Sharing an item, and changing or deleting a shared one, needs
//!   `scripts.manage_shared` (or `files.manage_shared`).
use meshrmm_protocol_types::{
    AgentCommand, FileDelivery, FileDeliveryDestination, FileDeliveryRequest, FileDeliveryStatus,
    ParameterValues, RunAs, ScriptLanguage, ScriptParameter, ScriptRun, ScriptRunRequest,
    ScriptRunStatus, masked_values,
};
use sea_query::{Expr, ExprTrait, Order, Query};
use serde::Serialize;
use serde_json::json;

use crate::{
    access::Access,
    agents,
    audit::{self, Actor, Target},
    db::{
        self, Executor,
        tables::{FileDeliveries, ScriptRuns, ToolboxFiles, ToolboxScripts},
    },
    http::{ApiError, AppState},
    rbac::{Permission, Permissions},
    realtime::{Reserved, Unsent},
    support::self_service::Asked,
    time::{MINUTE_MS, SECOND_MS, now_ms},
    users::new_id,
};

/// A run the Agent has not reported this long after its timeout is lost.
pub const RUN_REPORT_GRACE_MS: i64 = 2 * MINUTE_MS;
/// A delivery the Agent has not reported in this long is lost, and the
/// Agent may no longer download its file.
pub const DELIVERY_WINDOW_MS: i64 = 30 * MINUTE_MS;

/// Scripts or files: the two kinds of toolbox item, which follow the same
/// rules with their own permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Script,
    File,
}

impl Kind {
    /// Lets a user keep and use private items, and use shared ones.
    pub fn use_permission(self) -> Permission {
        match self {
            Self::Script => Permission::ScriptsRun,
            Self::File => Permission::FilesDeliver,
        }
    }

    pub fn manage_permission(self) -> Permission {
        match self {
            Self::Script => Permission::ScriptsManageShared,
            Self::File => Permission::FilesManageShared,
        }
    }
}

/// Who is using the toolbox: a signed-in user, or a session's technician.
#[derive(Debug, Clone)]
pub struct ToolboxUser {
    pub user_id: String,
    pub permissions: Permissions,
    /// The companies each permission reaches: scripts and files go only to
    /// devices in them.
    pub access: Access,
    /// Recorded as the actor of what the user does.
    pub actor: Actor,
}

impl ToolboxUser {
    /// Whether the user sees any items of `kind`.
    pub fn sees(&self, kind: Kind) -> bool {
        self.permissions.contains(&kind.use_permission())
            || self.permissions.contains(&kind.manage_permission())
    }

    /// Whether the user may change or delete an item.
    pub fn can_edit(&self, kind: Kind, owner_user_id: &str, shared: bool) -> bool {
        if shared {
            self.permissions.contains(&kind.manage_permission())
        } else {
            owner_user_id == self.user_id && self.permissions.contains(&kind.use_permission())
        }
    }

    /// Checks that the user may keep an item of `kind` with `shared`.
    pub fn require_keep(&self, kind: Kind, shared: bool) -> Result<(), ApiError> {
        let permission = if shared {
            kind.manage_permission()
        } else {
            kind.use_permission()
        };
        self.require(permission)
    }

    pub fn require(&self, permission: Permission) -> Result<(), ApiError> {
        if self.permissions.contains(&permission) {
            Ok(())
        } else {
            Err(
                ApiError::forbidden(format!("you don't have the {permission} permission"))
                    .with_code("permission_denied"),
            )
        }
    }

    /// Items of a kind the user sees: their own private ones, and shared ones.
    fn visible(
        &self,
        owner: impl sea_query::IntoColumnRef,
        shared: impl sea_query::IntoColumnRef,
    ) -> sea_query::Condition {
        sea_query::Cond::any()
            .add(Expr::col(shared).eq(true))
            .add(Expr::col(owner).eq(self.user_id.as_str()))
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScriptRow {
    pub id: String,
    pub owner_user_id: String,
    pub shared: bool,
    pub folder: String,
    pub name: String,
    pub description: String,
    pub language: String,
    pub body: String,
    pub timeout_seconds: i64,
    /// The parameters a run asks for, as JSON; see [`ScriptRow::parameters`].
    pub parameters: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ScriptRow {
    /// The parameters a run asks for.
    pub fn parameters(&self) -> Vec<ScriptParameter> {
        crate::script_parameters::declared(&self.id, &self.parameters)
    }

    pub fn language(&self) -> Result<ScriptLanguage, ApiError> {
        ScriptLanguage::parse(&self.language).ok_or_else(|| {
            tracing::error!(script_id = self.id, "stored script has an unknown language");
            ApiError::internal()
        })
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FileRow {
    pub id: String,
    pub owner_user_id: String,
    pub shared: bool,
    pub folder: String,
    pub name: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl FileRow {
    pub fn size_bytes(&self) -> u64 {
        u64::try_from(self.size_bytes).unwrap_or_default()
    }
}

/// Scripts, with their bodies or (for lists) with empty ones.
fn script_select(with_body: bool) -> sea_query::SelectStatement {
    let mut select = Query::select();
    select.columns([
        ToolboxScripts::Id,
        ToolboxScripts::OwnerUserId,
        ToolboxScripts::Shared,
        ToolboxScripts::Folder,
        ToolboxScripts::Name,
        ToolboxScripts::Description,
        ToolboxScripts::Language,
    ]);
    if with_body {
        select.column(ToolboxScripts::Body);
    } else {
        select.expr_as(Expr::val(""), ToolboxScripts::Body);
    }
    select
        .columns([
            ToolboxScripts::TimeoutSeconds,
            ToolboxScripts::Parameters,
            ToolboxScripts::CreatedAt,
            ToolboxScripts::UpdatedAt,
        ])
        .from(ToolboxScripts::Table)
        .to_owned()
}

fn file_select() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            ToolboxFiles::Id,
            ToolboxFiles::OwnerUserId,
            ToolboxFiles::Shared,
            ToolboxFiles::Folder,
            ToolboxFiles::Name,
            ToolboxFiles::SizeBytes,
            ToolboxFiles::Sha256,
            ToolboxFiles::CreatedAt,
            ToolboxFiles::UpdatedAt,
        ])
        .from(ToolboxFiles::Table)
        .to_owned()
}

/// Orders items by folder, then name, ignoring case, the way the website
/// shows them. Done here so both backends agree.
fn sort_by_place<T>(items: &mut [T], key: impl Fn(&T) -> (&str, &str)) {
    items.sort_by_cached_key(|item| {
        let (folder, name) = key(item);
        (folder.to_lowercase(), name.to_lowercase())
    });
}

/// The scripts the user sees, without their bodies, or none if they may not
/// use scripts.
pub async fn visible_scripts(
    executor: &mut impl Executor,
    user: &ToolboxUser,
) -> db::Result<Vec<ScriptRow>> {
    if !user.sees(Kind::Script) {
        return Ok(Vec::new());
    }
    let mut rows: Vec<ScriptRow> = executor
        .fetch_all(
            &script_select(false)
                .cond_where(user.visible(ToolboxScripts::OwnerUserId, ToolboxScripts::Shared))
                .to_owned(),
        )
        .await?;
    sort_by_place(&mut rows, |row| (&row.folder, &row.name));
    Ok(rows)
}

/// A script the user sees, with its body.
pub async fn visible_script(
    executor: &mut impl Executor,
    user: &ToolboxUser,
    script_id: &str,
) -> db::Result<Option<ScriptRow>> {
    if !user.sees(Kind::Script) {
        return Ok(None);
    }
    executor
        .fetch_optional(
            &script_select(true)
                .and_where(Expr::col(ToolboxScripts::Id).eq(script_id))
                .cond_where(user.visible(ToolboxScripts::OwnerUserId, ToolboxScripts::Shared))
                .to_owned(),
        )
        .await
}

/// The files the user sees, or none if they may not deliver files.
pub async fn visible_files(
    executor: &mut impl Executor,
    user: &ToolboxUser,
) -> db::Result<Vec<FileRow>> {
    if !user.sees(Kind::File) {
        return Ok(Vec::new());
    }
    let mut rows: Vec<FileRow> = executor
        .fetch_all(
            &file_select()
                .cond_where(user.visible(ToolboxFiles::OwnerUserId, ToolboxFiles::Shared))
                .to_owned(),
        )
        .await?;
    sort_by_place(&mut rows, |row| (&row.folder, &row.name));
    Ok(rows)
}

pub async fn visible_file(
    executor: &mut impl Executor,
    user: &ToolboxUser,
    file_id: &str,
) -> db::Result<Option<FileRow>> {
    if !user.sees(Kind::File) {
        return Ok(None);
    }
    executor
        .fetch_optional(
            &file_select()
                .and_where(Expr::col(ToolboxFiles::Id).eq(file_id))
                .cond_where(user.visible(ToolboxFiles::OwnerUserId, ToolboxFiles::Shared))
                .to_owned(),
        )
        .await
}

/// A file regardless of who may see it.
pub async fn file_by_id(
    executor: &mut impl Executor,
    file_id: &str,
) -> db::Result<Option<FileRow>> {
    executor
        .fetch_optional(
            &file_select()
                .and_where(Expr::col(ToolboxFiles::Id).eq(file_id))
                .to_owned(),
        )
        .await
}

/// Where a run or delivery was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Dashboard,
    Session,
    /// A device's part of a job.
    Job,
    /// An alert rule's self-healing.
    Remediation,
    /// A device's user, from the tray.
    SelfService,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Session => "session",
            Self::Job => "job",
            Self::Remediation => "remediation",
            Self::SelfService => "self_service",
        }
    }
}

/// A run to record before the Agent gets it.
#[derive(Debug, Clone, Copy)]
pub struct NewRun<'a> {
    pub id: &'a str,
    pub device_id: &'a str,
    pub script_id: &'a str,
    pub script_name: &'a str,
    pub language: ScriptLanguage,
    pub requested_by_user_id: &'a str,
    pub source: Source,
    pub run_as: RunAs,
    pub timeout_seconds: i64,
    pub job_id: Option<&'a str>,
    /// The device's user who ran it from the tray.
    pub device_user: Option<&'a str>,
    pub created_at: i64,
}

pub async fn insert_run(executor: &mut impl Executor, run: NewRun<'_>) -> db::Result<()> {
    executor
        .execute(
            &Query::insert()
                .into_table(ScriptRuns::Table)
                .columns([
                    ScriptRuns::Id,
                    ScriptRuns::DeviceId,
                    ScriptRuns::ScriptId,
                    ScriptRuns::ScriptName,
                    ScriptRuns::Language,
                    ScriptRuns::RequestedByUserId,
                    ScriptRuns::Source,
                    ScriptRuns::RunAs,
                    ScriptRuns::TimeoutSeconds,
                    ScriptRuns::JobId,
                    ScriptRuns::DeviceUser,
                    ScriptRuns::CreatedAt,
                ])
                .values_panic([
                    run.id.into(),
                    run.device_id.into(),
                    run.script_id.into(),
                    run.script_name.into(),
                    run.language.as_str().into(),
                    run.requested_by_user_id.into(),
                    run.source.as_str().into(),
                    run.run_as.as_str().into(),
                    run.timeout_seconds.into(),
                    run.job_id.into(),
                    run.device_user.into(),
                    run.created_at.into(),
                ])
                .to_owned(),
        )
        .await?;
    Ok(())
}

/// A delivery to record before the Agent gets it.
#[derive(Debug, Clone, Copy)]
pub struct NewDelivery<'a> {
    pub id: &'a str,
    pub device_id: &'a str,
    pub file_id: &'a str,
    pub file_name: &'a str,
    pub size_bytes: i64,
    pub requested_by_user_id: &'a str,
    pub destination: FileDeliveryDestination,
    pub job_id: Option<&'a str>,
    pub created_at: i64,
}

pub async fn insert_delivery(
    executor: &mut impl Executor,
    delivery: NewDelivery<'_>,
) -> db::Result<()> {
    executor
        .execute(
            &Query::insert()
                .into_table(FileDeliveries::Table)
                .columns([
                    FileDeliveries::Id,
                    FileDeliveries::DeviceId,
                    FileDeliveries::FileId,
                    FileDeliveries::FileName,
                    FileDeliveries::SizeBytes,
                    FileDeliveries::RequestedByUserId,
                    FileDeliveries::Destination,
                    FileDeliveries::JobId,
                    FileDeliveries::CreatedAt,
                ])
                .values_panic([
                    delivery.id.into(),
                    delivery.device_id.into(),
                    delivery.file_id.into(),
                    delivery.file_name.into(),
                    delivery.size_bytes.into(),
                    delivery.requested_by_user_id.into(),
                    delivery.destination.as_str().into(),
                    delivery.job_id.into(),
                    delivery.created_at.into(),
                ])
                .to_owned(),
        )
        .await?;
    Ok(())
}

const OFFLINE_RUN: &str = "The device is offline, so the script did not run.";
const OFFLINE_DELIVERY: &str = "The device is offline, so the file was not sent.";

fn device_not_found() -> ApiError {
    ApiError::not_found("Device not found")
}

/// Holds a place for a run or delivery in the device's backlog before it
/// is recorded, so a device too far behind to take it records nothing.
/// An offline device has none, and gets a run or delivery that failed.
fn hold_place(state: &AppState, device_id: &str) -> Result<Option<Reserved>, ApiError> {
    match state.agents.reserve(device_id) {
        Ok(place) => Ok(Some(place)),
        Err(Unsent::Offline) => Ok(None),
        Err(Unsent::Full) => Err(ApiError::device_busy()),
    }
}

fn unix_ms(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

/// Starts one of the user's scripts on `device_id` with `values` for its
/// parameters and returns the run. The run is recorded, and audited, before
/// the Agent gets it. `asked` is the device's user who ran it from the
/// tray, with `user`'s access.
#[allow(clippy::too_many_arguments)]
pub async fn start_script_run(
    state: &AppState,
    user: &ToolboxUser,
    device_id: &str,
    script_id: &str,
    run_as: RunAs,
    values: &ParameterValues,
    source: Source,
    asked: Option<&Asked>,
) -> Result<ScriptRun, ApiError> {
    user.require(Permission::ScriptsRun)?;
    let mut transaction = state.database.begin().await?;
    let script = visible_script(&mut transaction, user, script_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Script not found"))?;
    user.access
        .require_device(&mut transaction, Permission::ScriptsRun, device_id)
        .await?;
    let platform = agents::active_platform(&mut transaction, device_id)
        .await?
        .ok_or_else(device_not_found)?;
    let language = script.language()?;
    if !language.runs_on(platform) {
        return Err(ApiError::bad_request(format!(
            "{} scripts don't run on {} devices",
            language.label(),
            platform.label()
        ))
        .with_code("language_unsupported"));
    }
    let parameters = crate::script_parameters::resolve(&script.parameters(), values)?;
    let place = hold_place(state, device_id)?;
    let run_id = new_id();
    let now = now_ms();
    insert_run(
        &mut transaction,
        NewRun {
            id: &run_id,
            device_id,
            script_id: &script.id,
            script_name: &script.name,
            language,
            requested_by_user_id: &user.user_id,
            source,
            run_as,
            timeout_seconds: script.timeout_seconds,
            job_id: None,
            device_user: Asked::device_user(asked),
            created_at: now,
        },
    )
    .await?;
    let mut metadata = json!({
            "run_id": run_id,
            "script_id": script.id,
            "script_name": script.name,
            "run_as": run_as.as_str(),
            "parameters": masked_values(&parameters),
            "source": source.as_str(),
    });
    Asked::audit(asked, &mut metadata);
    audit::record(
        &mut transaction,
        &user.actor,
        "script.run",
        Target::device(device_id),
        metadata,
    )
    .await?;
    let fields =
        crate::custom_fields::script_fields(&mut transaction, &state.instance_key, device_id)
            .await?;
    let device = crate::script_parameters::script_device(&mut transaction, device_id).await?;
    transaction.commit().await?;
    let timeout_seconds =
        u32::try_from(script.timeout_seconds).map_err(|_| ApiError::internal())?;
    let command = AgentCommand::RunScript {
        run: ScriptRunRequest {
            run_id: run_id.clone(),
            language,
            body: script.body,
            run_as,
            timeout_seconds,
            fields,
            parameters,
            device,
            self_service: asked.map(|asked| asked.run.clone()),
        },
    };
    if !place.is_some_and(|place| place.send(command)) {
        fail_pending(state, ScriptRuns::Table, &run_id, OFFLINE_RUN).await?;
        return Err(ApiError::conflict(OFFLINE_RUN).with_code("device_offline"));
    }
    Ok(ScriptRun {
        id: run_id,
        device_id: device_id.to_owned(),
        script_id: script.id,
        script_name: script.name,
        language,
        run_as,
        status: ScriptRunStatus::Pending,
        ran_as: None,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        output_truncated: false,
        error: None,
        created_at_unix_ms: unix_ms(now),
        completed_at_unix_ms: None,
    })
}

/// Sends one of the user's library files to `device_id` and returns the
/// delivery. The delivery is recorded, and audited, before the Agent gets it.
pub async fn start_file_delivery(
    state: &AppState,
    user: &ToolboxUser,
    device_id: &str,
    file_id: &str,
    destination: FileDeliveryDestination,
    source: Source,
) -> Result<FileDelivery, ApiError> {
    user.require(Permission::FilesDeliver)?;
    let mut transaction = state.database.begin().await?;
    let file = visible_file(&mut transaction, user, file_id)
        .await?
        .ok_or_else(|| ApiError::not_found("File not found"))?;
    user.access
        .require_device(&mut transaction, Permission::FilesDeliver, device_id)
        .await?;
    let place = hold_place(state, device_id)?;
    let delivery_id = new_id();
    let now = now_ms();
    insert_delivery(
        &mut transaction,
        NewDelivery {
            id: &delivery_id,
            device_id,
            file_id: &file.id,
            file_name: &file.name,
            size_bytes: file.size_bytes,
            requested_by_user_id: &user.user_id,
            destination,
            job_id: None,
            created_at: now,
        },
    )
    .await?;
    audit::record(
        &mut transaction,
        &user.actor,
        "file.deliver",
        Target::device(device_id),
        json!({
            "delivery_id": delivery_id,
            "file_id": file.id,
            "file_name": file.name,
            "destination": destination.as_str(),
            "source": source.as_str(),
        }),
    )
    .await?;
    transaction.commit().await?;
    let command = AgentCommand::DeliverFile {
        delivery: FileDeliveryRequest {
            delivery_id: delivery_id.clone(),
            file_name: file.name.clone(),
            size_bytes: file.size_bytes(),
            sha256: file.sha256.clone(),
            destination,
        },
    };
    if !place.is_some_and(|place| place.send(command)) {
        fail_pending(state, FileDeliveries::Table, &delivery_id, OFFLINE_DELIVERY).await?;
        return Err(ApiError::conflict(OFFLINE_DELIVERY).with_code("device_offline"));
    }
    Ok(FileDelivery {
        id: delivery_id,
        device_id: device_id.to_owned(),
        file_id: file.id.clone(),
        size_bytes: file.size_bytes(),
        file_name: file.name,
        status: FileDeliveryStatus::Pending,
        path: None,
        error: None,
        created_at_unix_ms: unix_ms(now),
        completed_at_unix_ms: None,
    })
}

/// Marks a run or delivery the Agent never got as failed. Both tables name
/// these columns the same.
async fn fail_pending<T: sea_query::Iden + 'static>(
    state: &AppState,
    table: T,
    id: &str,
    error: &str,
) -> db::Result<()> {
    state
        .database
        .execute(
            &Query::update()
                .table(table)
                .value(ScriptRuns::Status, "failed")
                .value(ScriptRuns::Error, error)
                .value(ScriptRuns::CompletedAt, now_ms())
                .and_where(Expr::col(ScriptRuns::Id).eq(id))
                .and_where(Expr::col(ScriptRuns::Status).eq("pending"))
                .to_owned(),
        )
        .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
pub struct RunRow {
    pub id: String,
    pub device_id: String,
    pub script_id: String,
    pub script_name: String,
    pub language: String,
    pub run_as: String,
    pub status: String,
    pub ran_as: Option<String>,
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
    pub output_truncated: bool,
    pub error: Option<String>,
    pub timeout_seconds: i64,
    pub source: String,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub requested_by_user_id: String,
    pub job_id: Option<String>,
    pub device_user: Option<String>,
}

/// A run as the website shows it.
#[derive(Debug, Serialize)]
pub struct RunView {
    #[serde(flatten)]
    pub run: ScriptRun,
    /// `dashboard`, `session`, `job`, `remediation` or `self_service`.
    pub source: String,
    /// The job it is a device's part of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The device's user who ran it from the tray.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_user: Option<String>,
    pub requested_by_you: bool,
}

/// The status to show for a run stored as `status`: one the Agent has not
/// reported long after its timeout is lost.
pub fn run_status(
    status: ScriptRunStatus,
    created_at: i64,
    timeout_seconds: i64,
    now: i64,
) -> ScriptRunStatus {
    let deadline = created_at
        .saturating_add(timeout_seconds.saturating_mul(SECOND_MS))
        .saturating_add(RUN_REPORT_GRACE_MS);
    if status == ScriptRunStatus::Pending && now > deadline {
        ScriptRunStatus::Lost
    } else {
        status
    }
}

/// The status to show for a delivery stored as `status`.
pub fn delivery_status(
    status: FileDeliveryStatus,
    created_at: i64,
    now: i64,
) -> FileDeliveryStatus {
    if status == FileDeliveryStatus::Pending && now > created_at.saturating_add(DELIVERY_WINDOW_MS)
    {
        FileDeliveryStatus::Lost
    } else {
        status
    }
}

fn corrupt(what: &str, id: &str) -> ApiError {
    tracing::error!(id, "stored {what} is invalid");
    ApiError::internal()
}

impl RunRow {
    pub fn into_run(self, now: i64) -> Result<ScriptRun, ApiError> {
        let stored =
            ScriptRunStatus::parse(&self.status).ok_or_else(|| corrupt("run", &self.id))?;
        Ok(ScriptRun {
            status: run_status(stored, self.created_at, self.timeout_seconds, now),
            language: ScriptLanguage::parse(&self.language)
                .ok_or_else(|| corrupt("run", &self.id))?,
            run_as: RunAs::parse(&self.run_as).ok_or_else(|| corrupt("run", &self.id))?,
            exit_code: self.exit_code.and_then(|code| i32::try_from(code).ok()),
            id: self.id,
            device_id: self.device_id,
            script_id: self.script_id,
            script_name: self.script_name,
            ran_as: self.ran_as,
            stdout: self.stdout,
            stderr: self.stderr,
            output_truncated: self.output_truncated,
            error: self.error,
            created_at_unix_ms: unix_ms(self.created_at),
            completed_at_unix_ms: self.completed_at.map(unix_ms),
        })
    }

    pub fn into_view(mut self, user_id: &str, now: i64) -> Result<RunView, ApiError> {
        let source = self.source.clone();
        let job_id = self.job_id.take();
        let device_user = self.device_user.take();
        // One a device's user started isn't its owner's doing.
        let requested_by_you = device_user.is_none() && self.requested_by_user_id == user_id;
        Ok(RunView {
            run: self.into_run(now)?,
            source,
            job_id,
            device_user,
            requested_by_you,
        })
    }
}

/// Runs, newest first. `with_output` includes what the scripts printed.
pub fn run_select(with_output: bool) -> sea_query::SelectStatement {
    let mut select = Query::select();
    select.columns([
        ScriptRuns::Id,
        ScriptRuns::DeviceId,
        ScriptRuns::ScriptId,
        ScriptRuns::ScriptName,
        ScriptRuns::Language,
        ScriptRuns::RunAs,
        ScriptRuns::Status,
        ScriptRuns::RanAs,
        ScriptRuns::ExitCode,
    ]);
    if with_output {
        select.columns([ScriptRuns::Stdout, ScriptRuns::Stderr]);
    } else {
        select
            .expr_as(Expr::val(""), ScriptRuns::Stdout)
            .expr_as(Expr::val(""), ScriptRuns::Stderr);
    }
    select
        .columns([
            ScriptRuns::OutputTruncated,
            ScriptRuns::Error,
            ScriptRuns::TimeoutSeconds,
            ScriptRuns::Source,
            ScriptRuns::CreatedAt,
            ScriptRuns::CompletedAt,
            ScriptRuns::RequestedByUserId,
            ScriptRuns::JobId,
            ScriptRuns::DeviceUser,
        ])
        .from(ScriptRuns::Table)
        .order_by(ScriptRuns::CreatedAt, Order::Desc)
        .order_by(ScriptRuns::Id, Order::Desc)
        .to_owned()
}

#[derive(Debug, sqlx::FromRow)]
pub struct DeliveryRow {
    pub id: String,
    pub device_id: String,
    pub file_id: String,
    pub file_name: String,
    pub size_bytes: i64,
    pub destination: String,
    pub status: String,
    pub path: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub requested_by_user_id: String,
    pub job_id: Option<String>,
}

/// A delivery as the website shows it.
#[derive(Debug, Serialize)]
pub struct DeliveryView {
    #[serde(flatten)]
    pub delivery: FileDelivery,
    /// `user` or `public`.
    pub destination: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub requested_by_you: bool,
}

impl DeliveryRow {
    pub fn into_delivery(self, now: i64) -> Result<FileDelivery, ApiError> {
        let stored =
            FileDeliveryStatus::parse(&self.status).ok_or_else(|| corrupt("delivery", &self.id))?;
        Ok(FileDelivery {
            status: delivery_status(stored, self.created_at, now),
            size_bytes: unix_ms(self.size_bytes),
            id: self.id,
            device_id: self.device_id,
            file_id: self.file_id,
            file_name: self.file_name,
            path: self.path,
            error: self.error,
            created_at_unix_ms: unix_ms(self.created_at),
            completed_at_unix_ms: self.completed_at.map(unix_ms),
        })
    }

    pub fn into_view(mut self, user_id: &str, now: i64) -> Result<DeliveryView, ApiError> {
        let destination = self.destination.clone();
        let job_id = self.job_id.take();
        let requested_by_you = self.requested_by_user_id == user_id;
        Ok(DeliveryView {
            delivery: self.into_delivery(now)?,
            destination,
            job_id,
            requested_by_you,
        })
    }
}

/// Deliveries, newest first.
pub fn delivery_select() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            FileDeliveries::Id,
            FileDeliveries::DeviceId,
            FileDeliveries::FileId,
            FileDeliveries::FileName,
            FileDeliveries::SizeBytes,
            FileDeliveries::Destination,
            FileDeliveries::Status,
            FileDeliveries::Path,
            FileDeliveries::Error,
            FileDeliveries::CreatedAt,
            FileDeliveries::CompletedAt,
            FileDeliveries::RequestedByUserId,
            FileDeliveries::JobId,
        ])
        .from(FileDeliveries::Table)
        .order_by(FileDeliveries::CreatedAt, Order::Desc)
        .order_by(FileDeliveries::Id, Order::Desc)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(permissions: &[Permission]) -> ToolboxUser {
        ToolboxUser {
            user_id: "me".to_owned(),
            permissions: permissions.iter().copied().collect(),
            access: Access::default(),
            actor: Actor::cli(),
        }
    }

    #[test]
    fn unreported_runs_become_lost_after_their_timeout_and_grace() {
        let created = 1_000_000;
        let deadline = created + 60_000 + RUN_REPORT_GRACE_MS;
        assert_eq!(
            run_status(ScriptRunStatus::Pending, created, 60, deadline),
            ScriptRunStatus::Pending
        );
        assert_eq!(
            run_status(ScriptRunStatus::Pending, created, 60, deadline + 1),
            ScriptRunStatus::Lost
        );
        assert_eq!(
            run_status(ScriptRunStatus::Completed, created, 60, deadline + 1),
            ScriptRunStatus::Completed,
            "a finished run keeps its status"
        );
        assert_eq!(
            delivery_status(
                FileDeliveryStatus::Pending,
                created,
                created + DELIVERY_WINDOW_MS
            ),
            FileDeliveryStatus::Pending
        );
        assert_eq!(
            delivery_status(
                FileDeliveryStatus::Pending,
                created,
                created + DELIVERY_WINDOW_MS + 1
            ),
            FileDeliveryStatus::Lost
        );
    }

    #[test]
    fn private_items_are_their_owners_and_shared_ones_need_the_manage_permission() {
        let runner = user(&[Permission::ScriptsRun]);
        assert!(runner.sees(Kind::Script));
        assert!(!runner.sees(Kind::File));
        assert!(runner.can_edit(Kind::Script, "me", false));
        assert!(!runner.can_edit(Kind::Script, "other", false));
        assert!(!runner.can_edit(Kind::Script, "me", true));
        assert!(runner.require_keep(Kind::Script, false).is_ok());
        assert!(runner.require_keep(Kind::Script, true).is_err());

        let manager = user(&[Permission::ScriptsManageShared]);
        assert!(manager.sees(Kind::Script));
        assert!(manager.can_edit(Kind::Script, "other", true));
        assert!(
            !manager.can_edit(Kind::Script, "other", false),
            "private items stay private"
        );
        assert!(
            !manager.can_edit(Kind::Script, "me", false),
            "keeping private scripts needs scripts.run"
        );
        assert!(!manager.can_edit(Kind::File, "other", true));
    }

    #[test]
    fn items_sort_by_folder_then_name_ignoring_case() {
        let mut items = vec![("b", "x"), ("", "Zed"), ("B", "a"), ("", "alpha")];
        sort_by_place(&mut items, |item| (item.0, item.1));
        assert_eq!(items, [("", "alpha"), ("", "Zed"), ("B", "a"), ("b", "x")]);
    }
}
